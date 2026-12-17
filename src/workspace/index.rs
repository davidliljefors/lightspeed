//! The workspace index: every translation unit and every header it reaches,
//! preprocessed, parsed and merged into one flat [`SymbolDb`] plus the
//! [`Hierarchy`], with per-file bookkeeping for incremental updates.
//!
//! Build is embarrassingly parallel: each worker owns its preprocessor and
//! buffers and returns a private shard; shards are merged on one thread in a
//! deterministic order. Updates tombstone a file's symbol range and append a
//! fresh shard, then [`Index::flush`] rebuilds the O(N) lookup structures.

use std::hash::Hasher;

use hashbrown::HashMap;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHasher};

use crate::workspace::compile_commands::{CompileDb, FlagSet};
use crate::base::hash::hash_bytes;
use crate::hierarchy::Hierarchy;
use crate::lexer::{Token, TokenKind, lex_into};
use crate::parser::{ParseOutput, parse};
use crate::pp::vfs::{FileProvider, OverlayEntry, OverlayFs, OverlayStore, normalize_path, path_key};
use crate::pp::{IncludeContext, PpConfig, PpOutput, Preprocessor};
use crate::base::source::SourceFile;
use crate::store::{self, CacheConfig, Probe, RecSrc, RecordParts, Snapshot};
use crate::symbols::{SymbolDb, SymbolId};

/// Live indexing progress, readable from another thread while [`Index::build_with`] runs.
/// `total` grows as `#include`d headers are discovered.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: std::sync::atomic::AtomicU32,
    pub total: std::sync::atomic::AtomicU32,
}

impl Progress {
    pub fn snapshot(&self) -> (u32, u32) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.done.load(Relaxed), self.total.load(Relaxed))
    }
}

#[derive(Clone, Debug)]
pub struct IndexConfig {
    /// Parse headers reached through `#include` (standalone, with the flags
    /// of the first file that includes them).
    pub index_headers: bool,
    /// Compact once tombstones exceed this fraction (numerator over 100) of all symbols.
    pub compact_percent: usize,
    /// Idle housekeeping also compacts once this many dead symbols pile up, however
    /// large the index is (0 disables); bounds tombstones and hierarchy overrides.
    pub compact_max_dead: usize,
    /// Reuse and refresh the on-disk cache (see [`crate::store`]).
    pub cache: Option<CacheConfig>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self { index_headers: true, compact_percent: 30, compact_max_dead: 65_536, cache: None }
    }
}

/// Everything the index remembers about one file.
#[derive(Debug, Default)]
pub struct FileInfo {
    pub path: String,
    /// Compile entry whose flags this file is analysed with.
    pub flag_entry: Option<u32>,
    pub is_tu: bool,
    pub alive: bool,
    /// Half-open range of this file's symbols in the database.
    pub syms: (u32, u32),
    /// Sorted, deduplicated [`ident_hash`]es of every identifier in the file.
    pub idents: Vec<u32>,
    pub content_hash: u64,
    /// `(mtime_ns, size)` captured before reading this file from disk, if available.
    pub stat: Option<(i64, u64)>,
    /// True when this file's analysis was decoded from the on-disk snapshot.
    pub from_cache: bool,
    /// [`directive_hash`] of the on-disk version dependents were last analysed against; 0 when unknown.
    pub disk_directives: u64,
    /// A header it includes changed its macro-relevant directives since this file was analysed.
    pub stale: bool,
    /// [`path_key`]s of the files this one includes directly.
    pub includes: Vec<u64>,
    /// Macro contexts this file established at unguarded `#include` sites.
    pub contexts: Vec<IncludeContext>,
    /// Using-directives and namespace aliases at namespace level.
    pub decls: crate::scope_decls::ScopeDecls,
}

impl FileInfo {
    pub fn may_contain(&self, name: &str) -> bool {
        self.idents.binary_search(&ident_hash(name)).is_ok()
    }
}

/// Hash of the preprocessor directives of `text` (never 0). Only they can change what a file that
/// includes this one declares; a header whose directives are unchanged does not invalidate its includers.
pub fn directive_hash(text: &str) -> u64 {
    let mut h = FxHasher::default();
    let mut continued = false;
    for line in text.lines() {
        let t = line.trim();
        if continued || t.starts_with('#') {
            h.write(t.as_bytes());
            h.write_u8(b'\n');
            continued = t.ends_with('\\');
        }
    }
    h.finish().max(1)
}

/// More dependents than this are only flagged: re-analysing them all in the background would
/// take minutes, so each is refreshed when it is opened instead.
const STALE_EAGER_LIMIT: usize = 256;

#[inline]
pub fn ident_hash(s: &str) -> u32 {
    let mut h = FxHasher::default();
    h.write(s.as_bytes());
    (h.finish() >> 32) as u32
}

/// Offsets `(start, end)` of every identifier token spelled exactly `name`.
/// `toks` is scratch space.
pub fn find_occurrences(text: &str, name: &str, toks: &mut Vec<Token>, out: &mut Vec<(u32, u32)>) {
    if name.is_empty() || memchr::memmem::find(text.as_bytes(), name.as_bytes()).is_none() {
        return;
    }
    toks.clear();
    lex_into(text, toks);
    for t in toks.iter() {
        if t.kind == TokenKind::Ident && t.text(text) == name {
            out.push((t.start, t.start + t.len));
        }
    }
}

/// What the disk cache did during a build.
#[derive(Default, Clone, Debug)]
pub struct CacheStats {
    /// `valid`, or why the snapshot was not used (`Missing`, `Stale`, `Corrupt(..)`).
    pub status: String,
    pub open: store::OpenStats,
    /// Files whose record was reused.
    pub hits: u32,
    /// Files with no record (new, or analysed with other flags).
    pub absent: u32,
    /// Files whose record depended on something that changed.
    pub dirty: u32,
    pub bad: u32,
    pub decode_us: u64,
    pub encode_us: u64,
    pub saved_bytes: u64,
    pub save_ms: f64,
    /// Compressed bytes of the records written this build, and the largest one.
    pub fresh_bytes: u64,
    pub biggest_rec: (u64, String),
}

impl CacheStats {
    pub fn report(&self) -> String {
        let o = &self.open;
        let mut s = format!(
            "  cache {}: validated {} records ({} files hashed, {} dirs listed, {} dirty keys) in {:.0} ms | {} reused, {} changed deps, {} new, {} corrupt | decode {:.0} ms cpu, encode {:.0} ms cpu",
            self.status,
            o.records,
            o.files_checked,
            o.dirs_checked,
            o.dirty_keys,
            o.millis,
            self.hits,
            self.dirty,
            self.absent,
            self.bad,
            self.decode_us as f64 / 1e3,
            self.encode_us as f64 / 1e3,
        );
        if self.fresh_bytes > 0 {
            s.push_str(&format!(" | new records {} (largest {}: {})", crate::base::mem::mib(self.fresh_bytes as usize), crate::base::mem::mib(self.biggest_rec.0 as usize), self.biggest_rec.1));
        }
        if self.saved_bytes > 0 {
            s.push_str(&format!(" | saved {} in {:.0} ms", crate::base::mem::mib(self.saved_bytes as usize), self.save_ms));
        }
        s
    }
}

/// Where an index build spent its time. Per-file phase times are CPU-µs summed
/// over all workers (divide by threads for the wall-clock share); the rest is wall time.
#[derive(Default, Clone, Debug)]
pub struct BuildStats {
    pub load_us: u64,
    pub preprocess_us: u64,
    pub parse_us: u64,
    pub lex_idents_us: u64,
    pub scope_us: u64,
    /// Largest sum of per-file results held at once between a wave and its absorb.
    pub peak_wave_bytes: usize,
    /// Largest single file result (bytes, path) seen in any wave.
    pub biggest_result: (usize, String),
    /// Resident bytes right after the parallel phase of the last wave.
    pub rss_after_analyze: usize,
    /// Resident bytes after the analysis workers were dropped and the allocator released their memory.
    pub rss_after_compact: usize,
    /// (flag sets, bytes) of the force-include prologues dropped when the build finished.
    pub prologues: (usize, usize),
    /// (bases, bytes) of retained shared base prologues kept warm for live edits.
    pub base_prologues: (usize, usize),
    pub prologue_metrics: crate::pp::PrologueMetrics,
    pub waves: u32,
    pub parallel_wall_ms: f64,
    pub absorb_wall_ms: f64,
    pub flush_wall_ms: f64,
    pub slowest: Vec<(u64, String)>,
    pub cache: Option<CacheStats>,
}

impl BuildStats {
    /// Multi-line human-readable breakdown for `threads` workers.
    pub fn report(&self, threads: usize) -> String {
        let ms = |us: u64| us as f64 / 1e3;
        let mut s = format!(
            "  parallel analyze {:.0} ms wall ({} waves) | serial absorb {:.0} ms | flush (indexes+hierarchy) {:.0} ms\n  cpu total: load {:.0} ms, preprocess {:.0} ms, parse {:.0} ms, lex+idents {:.0} ms, using/alias scan {:.0} ms (÷{threads} threads for wall share)\n  (template params, specializations, bindings and type inference are lazy: they cost nothing at index time)",
            self.parallel_wall_ms,
            self.waves,
            self.absorb_wall_ms,
            self.flush_wall_ms,
            ms(self.load_us),
            ms(self.preprocess_us),
            ms(self.parse_us),
            ms(self.lex_idents_us),
            ms(self.scope_us),
        );
        let pm = self.prologue_metrics;
        if pm.build_us > 0 || pm.wait_us > 0 || pm.base_reused > 0 || pm.base_fallback > 0 {
            s.push_str(&format!(
                "\n  prologues: build {:.0} ms cpu, wait {:.0} ms | base reused {}, fallback {}",
                ms(pm.build_us),
                ms(pm.wait_us),
                pm.base_reused,
                pm.base_fallback,
            ));
        }
        if let Some(c) = &self.cache {
            s.push('\n');
            s.push_str(&c.report());
        }
        for (us, p) in self.slowest.iter().take(5) {
            s.push_str(&format!("\n  slow: {:.0} ms {p}", ms(*us)));
        }
        s
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Off,
    Hit,
    Absent,
    Dirty,
    Bad,
}

struct Analysis {
    shard: SymbolDb,
    idents: Vec<u32>,
    includes: Vec<String>,
    contexts: Vec<IncludeContext>,
    decls: crate::scope_decls::ScopeDecls,
    content_hash: u64,
    /// `(mtime_ns, size)` captured before reading from disk, if available.
    stat: Option<(i64, u64)>,
    /// [`directive_hash`] of the analysed text; 0 when it came from the cache.
    directives: u64,
    /// load, preprocess, parse, lex+idents, using/alias scan, record encode (µs).
    times: [u32; 6],
    decode_us: u32,
    outcome: Outcome,
    /// Cache record key and bytes, when caching.
    rec: Option<(u64, RecSrc)>,
}

impl Analysis {
    /// Approximate heap bytes held until this result is absorbed.
    fn heap_bytes(&self) -> usize {
        let rec = match &self.rec {
            Some((_, RecSrc::Fresh(b))) => b.capacity(),
            _ => 0,
        };
        let ctx_bytes: usize = self.contexts.iter().map(IncludeContext::heap_bytes).sum();
        self.shard.heap_bytes() + self.idents.capacity() * 4 + self.includes.iter().map(|s| s.capacity() + 24).sum::<usize>() + ctx_bytes + self.decls.heap_bytes() + rec
    }
}

/// Per-thread analysis state. Nothing here is shared between workers.
struct Worker {
    pp: Preprocessor<OverlayFs>,
    out: PpOutput,
    pres: ParseOutput,
    toks: Vec<Token>,
    last_flags: Option<u64>,
    /// What this worker last added to [`WORKER_MEM`].
    published: [usize; 5],
}

/// Retained heap bytes summed over all live workers: include-resolution memo,
/// macro tables, header/guard caches, preprocessor output buffers, scratch tokens.
static WORKER_MEM: [std::sync::atomic::AtomicUsize; 5] = [const { std::sync::atomic::AtomicUsize::new(0) }; 5];
const WORKER_MEM_LABELS: [&str; 5] = ["include-resolve memo", "macro tables", "header/guard caches", "pp output buffers", "token scratch"];

/// A worker whose preprocessor output buffers grew past this after a file frees them.
const OUTPUT_TRIM_BYTES: usize = 48 << 20;
/// Bounded channel capacity between analysis workers and the streaming absorber.
const PIPELINE_CAP: usize = 1024;
static OUTPUT_TRIMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Drops the per-thread analysis workers (header caches, macro tables, scratch buffers: gigabytes on a
/// large project) and hands the freed pages back to the OS. Single-file updates use their own worker,
/// so only a later bulk analysis pays to rebuild them. Returns the resident bytes afterwards.
pub fn release_workers() -> usize {
    rayon::broadcast(|_| {
        WORKER.with(|w| *w.borrow_mut() = None);
        // SAFETY: mi_collect only returns this thread's free memory to the allocator.
        unsafe { libmimalloc_sys::mi_collect(true) };
    });
    // The calling thread may be outside the pool.
    unsafe { libmimalloc_sys::mi_collect(true) };
    crate::base::mem::process_bytes().0
}

thread_local! {
    static WORKER: std::cell::RefCell<Option<(u64, Worker)>> = const { std::cell::RefCell::new(None) };
}

impl Drop for Worker {
    fn drop(&mut self) {
        for (m, p) in WORKER_MEM.iter().zip(self.published) {
            m.fetch_sub(p, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Worker {
    fn new(shared: &std::sync::Arc<crate::pp::SharedHeaders>, overlay: &std::sync::Arc<OverlayStore>) -> Self {
        let mut pp = Preprocessor::new(OverlayFs::new(overlay.clone()), PpConfig::default());
        pp.set_shared(shared.clone());
        Self {
            pp,
            out: PpOutput::default(),
            pres: ParseOutput::default(),
            toks: Vec::new(),
            last_flags: None,
            published: [0; 5],
        }
    }

    fn publish_memory(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let (resolve, macros, caches) = self.pp.heap_breakdown();
        let now = [resolve, macros, caches, self.out.heap_bytes(), self.toks.capacity() * std::mem::size_of::<Token>()];
        for ((m, p), n) in WORKER_MEM.iter().zip(&mut self.published).zip(now) {
            if n >= *p {
                m.fetch_add(n - *p, Relaxed);
            } else {
                m.fetch_sub(*p - n, Relaxed);
            }
            *p = n;
        }
    }

    fn warm(&mut self, path: &str, text: &str, flags: &FlagSet, flags_hash: u64) {
        if self.last_flags != Some(flags_hash) {
            self.pp.set_flags(flags);
            self.last_flags = Some(flags_hash);
        }
        self.pp.run(path, text, &mut self.out);
        let mut shard = SymbolDb::new();
        let file = shard.files.intern(path);
        parse(&self.out, text, &mut shard, file, &mut self.pres);
    }

    fn analyze(&mut self, path: &str, text: &str, flags: &FlagSet, flags_hash: u64, rec_fp: Option<u64>) -> Analysis {
        if self.last_flags != Some(flags_hash) {
            self.pp.set_flags(flags);
            self.last_flags = Some(flags_hash);
        }
        let t = std::time::Instant::now();
        self.pp.run(path, text, &mut self.out);
        let t_pp = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let content_hash = hash_bytes(text.as_bytes());
        let mut shard = SymbolDb::new();
        let file = shard.files.intern(path);
        shard.files.set_content_hash(file, content_hash);
        parse(&self.out, text, &mut shard, file, &mut self.pres);
        let t_parse = t.elapsed().as_micros() as u32;

        let t = std::time::Instant::now();
        self.toks.clear();
        lex_into(text, &mut self.toks);
        let mut idents: Vec<u32> =
            self.toks.iter().filter(|t| t.kind == TokenKind::Ident && t.keyword != crate::lexer::Keyword::Reserved).map(|t| ident_hash(t.text(text))).collect();
        idents.sort_unstable();
        idents.dedup();

        let includes: Vec<String> = self
            .out
            .includes
            .iter()
            .filter_map(|r| self.out.include_path(r))
            .map(|p| {
                let mut p = p.to_owned();
                normalize_path(&mut p);
                p
            })
            .collect();
        let contexts = std::mem::take(&mut self.out.contexts);
        let t_lex = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let mut decls = crate::scope_decls::scan(&self.toks, text, self.toks.len(), true);
        decls.normalize();
        let t_scope = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let rec = rec_fp.map(|fp| {
            let mut buf = Vec::new();
            store::encode_record(
                &RecordParts { path, flags_fp: fp, content_hash, deps: &self.out.deps, idents: &idents, includes: &includes, contexts: &contexts, decls: &decls, shard: &shard },
                &mut buf,
            );
            buf.shrink_to_fit();
            (store::record_key(path_key(path), fp), RecSrc::Fresh(buf))
        });
        let t_enc = t.elapsed().as_micros() as u32;
        let outcome = if rec.is_some() { Outcome::Absent } else { Outcome::Off };
        let directives = directive_hash(text);
        let a = Analysis { shard, idents, includes, contexts, decls, content_hash, stat: None, directives, times: [0, t_pp, t_parse, t_lex, t_scope, t_enc], decode_us: 0, outcome, rec };
        if self.out.heap_bytes() > OUTPUT_TRIM_BYTES {
            OUTPUT_TRIMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.out.trim(OUTPUT_TRIM_BYTES);
        }
        if self.toks.capacity() > 1 << 22 {
            self.toks = Vec::new();
        }
        self.publish_memory();
        a
    }

    /// Analyses an unguarded `.inl` / X-macro file once per unique [`IncludeContext`],
    /// merging all resulting symbols into a single shard whose locations point into `path`.
    #[allow(clippy::too_many_arguments)]
    fn analyze_with_contexts(
        &mut self,
        path: &str,
        text: &str,
        flags: &FlagSet,
        flags_hash: u64,
        contexts: &[IncludeContext],
        includers: &[u64],
        rec_fp: Option<u64>,
    ) -> Analysis {
        if self.last_flags != Some(flags_hash) {
            self.pp.set_flags(flags);
            self.last_flags = Some(flags_hash);
        }
        let content_hash = hash_bytes(text.as_bytes());
        let mut shard = SymbolDb::new();
        let file = shard.files.intern(path);
        shard.files.set_content_hash(file, content_hash);
        let mut all_deps: Vec<u64> = includers.to_vec();
        let mut includes: Vec<String> = Vec::new();
        let mut seen_inc: rustc_hash::FxHashSet<u64> = Default::default();
        let mut t_pp = 0u32;
        let mut t_parse = 0u32;
        for (idx, ctx) in contexts.iter().enumerate() {
            let t = std::time::Instant::now();
            self.pp.run_with_defines(path, text, &ctx.macros, &mut self.out);
            t_pp = t_pp.saturating_add(t.elapsed().as_micros() as u32);
            all_deps.extend_from_slice(&self.out.deps);
            for r in &self.out.includes {
                if let Some(p) = self.out.include_path(r) {
                    let mut p = p.to_owned();
                    normalize_path(&mut p);
                    if seen_inc.insert(path_key(&p)) {
                        includes.push(p);
                    }
                }
            }
            let t = std::time::Instant::now();
            if idx == 0 {
                parse(&self.out, text, &mut shard, file, &mut self.pres);
            } else {
                let mut sub = SymbolDb::new();
                let sf = sub.files.intern(path);
                sub.files.set_content_hash(sf, content_hash);
                parse(&self.out, text, &mut sub, sf, &mut self.pres);
                shard.merge_dedup(&sub);
            }
            t_parse = t_parse.saturating_add(t.elapsed().as_micros() as u32);
        }
        all_deps.sort_unstable();
        all_deps.dedup();

        let t = std::time::Instant::now();
        self.toks.clear();
        lex_into(text, &mut self.toks);
        let mut idents: Vec<u32> =
            self.toks.iter().filter(|t| t.kind == TokenKind::Ident && t.keyword != crate::lexer::Keyword::Reserved).map(|t| ident_hash(t.text(text))).collect();
        idents.sort_unstable();
        idents.dedup();
        let t_lex = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let mut decls = crate::scope_decls::scan(&self.toks, text, self.toks.len(), true);
        decls.normalize();
        let t_scope = t.elapsed().as_micros() as u32;
        let t = std::time::Instant::now();
        let rec = rec_fp.map(|fp| {
            let mut buf = Vec::new();
            store::encode_record(
                &RecordParts { path, flags_fp: fp, content_hash, deps: &all_deps, idents: &idents, includes: &includes, contexts: &[], decls: &decls, shard: &shard },
                &mut buf,
            );
            buf.shrink_to_fit();
            (store::record_key(path_key(path), fp), RecSrc::Fresh(buf))
        });
        let t_enc = t.elapsed().as_micros() as u32;
        let outcome = if rec.is_some() { Outcome::Absent } else { Outcome::Off };
        let directives = directive_hash(text);
        let a = Analysis { shard, idents, includes, contexts: Vec::new(), decls, content_hash, stat: None, directives, times: [0, t_pp, t_parse, t_lex, t_scope, t_enc], decode_us: 0, outcome, rec };
        if self.out.heap_bytes() > OUTPUT_TRIM_BYTES {
            OUTPUT_TRIMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.out.trim(OUTPUT_TRIM_BYTES);
        }
        if self.toks.capacity() > 1 << 22 {
            self.toks = Vec::new();
        }
        self.publish_memory();
        a
    }
}

struct Job {
    path: String,
    flag_entry: Option<u32>,
    is_tu: bool,
    contexts: Vec<IncludeContext>,
    includers: Vec<u64>,
}

struct ContextGroup {
    path: String,
    flag_entry: Option<u32>,
    contexts: HashMap<u64, IncludeContext, FxBuildHasher>,
    includers: rustc_hash::FxHashSet<u64>,
}

fn context_flags_fp(base_fp: u64, contexts: &[IncludeContext]) -> u64 {
    let mut h = crate::base::hash::FieldHasher::new();
    h.u64(base_fp).u64(contexts.len() as u64);
    for c in contexts {
        h.u64(c.hash);
    }
    h.finish()
}

/// A resolved `#include` in an open buffer: the byte range of the header name (without its delimiters) and the file it names.
pub struct IncludeLink {
    pub start: u32,
    pub end: u32,
    pub path: String,
}

/// Byte range of the name in the `#include "x"` / `#include <x>` directive whose `#` is at `hash`.
pub fn include_name_span(text: &str, hash: u32) -> Option<(u32, u32)> {
    let rest = text.get(hash as usize..)?;
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let after_hash = line.strip_prefix('#')?.trim_start();
    let after_kw = after_hash.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_').trim_start();
    let close = match after_kw.chars().next()? {
        '"' => '"',
        '<' => '>',
        _ => return None,
    };
    let start = line.len() - after_kw.len() + 1;
    let len = line[start..].find(close)?;
    Some((hash + start as u32, hash + (start + len) as u32))
}

pub struct Index {
    pub db: SymbolDb,
    pub hier: Hierarchy,
    pub files: Vec<FileInfo>,
    pub cdb: CompileDb,
    cfg: IndexConfig,
    by_path: HashMap<u64, u32, FxBuildHasher>,
    worker: Worker,
    pub(crate) shared: std::sync::Arc<crate::pp::SharedHeaders>,
    pub(crate) overlay: std::sync::Arc<OverlayStore>,
    scope_cache: std::sync::RwLock<std::collections::HashMap<usize, std::sync::Arc<crate::scope_decls::ScopeDecls>>>,
    reach_cache: std::sync::RwLock<std::collections::HashMap<usize, std::sync::Arc<hashbrown::HashSet<u32, FxBuildHasher>>>>,
    pub(crate) param_cache: crate::query::types::ParamCache,
    /// Compressed in-memory copy of every file's text, shared with background warm-up.
    pub texts: std::sync::Arc<super::textstore::TextStore>,
    dirty: bool,
    dead_symbols: usize,
    /// Inside [`Self::build_with`]: per-file diagnostics would be one stderr line per file.
    bulk: bool,
    /// Files that could not be read during the last build.
    pub unreadable: usize,
    pub stats: BuildStats,
    generation: u64,
    flag_fps: Vec<u64>,
    default_fp: u64,
    saver: Option<std::thread::JoinHandle<()>>,
    /// Include links of the open buffers, keyed by [`path_key`].
    links: HashMap<u64, Vec<IncludeLink>, FxBuildHasher>,
    /// Inactive `#if`/`#ifdef` byte ranges of open buffers, keyed by [`path_key`].
    skipped: HashMap<u64, Vec<(u32, u32)>, FxBuildHasher>,
    /// Phase 1 diagnostic snapshots of open buffers, keyed by [`path_key`].
    diags: HashMap<u64, crate::diagnostics::FileDiagData, FxBuildHasher>,
    /// Who includes whom, built on demand to find the dependents of a changed header.
    rev_includes: Option<HashMap<u64, Vec<u32>, FxBuildHasher>>,
    /// Reverse map from unguarded `.inl` `path_key` to includer `path_key`s that
    /// established [`IncludeContext`]s for it.
    ctx_includers: HashMap<u64, Vec<u64>, FxBuildHasher>,
    /// Stale files to refresh in the background (see [`STALE_EAGER_LIMIT`]).
    stale_queue: Vec<u32>,
}

impl Drop for Index {
    fn drop(&mut self) {
        self.wait_for_cache();
    }
}

impl Index {
    pub fn empty(cdb: CompileDb, cfg: IndexConfig) -> Self {
        Self::empty_with_overlay(cdb, cfg, std::sync::Arc::new(OverlayStore::new()))
    }

    pub fn empty_with_overlay(cdb: CompileDb, cfg: IndexConfig, overlay: std::sync::Arc<OverlayStore>) -> Self {
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut db = SymbolDb::new();
        let hier = Hierarchy::build(&mut db);
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let shared = std::sync::Arc::new(crate::pp::SharedHeaders::default());
        let mut worker = Worker::new(&shared, &overlay);
        worker.pp.set_snapshotting(true);
        Self {
            shared,
            overlay,
            scope_cache: Default::default(),
            reach_cache: Default::default(),
            param_cache: Default::default(),
            texts: Default::default(),
            db,
            hier,
            files: Vec::new(),
            cdb,
            cfg,
            by_path: HashMap::with_hasher(FxBuildHasher),
            worker,
            dirty: false,
            dead_symbols: 0,
            bulk: false,
            unreadable: 0,
            stats: BuildStats::default(),
            generation,
            flag_fps: Vec::new(),
            default_fp: 0,
            saver: None,
            links: HashMap::with_hasher(FxBuildHasher),
            skipped: HashMap::with_hasher(FxBuildHasher),
            diags: HashMap::with_hasher(FxBuildHasher),
            rev_includes: None,
            ctx_includers: HashMap::with_hasher(FxBuildHasher),
            stale_queue: Vec::new(),
        }
    }

    fn register_contexts(&mut self, includer_key: u64, contexts: &[IncludeContext]) {
        for c in contexts {
            let entry = self.ctx_includers.entry(path_key(&c.path)).or_default();
            if !entry.contains(&includer_key) {
                entry.push(includer_key);
            }
        }
    }

    fn unregister_contexts(&mut self, includer_key: u64, contexts: &[IncludeContext]) {
        for c in contexts {
            let k = path_key(&c.path);
            if let Some(list) = self.ctx_includers.get_mut(&k) {
                list.retain(|&x| x != includer_key);
                if list.is_empty() {
                    self.ctx_includers.remove(&k);
                }
            }
        }
    }

    /// Gathers all unique [`IncludeContext`]s targeting `inl_key` across live includers,
    /// sorted deterministically by context hash, plus the sorted includer `path_key`s.
    fn contexts_for(&self, inl_key: u64) -> (Vec<IncludeContext>, Vec<u64>) {
        let Some(inc_keys) = self.ctx_includers.get(&inl_key) else {
            return (Vec::new(), Vec::new());
        };
        let mut by_hash: HashMap<u64, IncludeContext, FxBuildHasher> = HashMap::with_hasher(FxBuildHasher);
        let mut includers = Vec::new();
        for &ik in inc_keys {
            let Some(&slot) = self.by_path.get(&ik) else { continue };
            let f = &self.files[slot as usize];
            if !f.alive {
                continue;
            }
            let mut matched = false;
            for c in &f.contexts {
                if path_key(&c.path) == inl_key {
                    by_hash.entry(c.hash).or_insert_with(|| c.clone());
                    matched = true;
                }
            }
            if matched {
                includers.push(ik);
            }
        }
        let mut contexts: Vec<IncludeContext> = by_hash.into_values().collect();
        contexts.sort_unstable_by_key(|c| c.hash);
        includers.sort_unstable();
        includers.dedup();
        (contexts, includers)
    }

    /// Records the resolved includes of the file the worker just preprocessed.
    fn capture_links(&mut self, path: &str, text: &str) {
        let out = &self.worker.out;
        let links = out
            .includes
            .iter()
            .filter_map(|r| {
                let target = out.include_path(r)?;
                let (start, end) = include_name_span(text, r.loc)?;
                let mut path = target.to_owned();
                normalize_path(&mut path);
                Some(IncludeLink { start, end, path })
            })
            .collect();
        let key = path_key(path);
        self.links.insert(key, links);
        self.skipped.insert(key, out.skipped.clone());
        let entry = self.cdb.get(path);
        let is_exact_tu = entry.is_some();
        let has_system_includes = entry.is_some_and(|e| self.cdb.flags(e).has_reliable_system_includes());
        let profile = self.worker.pp.effective_profile();
        let diag_data = crate::diagnostics::analyze_file(
            &self.worker.out,
            &self.worker.pres,
            text,
            crate::diagnostics::FileDiagContext {
                is_exact_tu,
                has_system_includes,
                profile,
                mode: crate::diagnostics::DiagnosticsMode::All,
            },
        );
        self.diags.insert(key, diag_data);
    }

    /// Diagnostic snapshot of an open buffer, if captured.
    pub fn diagnostics(&self, path: &str) -> Option<&crate::diagnostics::FileDiagData> {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.diags.get(&key)
    }

    /// True if inactive regions have been captured for this open buffer.
    pub fn has_inactive_regions(&self, path: &str) -> bool {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.skipped.contains_key(&key)
    }

    /// Inactive `#if`/`#ifdef` byte ranges of an open buffer, in source order.
    pub fn inactive_regions(&self, path: &str) -> &[(u32, u32)] {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.skipped.get(&key).map_or(&[], Vec::as_slice)
    }

    /// Resolved includes of an open buffer, in source order.
    pub fn include_links(&self, path: &str) -> &[IncludeLink] {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.links.get(&key).map_or(&[], Vec::as_slice)
    }

    pub fn forget_links(&mut self, path: &str) {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.links.remove(&key);
        self.skipped.remove(&key);
        self.diags.remove(&key);
    }

    /// Blocks until a background cache write (if any) finished.
    pub fn wait_for_cache(&mut self) {
        if let Some(h) = self.saver.take() {
            let _ = h.join();
        }
    }

    /// Indexes every compile entry and the headers they include, in parallel.
    pub fn build(cdb: CompileDb, cfg: IndexConfig) -> Self {
        Self::build_with(cdb, cfg, None)
    }

    /// [`Self::build`] that publishes how many files are done out of those known so far.
    pub fn build_with(cdb: CompileDb, cfg: IndexConfig, progress: Option<&Progress>) -> Self {
        Self::build_with_overlay(cdb, cfg, progress, std::sync::Arc::new(OverlayStore::new()))
    }

    /// [`Self::build_with`] backed by a shared [`OverlayStore`].
    pub fn build_with_overlay(
        cdb: CompileDb,
        cfg: IndexConfig,
        progress: Option<&Progress>,
        overlay: std::sync::Arc<OverlayStore>,
    ) -> Self {
        let mut forced_dirty: hashbrown::HashSet<u64, FxBuildHasher> = Default::default();
        match Self::build_with_overlay_inner(cdb, cfg, progress, overlay, &forced_dirty, true) {
            Ok(idx) => idx,
            Err((cdb, cfg, overlay, mismatches)) => {
                crate::log!(
                    "lightspeed: cache verification found {} mismatched files; rebuilding dirty records",
                    mismatches.len()
                );
                forced_dirty.extend(mismatches);
                if let Some(p) = progress {
                    p.done.store(0, std::sync::atomic::Ordering::Relaxed);
                }
                match Self::build_with_overlay_inner(cdb, cfg, progress, overlay, &forced_dirty, false) {
                    Ok(idx) => idx,
                    Err(_) => unreachable!("retry with allow_retry=false cannot fail verification"),
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn build_with_overlay_inner(
        cdb: CompileDb,
        cfg: IndexConfig,
        progress: Option<&Progress>,
        overlay: std::sync::Arc<OverlayStore>,
        forced_dirty: &hashbrown::HashSet<u64, FxBuildHasher>,
        allow_retry: bool,
    ) -> Result<Self, (CompileDb, IndexConfig, std::sync::Arc<OverlayStore>, Vec<u64>)> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut idx = Self::empty_with_overlay(cdb, cfg, overlay);
        // Bulk build: skip per-file patching; one flush builds the indexes and hierarchy.
        idx.dirty = true;
        idx.bulk = true;
        idx.flag_fps = idx.cdb.flag_sets.iter().map(FlagSet::hash).collect();
        idx.default_fp = FlagSet::default().hash();
        let cache_cfg = idx.cfg.cache.clone();
        let mut cstats = cache_cfg.as_ref().map(|_| CacheStats::default());
        let mut snapshot: Option<Snapshot> = None;
        if let (Some(c), Some(cs)) = (&cache_cfg, cstats.as_mut()) {
            match Snapshot::open_with_forced_dirty(&c.file(), store::fingerprint(), forced_dirty, allow_retry) {
                Ok(s) => {
                    cs.status = "valid".into();
                    cs.open = s.stats.clone();
                    snapshot = Some(s);
                }
                Err(e) => cs.status = format!("{e:?}"),
            }
        }
        enum Verifier {
            Thread(std::thread::JoinHandle<Vec<u64>>),
            Sync(Vec<(u64, String, u64)>),
        }
        let verify_list = |provisional: Vec<(u64, String, u64)>| -> Vec<u64> {
            provisional
                .into_par_iter()
                .filter_map(|(key, path, expected)| {
                    let actual = SourceFile::load(&path).ok().map(|sf| hash_bytes(sf.text().as_bytes()));
                    (actual != Some(expected)).then_some(key)
                })
                .collect()
        };
        let verifier = if allow_retry
            && let Some(s) = snapshot.as_mut()
        {
            let provisional = s.take_provisional();
            if provisional.is_empty() {
                None
            } else {
                let threads = (rayon::current_num_threads() / 2).clamp(2, 16);
                match std::thread::Builder::new().name("lightspeed-verify".into()).spawn(move || {
                    let run = || {
                        provisional
                            .into_par_iter()
                            .filter_map(|(key, path, expected)| {
                                let actual = SourceFile::load(&path).ok().map(|sf| hash_bytes(sf.text().as_bytes()));
                                (actual != Some(expected)).then_some(key)
                            })
                            .collect::<Vec<u64>>()
                    };
                    match rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .thread_name(|i| format!("lightspeed-verify-{i}"))
                        .build()
                    {
                        Ok(pool) => pool.install(run),
                        Err(_) => run(),
                    }
                }) {
                    Ok(h) => Some(Verifier::Thread(h)),
                    Err(_) => Some(Verifier::Sync(s.carried_files().iter().map(|(k, p, h, _, _)| (*k, p.clone(), *h)).collect())),
                }
            }
        } else {
            None
        };
        let mut recs: Vec<(u64, RecSrc)> = Vec::new();
        // Fresh records stream straight into the next snapshot instead of piling up here.
        let mut spill = cache_cfg.as_ref().and_then(|c| store::Spill::create(&c.file(), store::fingerprint()).ok());
        let mut spill_failed = false;
        let mut jobs: Vec<Job> = Vec::with_capacity(idx.cdb.entries.len());
        let mut seen: hashbrown::HashSet<u64, FxBuildHasher> = Default::default();
        for (i, e) in idx.cdb.entries.iter().enumerate() {
            let mut p = e.file.clone();
            normalize_path(&mut p);
            if seen.insert(path_key(&p)) {
                jobs.push(Job { path: p, flag_entry: Some(i as u32), is_tu: true, contexts: Vec::new(), includers: Vec::new() });
            }
        }
        // Group by shared base prologue first, then flag set: workers then keep
        // their macro table synced to the same sealed base and roll back instead
        // of recopying a multi-MiB PCH table.
        let pp_cfg = PpConfig::default();
        let flag_base_keys: Vec<u64> = idx.cdb.flag_sets.iter().map(|fs| crate::pp::base_prologue_key(fs, &pp_cfg).unwrap_or(0)).collect();
        jobs.sort_by_key(|j| {
            let fi = j.flag_entry.map_or(0, |i| idx.cdb.entries[i as usize].flags.index());
            (flag_base_keys.get(fi).copied().unwrap_or(0), fi)
        });
        if let Some(p) = progress {
            p.total.store(jobs.len() as u32, Relaxed);
        }
        let cdb_ro = std::mem::take(&mut idx.cdb);
        let flag_fps_ro = std::mem::take(&mut idx.flag_fps);
        let default_fp = idx.default_fp;
        let generation = idx.generation;
        let shared = idx.shared.clone();
        let overlay = idx.overlay.clone();
        let caching = cache_cfg.is_some();
        let snap = snapshot.as_ref();

        // Prebuild only the distinct shared base prologues needed by jobs that will
        // actually miss the snapshot (or all of them on a cold build).
        if !jobs.is_empty() {
            let mut seen_bases: hashbrown::HashSet<u64, FxBuildHasher> = Default::default();
            let mut base_reps: Vec<usize> = Vec::new();
            match snap {
                None => {
                    for (fi, &bk) in flag_base_keys.iter().enumerate() {
                        if bk != 0 && seen_bases.insert(bk) {
                            base_reps.push(fi);
                        }
                    }
                }
                Some(s) => {
                    for j in &jobs {
                        let Some(entry_idx) = j.flag_entry else { continue };
                        let fi = cdb_ro.entries[entry_idx as usize].flags.index();
                        let bk = flag_base_keys[fi];
                        if bk == 0 || seen_bases.contains(&bk) {
                            continue;
                        }
                        if overlay.get(&j.path).is_some() || !s.would_hit(path_key(&j.path), flag_fps_ro[fi]) {
                            seen_bases.insert(bk);
                            base_reps.push(fi);
                        }
                    }
                }
            }
            if !base_reps.is_empty() {
                use rayon::prelude::*;
                base_reps.par_iter().for_each(|&fi| {
                    WORKER.with(|cell| {
                        let mut slot = cell.borrow_mut();
                        let w = match slot.as_mut() {
                            Some((g, w)) if *g == generation => w,
                            _ => {
                                *slot = Some((generation, Worker::new(&shared, &overlay)));
                                &mut slot.as_mut().unwrap().1
                            }
                        };
                        w.pp.prebuild_base_prologue(&cdb_ro.flag_sets.as_slice()[fi]);
                    });
                });
            }
        }

        let mut completed: Vec<(Job, Analysis)> = Vec::with_capacity(jobs.len());
        let mut deferred: hashbrown::HashMap<u64, Job, FxBuildHasher> = hashbrown::HashMap::default();
        let mut context_map: hashbrown::HashMap<u64, ContextGroup, FxBuildHasher> = hashbrown::HashMap::default();
        let collect_result = |idx: &mut Index,
                              cstats: &mut Option<CacheStats>,
                              recs: &mut Vec<(u64, RecSrc)>,
                              spill: &mut Option<store::Spill>,
                              spill_failed: &mut bool,
                              seen: &mut hashbrown::HashSet<u64, FxBuildHasher>,
                              deferred: &mut hashbrown::HashMap<u64, Job, FxBuildHasher>,
                              context_map: &mut hashbrown::HashMap<u64, ContextGroup, FxBuildHasher>,
                              completed: &mut Vec<(Job, Analysis)>,
                              job: Job,
                              res: Option<Analysis>|
         -> Vec<Job> {
            let Some(mut a) = res else {
                idx.unreadable += 1;
                return Vec::new();
            };
            let b = a.heap_bytes();
            if b > idx.stats.biggest_result.0 {
                idx.stats.biggest_result = (b, job.path.clone());
            }
            let [l, p, s, x, d, enc] = a.times.map(u64::from);
            if let Some(cs) = cstats.as_mut() {
                match a.outcome {
                    Outcome::Hit => cs.hits += 1,
                    Outcome::Dirty => cs.dirty += 1,
                    Outcome::Bad => cs.bad += 1,
                    _ => cs.absent += 1,
                }
                cs.decode_us += u64::from(a.decode_us);
                cs.encode_us += enc;
            }
            if let Some((k, src)) = a.rec.take() {
                if let (RecSrc::Fresh(b), Some(cs)) = (&src, cstats.as_mut()) {
                    cs.fresh_bytes += b.len() as u64;
                    if b.len() as u64 > cs.biggest_rec.0 {
                        cs.biggest_rec = (b.len() as u64, job.path.clone());
                    }
                }
                match (src, spill.as_mut()) {
                    (RecSrc::Fresh(b), Some(s)) => match s.push(&b) {
                        Ok((off, len)) => recs.push((k, RecSrc::Written { off, len })),
                        Err(_) => *spill_failed = true,
                    },
                    (src, _) => recs.push((k, src)),
                }
            }
            let st = &mut idx.stats;
            (st.load_us, st.preprocess_us, st.parse_us, st.lex_idents_us) = (st.load_us + l, st.preprocess_us + p, st.parse_us + s, st.lex_idents_us + x);
            st.scope_us += d;
            st.slowest.push((l + p + s + x + d, job.path.clone()));
            if st.slowest.len() > 64 {
                st.slowest.sort_unstable_by(|a, b| b.cmp(a));
                st.slowest.truncate(8);
            }
            let mut next = Vec::new();
            if idx.cfg.index_headers {
                let mut ctx_targets: rustc_hash::FxHashSet<u64> = Default::default();
                if !a.contexts.is_empty() {
                    let includer_pk = path_key(&job.path);
                    for ctx in &a.contexts {
                        let pk = path_key(&ctx.path);
                        ctx_targets.insert(pk);
                        let group = context_map.entry(pk).or_insert_with(|| ContextGroup {
                            path: ctx.path.clone(),
                            flag_entry: job.flag_entry,
                            contexts: HashMap::with_hasher(FxBuildHasher),
                            includers: Default::default(),
                        });
                        if job.flag_entry < group.flag_entry {
                            group.flag_entry = job.flag_entry;
                        }
                        group.contexts.entry(ctx.hash).or_insert_with(|| ctx.clone());
                        group.includers.insert(includer_pk);
                    }
                }
                let job_fp = match job.flag_entry {
                    Some(i) => flag_fps_ro[cdb_ro.entries[i as usize].flags.index()],
                    None => default_fp,
                };
                for h in &a.includes {
                    let pk = path_key(h);
                    if seen.contains(&pk) || ctx_targets.contains(&pk) || context_map.contains_key(&pk) {
                        continue;
                    }
                    // When a warm cache is present, defer headers that miss under this TU's flags
                    // so a later TU whose flags match the cached record can claim them as a cache hit.
                    if let Some(s) = snap
                        && !s.has_record(pk, job_fp)
                    {
                        deferred
                            .entry(pk)
                            .and_modify(|prev| {
                                if job.flag_entry < prev.flag_entry {
                                    prev.flag_entry = job.flag_entry;
                                }
                            })
                            .or_insert_with(|| Job { path: h.clone(), flag_entry: job.flag_entry, is_tu: false, contexts: Vec::new(), includers: Vec::new() });
                        continue;
                    }
                    deferred.remove(&pk);
                    seen.insert(pk);
                    next.push(Job { path: h.clone(), flag_entry: job.flag_entry, is_tu: false, contexts: Vec::new(), includers: Vec::new() });
                    if let Some(p) = progress {
                        p.total.fetch_add(1, Relaxed);
                    }
                }
            }
            completed.push((job, a));
            next
        };

        let drain_context_jobs = |seen: &mut hashbrown::HashSet<u64, FxBuildHasher>,
                                  context_map: &mut hashbrown::HashMap<u64, ContextGroup, FxBuildHasher>,
                                  completed: &mut Vec<(Job, Analysis)>,
                                  recs: &mut Vec<(u64, RecSrc)>|
         -> Vec<Job> {
            let mut out = Vec::new();
            for (pk, mut group) in context_map.drain() {
                if !seen.insert(pk) {
                    // Replace any earlier standalone or partial-context analysis of this file,
                    // merging previously discovered contexts and removing its stale cache record.
                    if let Some(pos) = completed.iter().position(|(j, _)| path_key(&j.path) == pk) {
                        let (old_job, _) = completed.swap_remove(pos);
                        let old_base_fp = match old_job.flag_entry {
                            Some(i) => flag_fps_ro[cdb_ro.entries[i as usize].flags.index()],
                            None => default_fp,
                        };
                        let old_fp = if old_job.contexts.is_empty() {
                            old_base_fp
                        } else {
                            context_flags_fp(old_base_fp, &old_job.contexts)
                        };
                        let old_rk = store::record_key(pk, old_fp);
                        recs.retain(|(rk, _)| *rk != old_rk);
                        if old_job.flag_entry < group.flag_entry {
                            group.flag_entry = old_job.flag_entry;
                        }
                        for c in old_job.contexts {
                            group.contexts.entry(c.hash).or_insert(c);
                        }
                        for inc in old_job.includers {
                            group.includers.insert(inc);
                        }
                    }
                } else if let Some(p) = progress {
                    p.total.fetch_add(1, Relaxed);
                }
                let mut contexts: Vec<IncludeContext> = group.contexts.into_values().collect();
                contexts.sort_unstable_by_key(|c| c.hash);
                let mut includers: Vec<u64> = group.includers.into_iter().collect();
                includers.sort_unstable();
                out.push(Job {
                    path: group.path,
                    flag_entry: group.flag_entry,
                    is_tu: false,
                    contexts,
                    includers,
                });
            }
            out
        };

        let t_pipe = std::time::Instant::now();
        if !jobs.is_empty() {
            idx.stats.waves = 1;
            let pool_threads = rayon::current_num_threads();
            let in_pool = rayon::current_thread_index().is_some();
            let n_workers = if in_pool { pool_threads.saturating_sub(1) } else { pool_threads };
            if n_workers == 0 {
                let mut queue = std::collections::VecDeque::from(jobs);
                loop {
                    while let Some(job) = queue.pop_front() {
                        let res = analyze_one(&job, &cdb_ro, &flag_fps_ro, default_fp, generation, &shared, &overlay, snap, caching, progress);
                        for h in collect_result(&mut idx, &mut cstats, &mut recs, &mut spill, &mut spill_failed, &mut seen, &mut deferred, &mut context_map, &mut completed, job, res) {
                            queue.push_back(h);
                        }
                    }
                    if !deferred.is_empty() {
                        for (pk, j) in deferred.drain() {
                            if !context_map.contains_key(&pk) && seen.insert(pk) {
                                queue.push_back(j);
                                if let Some(p) = progress {
                                    p.total.fetch_add(1, Relaxed);
                                }
                            }
                        }
                        if !queue.is_empty() {
                            continue;
                        }
                    }
                    if !context_map.is_empty() {
                        for j in drain_context_jobs(&mut seen, &mut context_map, &mut completed, &mut recs) {
                            queue.push_back(j);
                        }
                        continue;
                    }
                    break;
                }
            } else {
                let initial = jobs.len();
                let queue = (std::sync::Mutex::new((std::collections::VecDeque::from(jobs), initial)), std::sync::Condvar::new());
                rayon::scope(|s| {
                    let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<(Job, Option<Analysis>)>(PIPELINE_CAP);
                    for _ in 0..n_workers {
                        let q = &queue;
                        let tx = res_tx.clone();
                        let cdb = &cdb_ro;
                        let fps = &flag_fps_ro;
                        let sh = &shared;
                        let ov = &overlay;
                        s.spawn(move |_| {
                            loop {
                                let job = {
                                    let mut g = q.0.lock().unwrap();
                                    loop {
                                        if let Some(j) = g.0.pop_front() {
                                            break Some(j);
                                        }
                                        if g.1 == 0 {
                                            break None;
                                        }
                                        g = q.1.wait(g).unwrap();
                                    }
                                };
                                let Some(j) = job else { break };
                                let res = analyze_one(&j, cdb, fps, default_fp, generation, sh, ov, snap, caching, progress);
                                if tx.send((j, res)).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    drop(res_tx);
                    let mut remaining = initial;
                    while remaining > 0 {
                        let Ok((job, res)) = res_rx.recv() else { break };
                        let mut next = collect_result(&mut idx, &mut cstats, &mut recs, &mut spill, &mut spill_failed, &mut seen, &mut deferred, &mut context_map, &mut completed, job, res);
                        remaining -= 1;
                        if remaining == 0 && next.is_empty() && !deferred.is_empty() {
                            for (pk, j) in deferred.drain() {
                                if !context_map.contains_key(&pk) && seen.insert(pk) {
                                    next.push(j);
                                    if let Some(p) = progress {
                                        p.total.fetch_add(1, Relaxed);
                                    }
                                }
                            }
                        }
                        if remaining == 0 && next.is_empty() && !context_map.is_empty() {
                            next.extend(drain_context_jobs(&mut seen, &mut context_map, &mut completed, &mut recs));
                        }
                        let pushed = next.len();
                        remaining += pushed;
                        let mut g = queue.0.lock().unwrap();
                        g.1 = g.1 - 1 + pushed;
                        for h in next {
                            g.0.push_back(h);
                        }
                        if g.1 == 0 || pushed > 1 {
                            queue.1.notify_all();
                        } else if pushed == 1 {
                            queue.1.notify_one();
                        }
                    }
                });
            }
            idx.stats.rss_after_analyze = crate::base::mem::process_bytes().0.max(idx.stats.rss_after_analyze);
        }
        idx.stats.parallel_wall_ms = t_pipe.elapsed().as_secs_f64() * 1e3;
        let t_absorb = std::time::Instant::now();
        completed.sort_unstable_by(|a, b| a.0.path.cmp(&b.0.path));
        for (job, a) in completed {
            let directives = a.directives;
            let _ = idx.absorb(&job.path, job.flag_entry, job.is_tu, a);
            if let Some(&i) = idx.by_path.get(&path_key(&job.path)) {
                idx.files[i as usize].disk_directives = directives;
            }
        }
        idx.stats.absorb_wall_ms = t_absorb.elapsed().as_secs_f64() * 1e3;
        idx.cdb = cdb_ro;
        idx.flag_fps = flag_fps_ro;
        idx.bulk = false;
        let t = std::time::Instant::now();
        idx.flush();
        idx.stats.flush_wall_ms = t.elapsed().as_secs_f64() * 1e3;
        if let Some(v) = verifier {
            let mismatches = match v {
                Verifier::Thread(h) => h.join().unwrap_or_default(),
                Verifier::Sync(list) => verify_list(list),
            };
            if !mismatches.is_empty() {
                drop(spill);
                drop(snapshot);
                release_workers();
                return Err((std::mem::take(&mut idx.cdb), idx.cfg.clone(), idx.overlay.clone(), mismatches));
            }
        }
        // Each flag set keeps its overlay prologue for the workers; drop overlays
        // after the bulk build while keeping the handful of shared base PCHs warm.
        idx.stats.prologues = idx.shared.clear_prologues();
        idx.stats.base_prologues = idx.shared.base_prologue_stats();
        idx.stats.prologue_metrics = idx.shared.prologue_metrics();
        idx.stats.rss_after_compact = release_workers();
        if let (Some(c), Some(cs)) = (cache_cfg, cstats) {
            idx.stats.cache = Some(cs);
            if spill_failed {
                crate::log!("lightspeed: cache not saved: cannot write {}", c.file().display());
            } else {
                idx.save_cache(&c, snapshot, recs, spill, !forced_dirty.is_empty());
            }
        }
        idx.stats.slowest.sort_unstable_by(|a, b| b.cmp(a));
        idx.stats.slowest.truncate(8);
        Ok(idx)
    }

    /// Writes the next snapshot: records from this build, plus the content
    /// hash of every file any record depends on and the listing of every
    /// directory probed. Skipped when nothing changed.
    fn save_cache(
        &mut self,
        cfg: &CacheConfig,
        snapshot: Option<Snapshot>,
        recs: Vec<(u64, RecSrc)>,
        spill: Option<store::Spill>,
        force_save: bool,
    ) {
        let unchanged = !force_save
            && !snapshot.as_ref().is_some_and(|s| s.upgraded_stats())
            && snapshot.as_ref().is_some_and(|s| s.record_count() == recs.len())
            && self.stats.cache.as_ref().is_some_and(|c| c.hits as usize == recs.len());
        if unchanged {
            return;
        }
        let mut files: Vec<(u64, String, u64, i64, u64)> = Vec::new();
        if let Some(s) = &snapshot {
            files.extend(s.carried_files().iter().cloned());
        }
        files.extend(self.shared.files());
        files.extend(self.files.iter().filter(|f| f.alive && !(f.from_cache && snapshot.is_some())).map(|f| {
            let (m, sz) = f.stat.unwrap_or(store::NO_STAT);
            (path_key(&f.path), f.path.clone(), f.content_hash, m, sz)
        }));
        // The same file seen with two contents means it changed mid-build: never trust it.
        // If two entries disagree in (mtime_ns, size) (or either lacks a prior stat), store NO_STAT.
        files.sort_unstable_by_key(|f| f.0);
        let mut out: Vec<(u64, String, u64, i64, u64)> = Vec::with_capacity(files.len());
        for f in files {
            match out.last_mut() {
                Some(l) if l.0 == f.0 => {
                    if l.2 != f.2 {
                        l.2 = store::UNTRUSTED;
                        l.3 = store::NO_STAT.0;
                        l.4 = store::NO_STAT.1;
                    } else if (l.3, l.4) != (f.3, f.4) {
                        l.3 = store::NO_STAT.0;
                        l.4 = store::NO_STAT.1;
                    }
                }
                _ => out.push(f),
            }
        }
        let dirs = crate::pp::vfs::dir_snapshot();
        let job = store::SaveJob {
            path: cfg.file(),
            fingerprint: store::fingerprint(),
            old: snapshot.map(Snapshot::into_map),
            spill,
            recs,
            files: out,
            dirs,
        };
        if cfg.background_save {
            self.saver = Some(std::thread::spawn(move || {
                let t = std::time::Instant::now();
                match store::save(job) {
                    Ok(b) => crate::log!("lightspeed: cache saved, {} in {:.0} ms", crate::base::mem::mib(b as usize), t.elapsed().as_secs_f64() * 1e3),
                    Err(e) => crate::log!("lightspeed: cache save failed: {e}"),
                }
            }));
        } else {
            let t = std::time::Instant::now();
            let bytes = store::save(job).unwrap_or(0);
            if let Some(c) = self.stats.cache.as_mut() {
                c.saved_bytes = bytes;
                c.save_ms = t.elapsed().as_secs_f64() * 1e3;
            }
        }
    }

    /// Registers an analysed file, tombstoning any previous version. Returns
    /// the included paths that are not indexed yet.
    fn absorb(&mut self, path: &str, flag_entry: Option<u32>, is_tu: bool, a: Analysis) -> Vec<String> {
        let key = path_key(path);
        if let Some(&i) = self.by_path.get(&key)
            && self.files[i as usize].alive
        {
            let (s, e) = self.files[i as usize].syms;
            // Edits that only move declarations leave every index valid.
            if self.db.patch_same_shape(s as usize, e as usize, &a.shard) {
                if let Some(f) = self.db.files.lookup(path) {
                    self.db.files.set_content_hash(f, a.content_hash);
                }
                let f = &mut self.files[i as usize];
                f.path = path.to_owned();
                f.flag_entry = flag_entry;
                f.is_tu |= is_tu;
                f.idents = a.idents;
                f.content_hash = a.content_hash;
                f.stat = a.stat;
                f.from_cache = a.outcome == Outcome::Hit;
                f.stale = false;
                let includes: Vec<_> = a.includes.iter().map(|p| path_key(p)).collect();
                // The include-graph caches are costly to refill, so keep them
                // when the file's includes and scope declarations are unchanged.
                let graph_changed = f.includes != includes || f.decls != a.decls;
                let old_contexts = std::mem::replace(&mut f.contexts, a.contexts);
                f.includes = includes;
                f.decls = a.decls;
                if old_contexts != self.files[i as usize].contexts {
                    let new_contexts = self.files[i as usize].contexts.clone();
                    self.unregister_contexts(key, &old_contexts);
                    self.register_contexts(key, &new_contexts);
                }
                if graph_changed {
                    self.scope_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
                    self.reach_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
                    self.rev_includes = None;
                }
                self.param_cache.remove_range(s as usize..e as usize);
                return a.includes.into_iter().filter(|p| !self.by_path.contains_key(&path_key(p))).collect();
            }
        }
        let was_clean = !self.dirty;
        let t0 = std::time::Instant::now();
        let mut old_range = 0..0;
        let includes: Vec<_> = a.includes.iter().map(|p| path_key(p)).collect();
        let mut graph_changed = true;
        let slot = match self.by_path.get(&key) {
            Some(&i) => {
                let f = &self.files[i as usize];
                if f.alive {
                    old_range = f.syms.0 as usize..f.syms.1 as usize;
                    graph_changed = f.includes != includes || f.decls != a.decls;
                }
                self.kill_slot(i as usize);
                i as usize
            }
            None => {
                self.files.push(FileInfo::default());
                self.by_path.insert(key, (self.files.len() - 1) as u32);
                self.files.len() - 1
            }
        };
        let kill_ms = t0.elapsed().as_secs_f64() * 1e3;
        let t1 = std::time::Instant::now();
        let base = self.db.merge(&a.shard);
        let merge_ms = t1.elapsed().as_secs_f64() * 1e3;
        let n_new = a.shard.len();
        let f = &mut self.files[slot];
        f.path = path.to_owned();
        f.flag_entry = flag_entry;
        f.is_tu |= is_tu;
        f.alive = true;
        f.syms = (base as u32, (base + a.shard.len()) as u32);
        f.idents = a.idents;
        f.content_hash = a.content_hash;
        f.stat = a.stat;
        f.from_cache = a.outcome == Outcome::Hit;
        f.stale = false;
        f.includes = includes;
        f.contexts = a.contexts;
        f.decls = a.decls;
        let new_contexts = f.contexts.clone();
        self.register_contexts(key, &new_contexts);
        let t2 = std::time::Instant::now();
        let old_len = old_range.len();
        let patched = was_clean;
        if patched {
            self.patch_in_place(old_range.clone(), base..base + n_new);
        }
        self.dirty = !patched;
        if !self.bulk {
            crate::log!(
                "lightspeed: absorb {path}: kill {kill_ms:.1} ms, merge {merge_ms:.1} ms, patch {:.1} ms ({} old / {n_new} new symbols, {}; dead {} of {})",
                t2.elapsed().as_secs_f64() * 1e3,
                old_len,
                if patched { "patched in place" } else { "skipped: index already dirty" },
                self.dead_symbols,
                self.db.len(),
            );
        }
        if graph_changed {
            self.scope_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
            self.reach_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
            self.rev_includes = None;
        }
        self.param_cache.remove_range(old_range);
        a.includes.into_iter().filter(|p| !self.by_path.contains_key(&path_key(p))).collect()
    }

    /// Updates the side indexes and hierarchy for one re-merged file without
    /// a global rebuild. Only valid when the indexes were fresh before the file was killed.
    fn patch_in_place(&mut self, old: std::ops::Range<usize>, new: std::ops::Range<usize>) {
        let t = std::time::Instant::now();
        self.db.patch_indexes(old.clone(), new.clone());
        let idx_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = std::time::Instant::now();
        self.hier.patch(&mut self.db, old, new);
        crate::log!("lightspeed: patch: indexes {idx_ms:.1} ms, hierarchy {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    }

    fn kill_slot(&mut self, slot: usize) {
        let key = path_key(&self.files[slot].path);
        let old_contexts = std::mem::take(&mut self.files[slot].contexts);
        if !old_contexts.is_empty() {
            self.unregister_contexts(key, &old_contexts);
        }
        let f = &mut self.files[slot];
        if f.alive && f.syms.1 > f.syms.0 {
            self.db.kill_range(f.syms.0 as usize, f.syms.1 as usize);
            self.dead_symbols += (f.syms.1 - f.syms.0) as usize;
        }
        f.syms = (0, 0);
        f.idents = Vec::new();
        f.includes = Vec::new();
        f.decls = Default::default();
        f.alive = false;
        self.dirty = true;
    }

    fn kill(&mut self, slot: usize) {
        let old = self.files[slot].syms.0 as usize..self.files[slot].syms.1 as usize;
        self.kill_slot(slot);
        self.rev_includes = None;
        self.scope_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.reach_cache.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        self.param_cache.remove_range(old);
    }

    /// Using-directives and namespace aliases that files included (directly
    /// or not) by `file` bring into scope. Cached until any file changes.
    /// Approximate memory held by each part of the index, plus process RSS.
    pub fn memory_report(&self) -> String {
        use crate::base::mem::{mib, process_bytes};
        let (hn, htext, htoks) = self.shared.stats();
        let files: usize = self
            .files
            .iter()
            .map(|f| f.path.capacity() + f.idents.capacity() * 4 + f.includes.capacity() * 8 + f.decls.heap_bytes() + std::mem::size_of::<FileInfo>())
            .sum();
        let idents: usize = self.files.iter().map(|f| f.idents.len()).sum();
        let (rss, peak) = process_bytes();
        let mut s = format!(
            "  memory: rss {} (peak {}, after analyze {}, after compaction {}) | peak wave results {} (biggest file {}: {})\n  header cache: {hn} entries, text {}, tokens {}\n  symbol db {}:",
            mib(rss),
            mib(peak),
            mib(self.stats.rss_after_analyze),
            mib(self.stats.rss_after_compact),
            mib(self.stats.peak_wave_bytes),
            mib(self.stats.biggest_result.0),
            self.stats.biggest_result.1,
            mib(htext),
            mib(htoks),
            mib(self.db.heap_bytes()),
        );
        for (label, b) in self.db.heap_breakdown() {
            s.push_str(&format!(" {label} {},", mib(b)));
        }
        s.push_str(&format!("\n  hierarchy {} | per-file info {} ({} files, {idents} ident hashes)", mib(self.hier.heap_bytes()), mib(files), self.files.len()));
        s.push_str(&format!(
            "\n  force-include prologues dropped after the build: {} flag sets, {} (shared bases retained: {}, {})",
            self.stats.prologues.0,
            mib(self.stats.prologues.1),
            self.stats.base_prologues.0,
            mib(self.stats.base_prologues.1),
        ));
        s.push_str("\n  workers (all threads):");
        for (label, m) in WORKER_MEM_LABELS.iter().zip(&WORKER_MEM) {
            s.push_str(&format!(" {label} {},", mib(m.load(std::sync::atomic::Ordering::Relaxed))));
        }
        s.push_str(&format!(" output trims {}", OUTPUT_TRIMS.load(std::sync::atomic::Ordering::Relaxed)));
        s
    }

    /// Live files that `file` includes directly.
    pub fn included_files(&self, file: usize) -> impl Iterator<Item = usize> + '_ {
        self.files[file].includes.iter().filter_map(|k| self.by_path.get(k)).map(|&i| i as usize).filter(|&i| self.files[i].alive)
    }

    /// Returns any entered header paths that are not yet alive in `self.by_path`.
    pub fn entered_headers_indexed(&self, entered: &[String]) -> Vec<String> {
        let mut missing = Vec::new();
        for p in entered {
            let key = path_key(p);
            let alive = self.by_path.get(&key).is_some_and(|&i| self.files[i as usize].alive);
            if !alive {
                missing.push(p.clone());
            }
        }
        missing
    }

    /// Resolves every entered header path to its live index in `self.files`,
    /// strictly excluding `main_file`. Returns `None` if any entered header is
    /// not yet alive in `self`.
    pub fn entered_header_indices(&self, main_file: usize, entered: &[String]) -> Option<Vec<usize>> {
        let mut indices = Vec::with_capacity(entered.len());
        for p in entered {
            let key = path_key(p);
            let &idx = self.by_path.get(&key)?;
            let idx = idx as usize;
            if !self.files[idx].alive {
                return None;
            }
            if idx != main_file {
                indices.push(idx);
            }
        }
        Some(indices)
    }

    /// True if `name` appears in `FileInfo::idents` of any file in `file_indices`.
    #[inline]
    pub fn ident_in_any_file(&self, file_indices: &[usize], name: &str) -> bool {
        let h = ident_hash(name);
        file_indices.iter().any(|&fi| self.files[fi].idents.binary_search(&h).is_ok())
    }

    /// Lazily indexes any headers in `missing` that are not yet alive in `self`,
    /// using `flag_entry`. Returns `true` if any header was newly indexed (the
    /// caller should call [`Self::flush`] before querying).
    pub fn index_missing_headers(&mut self, missing: &[String], flag_entry: Option<u32>) -> bool {
        if !self.cfg.index_headers || missing.is_empty() {
            return false;
        }
        let mut any = false;
        let mut seen: hashbrown::HashSet<u64, FxBuildHasher> = Default::default();
        for p in missing {
            let mut norm = p.clone();
            normalize_path(&mut norm);
            let key = path_key(&norm);
            if !seen.insert(key) {
                continue;
            }
            if self.by_path.get(&key).is_some_and(|&i| self.files[i as usize].alive) {
                continue;
            }
            let loaded;
            let overlay_text;
            let text = match self.overlay.get(&norm) {
                Some(OverlayEntry::Text(t)) => {
                    overlay_text = t;
                    &overlay_text
                }
                Some(OverlayEntry::Deleted) => continue,
                None => {
                    let Ok(sf) = SourceFile::load(&norm) else {
                        continue;
                    };
                    loaded = sf;
                    self.texts.put(&norm, loaded.text());
                    loaded.text()
                }
            };
            let (flags, hash) = flags_of(&self.cdb, flag_entry);
            let a = self.worker.analyze(&norm, text, flags, hash, None);
            let new_dir = a.directives;
            let _ = self.absorb(&norm, flag_entry, false, a);
            if let Some(&i) = self.by_path.get(&key) {
                self.files[i as usize].disk_directives = new_dir;
            }
            any = true;
        }
        any
    }

    /// `file` and every file it includes, directly or not.
    pub fn reachable_files(&self, file: usize) -> std::sync::Arc<hashbrown::HashSet<u32, FxBuildHasher>> {
        if let Ok(c) = self.reach_cache.read()
            && let Some(r) = c.get(&file)
        {
            return r.clone();
        }
        let mut seen: hashbrown::HashSet<u32, FxBuildHasher> = Default::default();
        let mut stack = vec![file];
        while let Some(f) = stack.pop() {
            if !seen.insert(f as u32) {
                continue;
            }
            stack.extend(self.files[f].includes.iter().filter_map(|k| self.by_path.get(k)).map(|&i| i as usize).filter(|&i| self.files[i].alive));
        }
        let r = std::sync::Arc::new(seen);
        if let Ok(mut c) = self.reach_cache.write() {
            c.insert(file, r.clone());
        }
        r
    }

    pub fn included_decls(&self, file: usize) -> std::sync::Arc<crate::scope_decls::ScopeDecls> {
        if let Ok(c) = self.scope_cache.read()
            && let Some(d) = c.get(&file)
        {
            return d.clone();
        }
        let mut out = crate::scope_decls::ScopeDecls::default();
        let mut seen: hashbrown::HashSet<usize, FxBuildHasher> = Default::default();
        let mut stack = vec![file];
        while let Some(f) = stack.pop() {
            if !seen.insert(f) {
                continue;
            }
            let info = &self.files[f];
            if f != file {
                out.merge(&info.decls);
            }
            stack.extend(info.includes.iter().filter_map(|k| self.by_path.get(k)).map(|&i| i as usize).filter(|&i| self.files[i].alive));
        }
        out.normalize();
        let d = std::sync::Arc::new(out);
        if let Ok(mut c) = self.scope_cache.write() {
            c.insert(file, d.clone());
        }
        d
    }

    pub fn file_index(&self, path: &str) -> Option<usize> {
        let key = if crate::pp::vfs::needs_normalize(path) {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            path_key(&p)
        } else {
            path_key(path)
        };
        self.by_path.get(&key).map(|&i| i as usize).filter(|&i| self.files[i].alive)
    }

    /// Entry whose directory shares the longest prefix with `path`: the best
    /// guess at flags for a file the compile database does not list.
    fn nearest_entry(&self, path: &str) -> Option<u32> {
        nearest_entry_in(&self.cdb, path)
    }

    /// Invalidates cached preprocessor + shared header state for `path`
    /// (including `name_key` miss dependencies and include resolutions).
    pub fn invalidate_path(&mut self, path: &str) {
        self.worker.pp.invalidate_path(path);
    }

    /// Invalidates cached preprocessor + shared header directive state for `key`
    /// while keeping `#include` path resolutions intact.
    pub fn invalidate_content(&mut self, key: u64) {
        self.worker.pp.invalidate_content(key);
    }

    /// Re-indexes `path`. `text` overrides the disk contents (unsaved
    /// buffer); `None` reads the file, and removes it from the index if it is gone.
    /// Newly reachable headers are indexed too. Call [`Self::flush`] before querying.
    pub fn update(&mut self, path: &str, text: Option<&str>) {
        let mut root = path.to_owned();
        normalize_path(&mut root);
        let mut seen_pending: rustc_hash::FxHashSet<u64> = rustc_hash::FxHashSet::default();
        seen_pending.insert(path_key(&root));
        let mut pending: Vec<(String, Option<u32>)> = vec![(root, None)];
        let mut first = true;
        while let Some((p, inherited)) = pending.pop() {
            let is_buffer = text.is_some() && first;
            // What dependents last saw of this file, to tell whether a directive change reaches them.
            let seen_dir = self.by_path.get(&path_key(&p)).map(|&i| &self.files[i as usize]).filter(|f| f.alive).map(|f| f.disk_directives);
            let prior = seen_dir.filter(|&d| d == 0).and_then(|_| self.texts.peek(&p));
            let loaded;
            let overlay_text;
            let src = match text.filter(|_| first) {
                Some(t) => {
                    // An unsaved buffer: the store keeps mirroring the disk.
                    self.texts.remove(&p);
                    t
                }
                None => match self.overlay.get(&p) {
                    Some(OverlayEntry::Text(t)) => {
                        self.texts.remove(&p);
                        overlay_text = t;
                        &overlay_text
                    }
                    Some(OverlayEntry::Deleted) => {
                        self.worker.pp.invalidate_path(&p);
                        if seen_dir.is_some() {
                            self.mark_dependents_stale(&p);
                        }
                        self.remove(&p);
                        first = false;
                        continue;
                    }
                    None => {
                        crate::pp::vfs::invalidate_dir_of(&p);
                        match SourceFile::load(&p) {
                            Ok(s) => {
                                loaded = s;
                                self.texts.put(&p, loaded.text());
                                loaded.text()
                            }
                            Err(_) => {
                                self.worker.pp.invalidate_path(&p);
                                if seen_dir.is_some() {
                                    self.mark_dependents_stale(&p);
                                }
                                self.remove(&p);
                                first = false;
                                continue;
                            }
                        }
                    }
                },
            };
            let is_root = std::mem::replace(&mut first, false);
            let existing = self.by_path.get(&path_key(&p)).map(|&i| i as usize);
            let was_alive = existing.is_some_and(|i| self.files[i].alive);
            let (flag_entry, is_tu) = match existing {
                Some(i) => (self.files[i].flag_entry, self.files[i].is_tu),
                None => {
                    let entry = inherited.or_else(|| self.cdb.index_of(&p).map(|i| i as u32)).or_else(|| self.nearest_entry(&p));
                    (entry, self.cdb.get(&p).is_some())
                }
            };
            if is_buffer && was_alive {
                self.worker.pp.invalidate_content(path_key(&p));
            } else {
                crate::pp::vfs::invalidate_dir_of(&p);
                self.worker.pp.invalidate_path(&p);
            }
            let old_contexts = existing.map(|i| self.files[i].contexts.clone()).unwrap_or_default();
            let (flags, hash) = flags_of(&self.cdb, flag_entry);
            let t = std::time::Instant::now();
            let (inl_ctxs, inl_includers) = self.contexts_for(path_key(&p));
            let a = if inl_ctxs.is_empty() {
                self.worker.analyze(&p, src, flags, hash, None)
            } else {
                self.worker.analyze_with_contexts(&p, src, flags, hash, &inl_ctxs, &inl_includers, None)
            };
            if is_root {
                self.capture_links(&p, src);
            }
            let analyze_ms = t.elapsed().as_secs_f64() * 1e3;
            let [_, pp_us, parse_us, lex_us, scope_us, _] = a.times;
            let t = std::time::Instant::now();
            let was_dirty = self.dirty;
            let new_dir = a.directives;
            let new_contexts = a.contexts.clone();
            let new_ctx_targets: rustc_hash::FxHashSet<u64> = new_contexts.iter().map(|c| path_key(&c.path)).collect();
            let inc = self.absorb(&p, flag_entry, is_tu, a);
            if let Some(&i) = self.by_path.get(&path_key(&p)) {
                self.files[i as usize].disk_directives = new_dir;
            }
            // Unknown history (loaded from the cache, not stored) counts as changed.
            if let Some(old) = seen_dir.map(|d| if d != 0 { d } else { prior.as_deref().map_or(0, directive_hash) })
                && old != new_dir
            {
                self.mark_dependents_stale(&p);
            }
            crate::log!(
                "lightspeed: reindex {p}: analyze {analyze_ms:.1} ms (preprocess {:.1}, parse {:.1}, lex {:.1}, scopes {:.1}), absorb {:.1} ms, {}",
                pp_us as f64 / 1e3,
                parse_us as f64 / 1e3,
                lex_us as f64 / 1e3,
                scope_us as f64 / 1e3,
                t.elapsed().as_secs_f64() * 1e3,
                if self.dirty && !was_dirty { "shape changed (full index rebuild pending)" } else { "same shape or already dirty" },
            );
            if self.cfg.index_headers {
                let mut reindex_inls: Vec<String> = Vec::new();
                if old_contexts != new_contexts {
                    let mut seen_inl: rustc_hash::FxHashSet<u64> = Default::default();
                    for c in old_contexts.iter().chain(new_contexts.iter()) {
                        let k = path_key(&c.path);
                        if k != path_key(&p) && seen_inl.insert(k) {
                            reindex_inls.push(c.path.clone());
                        }
                    }
                }
                pending.extend(
                    inc.into_iter()
                        .filter(|h| !new_ctx_targets.contains(&path_key(h)) && seen_pending.insert(path_key(h)))
                        .map(|h| (h, flag_entry)),
                );
                if is_root
                    && let Some(d) = self.diags.get(&path_key(&p))
                {
                    let missing = self.entered_headers_indexed(&d.entered_headers);
                    pending.extend(
                        missing
                            .into_iter()
                            .filter(|h| !new_ctx_targets.contains(&path_key(h)) && seen_pending.insert(path_key(h)))
                            .map(|h| (h, flag_entry)),
                    );
                }
                pending.extend(reindex_inls.into_iter().map(|h| (h, flag_entry)));
            }
        }
    }

    /// Re-analyses a batch of modified files in parallel across all CPU cores, then absorbs
    /// the resulting shards on the calling thread. Falls back to [`Self::update`] for 0–1 files.
    pub fn update_batch(&mut self, batch: &[(String, Option<std::sync::Arc<str>>)]) {
        if batch.is_empty() {
            return;
        }
        if batch.len() == 1 {
            self.update(&batch[0].0, batch[0].1.as_deref());
            return;
        }
        // Deduplicate by normalized path (last entry wins).
        let mut dedup: Vec<(String, Option<std::sync::Arc<str>>)> = Vec::with_capacity(batch.len());
        let mut seen_idx: HashMap<u64, usize, FxBuildHasher> = HashMap::with_hasher(FxBuildHasher);
        for (raw_path, text) in batch {
            let mut p = raw_path.clone();
            normalize_path(&mut p);
            let k = path_key(&p);
            if let Some(&slot) = seen_idx.get(&k) {
                dedup[slot].1 = text.clone();
            } else {
                seen_idx.insert(k, dedup.len());
                dedup.push((p, text.clone()));
            }
        }
        if dedup.len() == 1 {
            self.update(&dedup[0].0, dedup[0].1.as_deref());
            return;
        }

        struct PreparedItem {
            path: String,
            src: std::sync::Arc<str>,
            seen_dir: Option<u64>,
            prior: Option<std::sync::Arc<str>>,
            flag_entry: Option<u32>,
            is_tu: bool,
            old_contexts: Vec<IncludeContext>,
            inl_ctxs: Vec<IncludeContext>,
            inl_includers: Vec<u64>,
        }

        let t_total = std::time::Instant::now();
        let mut prepared: Vec<PreparedItem> = Vec::with_capacity(dedup.len());
        for (p, text) in dedup {
            let key = path_key(&p);
            let is_buffer = text.is_some();
            let seen_dir = self.by_path.get(&key).map(|&i| &self.files[i as usize]).filter(|f| f.alive).map(|f| f.disk_directives);
            let prior = seen_dir.filter(|&d| d == 0).and_then(|_| self.texts.peek(&p));
            let src: std::sync::Arc<str> = match text {
                Some(t) => {
                    self.texts.remove(&p);
                    t
                }
                None => match self.overlay.get(&p) {
                    Some(OverlayEntry::Text(t)) => {
                        self.texts.remove(&p);
                        t
                    }
                    Some(OverlayEntry::Deleted) => {
                        self.worker.pp.invalidate_path(&p);
                        if seen_dir.is_some() {
                            self.mark_dependents_stale(&p);
                        }
                        self.remove(&p);
                        continue;
                    }
                    None => {
                        crate::pp::vfs::invalidate_dir_of(&p);
                        match SourceFile::load(&p) {
                            Ok(s) => {
                                let arc: std::sync::Arc<str> = std::sync::Arc::from(s.text());
                                self.texts.put(&p, &arc);
                                arc
                            }
                            Err(_) => {
                                self.worker.pp.invalidate_path(&p);
                                if seen_dir.is_some() {
                                    self.mark_dependents_stale(&p);
                                }
                                self.remove(&p);
                                continue;
                            }
                        }
                    }
                },
            };
            let existing = self.by_path.get(&key).map(|&i| i as usize);
            let was_alive = existing.is_some_and(|i| self.files[i].alive);
            let (flag_entry, is_tu) = match existing {
                Some(i) => (self.files[i].flag_entry, self.files[i].is_tu),
                None => {
                    let entry = self.cdb.index_of(&p).map(|i| i as u32).or_else(|| self.nearest_entry(&p));
                    (entry, self.cdb.get(&p).is_some())
                }
            };
            if is_buffer && was_alive {
                self.worker.pp.invalidate_content(key);
            } else {
                crate::pp::vfs::invalidate_dir_of(&p);
                self.worker.pp.invalidate_path(&p);
            }
            let old_contexts = existing.map(|i| self.files[i].contexts.clone()).unwrap_or_default();
            let (inl_ctxs, inl_includers) = self.contexts_for(key);
            prepared.push(PreparedItem { path: p, src, seen_dir, prior, flag_entry, is_tu, old_contexts, inl_ctxs, inl_includers });
        }

        if prepared.is_empty() {
            return;
        }

        let shared = &self.shared;
        let overlay = &self.overlay;
        let cdb = &self.cdb;
        let analyzed: Vec<Analysis> = prepared
            .par_iter()
            .map_init(
                || {
                    let mut w = Worker::new(shared, overlay);
                    w.pp.set_snapshotting(true);
                    w
                },
                |w, item| {
                    let (flags, hash) = flags_of(cdb, item.flag_entry);
                    if item.inl_ctxs.is_empty() {
                        w.analyze(&item.path, &item.src, flags, hash, None)
                    } else {
                        w.analyze_with_contexts(&item.path, &item.src, flags, hash, &item.inl_ctxs, &item.inl_includers, None)
                    }
                },
            )
            .collect();

        let mut followups: Vec<(String, Option<u32>)> = Vec::new();
        let mut seen_followup: rustc_hash::FxHashSet<u64> = prepared.iter().map(|it| path_key(&it.path)).collect();
        let batch_len = prepared.len();
        for (item, a) in prepared.into_iter().zip(analyzed) {
            let key = path_key(&item.path);
            let new_dir = a.directives;
            let new_contexts = a.contexts.clone();
            let new_ctx_targets: rustc_hash::FxHashSet<u64> = new_contexts.iter().map(|c| path_key(&c.path)).collect();
            let inc = self.absorb(&item.path, item.flag_entry, item.is_tu, a);
            if let Some(&i) = self.by_path.get(&key) {
                self.files[i as usize].disk_directives = new_dir;
            }
            if let Some(old) = item.seen_dir.map(|d| if d != 0 { d } else { item.prior.as_deref().map_or(0, directive_hash) })
                && old != new_dir
            {
                self.mark_dependents_stale(&item.path);
            }
            if self.cfg.index_headers {
                if item.old_contexts != new_contexts {
                    for c in item.old_contexts.iter().chain(new_contexts.iter()) {
                        let k = path_key(&c.path);
                        if k != key && seen_followup.insert(k) {
                            followups.push((c.path.clone(), item.flag_entry));
                        }
                    }
                }
                for h in inc {
                    let k = path_key(&h);
                    if !new_ctx_targets.contains(&k) && seen_followup.insert(k) {
                        followups.push((h, item.flag_entry));
                    }
                }
                if let Some(d) = self.diags.get(&key) {
                    for h in self.entered_headers_indexed(&d.entered_headers) {
                        let k = path_key(&h);
                        if !new_ctx_targets.contains(&k) && seen_followup.insert(k) {
                            followups.push((h, item.flag_entry));
                        }
                    }
                }
            }
        }
        crate::log!("lightspeed: parallel batch reindex of {batch_len} files in {:.1} ms ({} follow-up headers)", t_total.elapsed().as_secs_f64() * 1e3, followups.len());
        if !followups.is_empty() {
            let next: Vec<(String, Option<std::sync::Arc<str>>)> = followups.into_iter().map(|(p, _)| (p, None)).collect();
            self.update_batch(&next);
        }
    }

    /// Flags every file that includes `path`, directly or not, as analysed against an out-of-date header.
    pub fn mark_dependents_stale(&mut self, path: &str) {
        let rev = self.rev_includes.get_or_insert_with(|| {
            let mut m: HashMap<u64, Vec<u32>, FxBuildHasher> = HashMap::with_hasher(FxBuildHasher);
            for (i, f) in self.files.iter().enumerate().filter(|(_, f)| f.alive) {
                for &k in &f.includes {
                    m.entry(k).or_default().push(i as u32);
                }
            }
            m
        });
        let start = path_key(path);
        let mut seen: hashbrown::HashSet<u32, FxBuildHasher> = Default::default();
        let mut found = Vec::new();
        let mut stack = vec![start];
        while let Some(k) = stack.pop() {
            for &f in rev.get(&k).into_iter().flatten() {
                let info = &self.files[f as usize];
                if info.alive && seen.insert(f) {
                    let key = path_key(&info.path);
                    if key != start {
                        found.push(f);
                        stack.push(key);
                    }
                }
            }
        }
        let eager = found.len() <= STALE_EAGER_LIMIT;
        for f in found {
            if !std::mem::replace(&mut self.files[f as usize].stale, true) && eager {
                self.stale_queue.push(f);
            }
        }
    }

    /// Marks `path` as stale so the next apply re-analyses it even if its own text is unchanged.
    pub fn mark_stale(&mut self, path: &str) {
        if let Some(i) = self.file_index(path) {
            self.files[i].stale = true;
        }
    }

    /// Whether `path` was analysed against a header that has since changed. Clears the flag: the caller refreshes it.
    pub fn take_stale(&mut self, path: &str) -> bool {
        self.file_index(path).is_some_and(|i| std::mem::replace(&mut self.files[i].stale, false))
    }

    /// Whether stale files are waiting to be refreshed in the background.
    pub fn has_queued_stale(&self) -> bool {
        !self.stale_queue.is_empty()
    }

    /// The next stale file to refresh in the background, with its flag cleared.
    pub fn next_stale(&mut self) -> Option<String> {
        while let Some(f) = self.stale_queue.pop() {
            let info = &mut self.files[f as usize];
            if info.alive && std::mem::replace(&mut info.stale, false) {
                return Some(info.path.clone());
            }
        }
        None
    }

    /// Pre-processes `path` so the first edit after opening it is as cheap as
    /// the later ones (header directives are cached, the prologue snapshotted).
    /// Does not touch the symbol database.
    pub fn warm(&mut self, path: &str, text: &str) {
        let mut p = path.to_owned();
        normalize_path(&mut p);
        let flag_entry = match self.by_path.get(&path_key(&p)) {
            Some(&i) => self.files[i as usize].flag_entry,
            None => self.cdb.index_of(&p).map(|i| i as u32).or_else(|| self.nearest_entry(&p)),
        };
        let (flags, hash) = flags_of(&self.cdb, flag_entry);
        self.worker.warm(&p, text, flags, hash);
        self.capture_links(&p, text);
        if self.cfg.index_headers
            && let Some(missing) = self.diags.get(&path_key(&p)).map(|d| self.entered_headers_indexed(&d.entered_headers))
            && !missing.is_empty()
            && self.index_missing_headers(&missing, flag_entry)
        {
            self.flush();
        }
    }

    /// Returns the distinct `FlagSet`s with shared base prologues for the given paths.
    pub fn open_doc_base_flag_sets<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Vec<FlagSet> {
        let pp_cfg = PpConfig::default();
        let mut seen: hashbrown::HashSet<u64, FxBuildHasher> = Default::default();
        let mut out = Vec::new();
        for path in paths {
            let mut p = path.to_owned();
            normalize_path(&mut p);
            let flag_entry = match self.by_path.get(&path_key(&p)) {
                Some(&i) => self.files[i as usize].flag_entry,
                None => self.cdb.index_of(&p).map(|i| i as u32).or_else(|| self.nearest_entry(&p)),
            };
            let (flags, _) = flags_of(&self.cdb, flag_entry);
            if let Some(bk) = crate::pp::base_prologue_key(flags, &pp_cfg)
                && seen.insert(bk)
            {
                out.push(flags.clone());
            }
        }
        out
    }

    /// Warms the compressed text store, shared header directive streams and
    /// force-include prologues in parallel across the thread pool.
    pub fn warm_caches(&self) {
        let files: Vec<(String, bool)> = self.live_files().map(|(_, f)| (f.path.clone(), f.is_tu)).collect();
        let store = &self.texts;
        let shared = &self.shared;
        let overlay = &self.overlay;
        files.par_iter().for_each(|(p, is_tu)| {
            if overlay.get(p).is_some() {
                return;
            }
            if let Some(text) = store.get(p)
                && !*is_tu
            {
                shared.warm_header(p, &text, overlay);
            }
        });
        let flag_sets: Vec<&FlagSet> = self.cdb.flag_sets.iter().filter(|f| !f.force_includes.is_empty()).collect();
        flag_sets.par_iter().for_each(|flags| {
            let mut w = Worker::new(shared, overlay);
            w.warm("", "", flags, flags.hash());
        });
    }
}

/// Result of diffing a new `CompileDb` against the currently indexed files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CdbDiff {
    /// TUs added or whose compilation flags changed.
    pub dirty_tus: Vec<String>,
    /// Headers whose effective compilation flags changed.
    pub dirty_headers: Vec<String>,
    /// TUs removed from the compile database.
    pub removed_tus: Vec<String>,
}

impl CdbDiff {
    pub fn is_empty(&self) -> bool {
        self.dirty_tus.is_empty() && self.dirty_headers.is_empty() && self.removed_tus.is_empty()
    }
}

fn dir_components(path: &str) -> impl Iterator<Item = &str> {
    let dir = match path.rfind(['/', '\\']) {
        Some(i) => &path[..i],
        None => "",
    };
    dir.split(['/', '\\']).filter(|s| !s.is_empty())
}

pub(crate) fn nearest_entry_in(cdb: &CompileDb, path: &str) -> Option<u32> {
    if cdb.entries.is_empty() {
        return None;
    }
    let score = |entry_file: &str| {
        let mut ea = dir_components(entry_file);
        let mut pb = dir_components(path);
        let mut matched = 0usize;
        let mut extra = 0usize;
        loop {
            match (ea.next(), pb.next()) {
                (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => matched += 1,
                (Some(_), _) => {
                    extra = 1 + ea.count();
                    break;
                }
                (None, _) => break,
            }
        }
        (matched, std::cmp::Reverse(extra))
    };
    cdb.entries.iter().enumerate().max_by_key(|(_, e)| score(&e.file)).map(|(i, _)| i as u32)
}

impl Index {
    /// Computes which TUs/headers would be added, changed, or removed by switching to `new_cdb`.
    pub fn diff_cdb(&self, new_cdb: &CompileDb) -> CdbDiff {
        let mut diff = CdbDiff::default();
        for f in &self.files {
            if !f.alive {
                continue;
            }
            let old_hash = flags_of(&self.cdb, f.flag_entry).1;
            if f.is_tu {
                match new_cdb.index_of(&f.path) {
                    Some(new_i) => {
                        if new_cdb.entries[new_i].flags_hash != old_hash {
                            diff.dirty_tus.push(f.path.clone());
                        }
                    }
                    None => diff.removed_tus.push(f.path.clone()),
                }
            } else {
                let new_entry = f
                    .flag_entry
                    .and_then(|old_i| self.cdb.entries.get(old_i as usize))
                    .and_then(|old_e| new_cdb.index_of(&old_e.file).map(|i| i as u32))
                    .or_else(|| nearest_entry_in(new_cdb, &f.path));
                let new_hash = flags_of(new_cdb, new_entry).1;
                if new_hash != old_hash {
                    diff.dirty_headers.push(f.path.clone());
                }
            }
        }
        for e in &new_cdb.entries {
            let live_tu = self.by_path.get(&path_key(&e.file)).is_some_and(|&i| {
                let f = &self.files[i as usize];
                f.alive && f.is_tu
            });
            if !live_tu {
                diff.dirty_tus.push(e.file.clone());
            }
        }
        diff
    }

    /// Replaces `self.cdb` with `new_cdb`, remapping all unchanged `flag_entry` indices in-place,
    /// removing TUs dropped from the CDB, and returning the remaining dirty TUs/headers to re-index.
    pub fn apply_cdb(&mut self, new_cdb: CompileDb) -> CdbDiff {
        let mut diff = CdbDiff::default();
        for f in &mut self.files {
            if !f.alive {
                continue;
            }
            let old_hash = flags_of(&self.cdb, f.flag_entry).1;
            if f.is_tu {
                match new_cdb.index_of(&f.path) {
                    Some(new_i) => {
                        f.flag_entry = Some(new_i as u32);
                        if new_cdb.entries[new_i].flags_hash != old_hash {
                            diff.dirty_tus.push(f.path.clone());
                        }
                    }
                    None => {
                        f.flag_entry = None;
                        diff.removed_tus.push(f.path.clone());
                    }
                }
            } else {
                let new_entry = f
                    .flag_entry
                    .and_then(|old_i| self.cdb.entries.get(old_i as usize))
                    .and_then(|old_e| new_cdb.index_of(&old_e.file).map(|i| i as u32))
                    .or_else(|| nearest_entry_in(&new_cdb, &f.path));
                f.flag_entry = new_entry;
                let new_hash = flags_of(&new_cdb, new_entry).1;
                if new_hash != old_hash {
                    diff.dirty_headers.push(f.path.clone());
                }
            }
        }
        for (new_i, e) in new_cdb.entries.iter().enumerate() {
            match self.by_path.get(&path_key(&e.file)).copied() {
                Some(idx) => {
                    let f = &mut self.files[idx as usize];
                    if !f.alive || !f.is_tu {
                        f.flag_entry = Some(new_i as u32);
                        f.is_tu = true;
                        diff.dirty_tus.push(e.file.clone());
                    }
                }
                None => {
                    diff.dirty_tus.push(e.file.clone());
                }
            }
        }
        self.cdb = new_cdb;
        for p in &diff.removed_tus {
            self.remove(p);
        }
        diff
    }

    pub fn remove(&mut self, path: &str) {
        self.texts.remove(path);
        if let Some(i) = self.file_index(path) {
            let was_clean = !self.dirty;
            let old = self.files[i].syms.0 as usize..self.files[i].syms.1 as usize;
            self.kill(i);
            if was_clean {
                let end = self.db.len();
                self.patch_in_place(old, end..end);
                self.dirty = false;
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Housekeeping for idle moments: compacts when tombstones pile up (this renumbers
    /// symbols and rebuilds the indexes, O(symbols)). True if it did.
    pub fn maintain(&mut self) -> bool {
        let over_cap = self.cfg.compact_max_dead > 0 && self.dead_symbols >= self.cfg.compact_max_dead;
        if !over_cap && self.dead_symbols * 100 <= self.db.len() * self.cfg.compact_percent {
            return false;
        }
        self.dirty = true;
        self.flush_with(true);
        true
    }

    /// Discards incrementally patched indexes and hierarchy and rebuilds them
    /// from the symbol tables. Used as the reference when testing patching.
    pub fn rebuild_all(&mut self) {
        self.dirty = true;
        self.flush();
    }

    /// Rebuilds name/children indexes and the hierarchy if anything changed,
    /// compacting first when tombstones pile up. O(symbols).
    pub fn flush(&mut self) {
        self.flush_with(false);
    }

    fn flush_with(&mut self, force_compact: bool) {
        if !self.dirty {
            return;
        }
        if force_compact || self.dead_symbols * 100 > self.db.len() * self.cfg.compact_percent {
            let map = self.db.compact();
            for f in self.files.iter_mut().filter(|f| f.alive) {
                f.syms = (map[f.syms.0 as usize], map[f.syms.1 as usize]);
            }
            self.dead_symbols = 0;
            self.param_cache.clear();
        }
        let t = std::time::Instant::now();
        self.db.rebuild_indexes();
        let idx_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = std::time::Instant::now();
        self.hier = Hierarchy::build(&mut self.db);
        self.dirty = false;
        crate::log!("lightspeed: flush: indexes {idx_ms:.1} ms, hierarchy {:.1} ms ({} symbols)", t.elapsed().as_secs_f64() * 1e3, self.db.len());
    }

    /// Live symbols declared in file `fi`.
    pub fn file_symbols(&self, fi: usize) -> impl Iterator<Item = SymbolId> {
        let (a, b) = self.files[fi].syms;
        (a..b).map(|i| SymbolId::from_usize(i as usize))
    }

    pub fn live_files(&self) -> impl Iterator<Item = (usize, &FileInfo)> {
        self.files.iter().enumerate().filter(|(_, f)| f.alive)
    }

    pub fn dead_symbols(&self) -> usize {
        self.dead_symbols
    }
}

#[cfg(test)]
mod tests {
    use super::nearest_entry_in;
    use crate::workspace::compile_commands::CompileDb;

    fn cdb_with_files(files: &[&str]) -> CompileDb {
        let entries: Vec<serde_json::Value> = files
            .iter()
            .map(|f| {
                serde_json::json!({
                    "directory": "D:/repo",
                    "file": f,
                    "arguments": ["clang++", "-c", f]
                })
            })
            .collect();
        CompileDb::from_json(&serde_json::to_string(&entries).unwrap()).unwrap()
    }

    #[test]
    fn nearest_entry_in_scores_whole_directory_components() {
        // `src/foobar/a.cpp` has a longer raw byte prefix with `src/foo/new.cpp` than `src/b.cpp`,
        // but shares the same 3 directory components (`D:`, `repo`, `src`) while having 1 extra
        // unmatched directory component (`foobar`). `src/b.cpp` must win.
        let cdb = cdb_with_files(&["D:/repo/src/foobar/a.cpp", "D:/repo/src/b.cpp"]);
        let idx = nearest_entry_in(&cdb, "D:/repo/src/foo/new.cpp").unwrap() as usize;
        assert_eq!(cdb.entries[idx].file, "D:/repo/src/b.cpp");

        // Adding an entry under `src/foo/sub/` matches 4 components and beats `src/b.cpp`.
        let cdb2 = cdb_with_files(&[
            "D:/repo/src/foobar/a.cpp",
            "D:/repo/src/b.cpp",
            "D:/repo/src/foo/sub/c.cpp",
        ]);
        let idx2 = nearest_entry_in(&cdb2, r"D:\REPO\SRC\FOO\new.cpp").unwrap() as usize;
        assert_eq!(cdb2.entries[idx2].file, "D:/repo/src/foo/sub/c.cpp");
    }

    #[test]
    fn analyze_one_skips_disk_cache_for_overlaid_and_tombstoned_files() {
        use std::sync::Arc;
        use crate::pp::vfs::OverlayStore;
        use crate::store::CacheConfig;
        use super::{Index, IndexConfig};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().replace('\\', "/");
        let a = format!("{root}/a.cpp");
        let b = format!("{root}/b.cpp");
        let cache_dir = dir.path().join("cache");
        std::fs::write(&a, "int disk_a = 1;\n").unwrap();
        std::fs::write(&b, "int disk_b = 2;\n").unwrap();
        let cdb_json = serde_json::to_string(&serde_json::json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap();

        // Populate disk cache synchronously with initial disk contents.
        let cdb1 = CompileDb::from_json(&cdb_json).unwrap();
        let cache_cfg = CacheConfig { dir: cache_dir.clone(), background_save: false };
        let idx1 = Index::build(cdb1, IndexConfig { cache: Some(cache_cfg.clone()), ..Default::default() });
        assert!(!idx1.db.lookup("disk_a").is_empty());
        assert!(!idx1.db.lookup("disk_b").is_empty());
        assert!(cache_dir.exists(), "expected disk cache directory to be written");

        // Rebuild against the same cache with `a.cpp` overlaid and `b.cpp` tombstoned.
        let overlay = Arc::new(OverlayStore::new());
        overlay.put(&a, Arc::from("int overlay_a = 99;\n"));
        overlay.delete(&b);
        let cdb2 = CompileDb::from_json(&cdb_json).unwrap();
        let idx2 = Index::build_with_overlay(
            cdb2,
            IndexConfig { cache: Some(cache_cfg), ..Default::default() },
            None,
            overlay,
        );
        assert!(!idx2.db.lookup("overlay_a").is_empty(), "overlaid file must bypass disk cache");
        assert!(idx2.db.lookup("disk_a").is_empty(), "stale cached disk_a must not be served for overlaid file");
        assert!(idx2.db.lookup("disk_b").is_empty(), "tombstoned file must bypass disk cache");
        assert!(idx2.file_index(&b).is_none());
    }

    #[test]
    fn warm_header_skips_overlaid_and_tombstoned_headers() {
        use std::sync::Arc;
        use crate::pp::SharedHeaders;
        use crate::pp::vfs::OverlayStore;

        let shared = SharedHeaders::default();
        let overlay = OverlayStore::new();
        let h1 = "D:/repo/overlaid.h";
        let h2 = "D:/repo/deleted.h";

        overlay.put(h1, Arc::from("int live_v;\n"));
        overlay.delete(h2);

        shared.warm_header(h1, "int stale_disk_v;\n", &overlay);
        shared.warm_header(h2, "int stale_deleted_v;\n", &overlay);
        assert_eq!(shared.stats().0, 0, "warm_header must not cache overlaid or tombstoned headers");

        overlay.remove(h1);
        shared.warm_header(h1, "int disk_v;\n", &overlay);
        assert_eq!(shared.stats().0, 1, "warm_header should cache non-overlaid header");
    }

    #[test]
    fn update_reanalyzes_inl_when_contexts_change() {
        use super::{Index, IndexConfig};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().replace('\\', "/");
        let inl = format!("{root}/tpl.h.inl");
        let hdr = format!("{root}/my_types.h");
        let main = format!("{root}/main.cpp");

        std::fs::write(&inl, "struct MY_CLASS { int len; };\n").unwrap();
        std::fs::write(&hdr, "#define MY_CLASS Foo\n#include \"tpl.h.inl\"\n#undef MY_CLASS\n").unwrap();
        std::fs::write(&main, "#include \"my_types.h\"\nint use_it(Foo f) { return f.len; }\n").unwrap();

        let cdb_json = serde_json::to_string(&serde_json::json!([
            {"directory": root, "file": "main.cpp", "arguments": ["clang++", "-c", "main.cpp"]},
        ]))
        .unwrap();
        let cdb = CompileDb::from_json(&cdb_json).unwrap();
        let mut idx = Index::build(cdb, IndexConfig::default());
        assert!(!idx.db.lookup("Foo").is_empty());
        assert!(idx.db.lookup("Baz").is_empty());

        // Changing the macro context in my_types.h must re-analyze tpl.h.inl via reindex_inls
        // even with seen_pending deduplication in Index::update.
        idx.update(&hdr, Some("#define MY_CLASS Baz\n#include \"tpl.h.inl\"\n#undef MY_CLASS\n"));
        idx.flush();
        assert!(!idx.db.lookup("Baz").is_empty(), "tpl.h.inl must be re-analyzed with updated MY_CLASS=Baz context");
        assert!(idx.db.lookup("Foo").is_empty(), "stale Foo symbol from old context must be removed");
    }

    #[test]
    fn preserved_mtime_edit_triggers_overlapped_verifier_and_rebuild() {
        use crate::pp::vfs::path_key;
        use crate::store::{self, CacheConfig, Snapshot};
        use super::{Index, IndexConfig};

        let set_mtime = |path: &str, when: std::time::SystemTime| {
            std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(when).unwrap();
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().replace('\\', "/");
        let hdr = format!("{root}/hdr.h");
        let tu = format!("{root}/tu.cpp");
        let cache_dir = dir.path().join("cache");

        let v1 = "#define SYM_NAME OldSym\n";
        let v2 = "#define SYM_NAME NewSym\n";
        assert_eq!(v1.len(), v2.len(), "test requires identical byte length");

        std::fs::write(&hdr, v1).unwrap();
        std::fs::write(&tu, "#include \"hdr.h\"\nstruct SYM_NAME { int x; };\n").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        set_mtime(&hdr, past);
        set_mtime(&tu, past);

        let cdb_json = serde_json::to_string(&serde_json::json!([
            {"directory": root, "file": "tu.cpp", "arguments": ["clang++", "-c", "tu.cpp"]},
        ]))
        .unwrap();
        let cache_cfg = CacheConfig { dir: cache_dir.clone(), background_save: false };

        // 1. Cold build populates the cache with real (mtime, size) stats (files are 60s old).
        let idx1 = Index::build(
            CompileDb::from_json(&cdb_json).unwrap(),
            IndexConfig { cache: Some(cache_cfg.clone()), ..Default::default() },
        );
        assert!(!idx1.db.lookup("OldSym").is_empty());
        assert!(idx1.db.lookup("NewSym").is_empty());

        // Confirm hdr.h is provisionally trusted on open (so a preserved-mtime edit relies on the verifier).
        let mut check_snap = Snapshot::open(&cache_cfg.file(), store::fingerprint()).unwrap();
        let prov_keys: Vec<u64> = check_snap.take_provisional().into_iter().map(|(k, _, _)| k).collect();
        assert!(prov_keys.contains(&path_key(&hdr)), "hdr.h must be provisionally trusted via (mtime, size)");
        drop(check_snap);

        // 2. Edit hdr.h with the exact same byte length and restore its original mtime.
        std::fs::write(&hdr, v2).unwrap();
        set_mtime(&hdr, past);

        // Overlapped verifier must detect the hash mismatch, trigger forced_dirty rebuild,
        // update TU symbols, and persist the new hash to the cache.
        let idx2 = Index::build(
            CompileDb::from_json(&cdb_json).unwrap(),
            IndexConfig { cache: Some(cache_cfg.clone()), ..Default::default() },
        );
        assert!(!idx2.db.lookup("NewSym").is_empty(), "forced_dirty rebuild must pick up NewSym from modified header");
        assert!(idx2.db.lookup("OldSym").is_empty(), "stale OldSym must be replaced");
        let cs2 = idx2.stats.cache.as_ref().unwrap();
        assert!(cs2.dirty >= 1, "expected forced_dirty rebuild to re-analyze dirty records, got {cs2:?}");

        // 3. Subsequent build against the updated cache must have 0 mismatches and full cache hits.
        let idx3 = Index::build(
            CompileDb::from_json(&cdb_json).unwrap(),
            IndexConfig { cache: Some(cache_cfg), ..Default::default() },
        );
        assert!(!idx3.db.lookup("NewSym").is_empty());
        assert!(idx3.db.lookup("OldSym").is_empty());
        let cs3 = idx3.stats.cache.as_ref().unwrap();
        assert_eq!(cs3.dirty, 0, "updated cache must have 0 dirty records on subsequent build");
        assert!(cs3.hits >= 2, "expected cache hits for both tu.cpp and hdr.h, got {cs3:?}");
    }
}

use crate::base::ids::Idx;

#[allow(clippy::too_many_arguments)]
fn analyze_one(
    j: &Job,
    cdb: &CompileDb,
    flag_fps: &[u64],
    default_fp: u64,
    generation: u64,
    shared: &std::sync::Arc<crate::pp::SharedHeaders>,
    overlay: &std::sync::Arc<OverlayStore>,
    snap: Option<&Snapshot>,
    caching: bool,
    progress: Option<&Progress>,
) -> Option<Analysis> {
    let r = (|| {
        let base_fp = match j.flag_entry {
            Some(i) => flag_fps[cdb.entries[i as usize].flags.index()],
            None => default_fp,
        };
        let fp = if j.contexts.is_empty() { base_fp } else { context_flags_fp(base_fp, &j.contexts) };
        let overlaid = overlay.get(&j.path);
        let mut outcome = Outcome::Absent;
        if overlaid.is_none()
            && let Some(s) = snap
        {
            let t = std::time::Instant::now();
            match s.probe(&j.path, path_key(&j.path), fp) {
                Probe::Hit { data, off, len } => {
                    let d = *data;
                    return Some(Analysis {
                        shard: d.shard,
                        idents: d.idents,
                        includes: d.includes,
                        contexts: d.contexts,
                        decls: d.decls,
                        content_hash: d.content_hash,
                        stat: None,
                        directives: 0,
                        times: [0; 6],
                        decode_us: t.elapsed().as_micros() as u32,
                        outcome: Outcome::Hit,
                        rec: Some((store::record_key(path_key(&j.path), fp), RecSrc::Old { off, len })),
                    });
                }
                Probe::Dirty => outcome = Outcome::Dirty,
                Probe::Bad => outcome = Outcome::Bad,
                Probe::Absent => {}
            }
        }
        let t = std::time::Instant::now();
        let is_overlaid = overlaid.is_some();
        let src = match overlaid {
            Some(crate::pp::vfs::OverlayEntry::Deleted) => return None,
            Some(crate::pp::vfs::OverlayEntry::Text(text)) => SourceFile::from_arc(text),
            None => OverlayFs::new(overlay.clone()).load(&j.path)?,
        };
        let load = t.elapsed().as_micros() as u32;
        let cache_fp = (caching && !is_overlaid).then_some(fp);
        let (flags, hash) = flags_of(cdb, j.flag_entry);
        WORKER.with(|cell| {
            let mut slot = cell.borrow_mut();
            let (g, w) = slot.get_or_insert_with(|| (generation, Worker::new(shared, overlay)));
            if *g != generation {
                *w = Worker::new(shared, overlay);
                *g = generation;
            }
            let mut a = if j.contexts.is_empty() {
                w.analyze(&j.path, src.text(), flags, hash, cache_fp)
            } else {
                w.analyze_with_contexts(&j.path, src.text(), flags, hash, &j.contexts, &j.includers, cache_fp)
            };
            a.stat = src.stat();
            a.times[0] = load;
            if caching && !is_overlaid {
                a.outcome = outcome;
            }
            Some(a)
        })
    })();
    if let Some(p) = progress {
        p.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    r
}

fn flags_of(cdb: &CompileDb, entry: Option<u32>) -> (&FlagSet, u64) {
    static DEFAULT: std::sync::OnceLock<FlagSet> = std::sync::OnceLock::new();
    match entry {
        Some(i) => {
            let e = &cdb.entries[i as usize];
            (cdb.flags(e), e.flags_hash)
        }
        None => (DEFAULT.get_or_init(FlagSet::default), 0),
    }
}
