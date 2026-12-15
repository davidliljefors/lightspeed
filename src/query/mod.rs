//! Queries over an [`Index`]: definition, references, completion, hover, signature
//! help, semantic tokens and symbol search. Everything here is position/offset
//! based and independent of the LSP wire format, so it can be tested directly.
//!
//! Layout: this file holds text access, scoping and shared helpers; [`definition`]
//! resolves names; [`types`] does on-demand receiver type resolution (the place to
//! grow type inference, with `signature` and `nav` built on it); `locals` and
//! `templates` bind parameters, locals and template parameters; `refs`,
//! `completion`, `hover`, `semantic`, `search` and `consteval` are the features.
//!
//! Resolution is deliberately approximate: names are matched lexically and
//! narrowed by scope, qualifier, member access and call arity.

mod calls;
mod counterpart;
mod completion;
mod consteval;
pub(crate) mod ctor_syntax;
mod definition;
mod generate;
mod hover;
mod implement;
mod include;
mod macro_expand;
mod overrides;
mod relocate;
mod locals;
mod occurrences;
pub use occurrences::{FileOccurrences, OccurrenceStats};
pub mod refs;
pub mod textsearch;
mod search;
mod semantic;
mod templates;
pub(crate) mod types;

pub use calls::CallSite;
pub use implement::{EditFocus, Implementation, Insertion, Replacement};
pub use include::{IncludeFix, IncludePreview};
pub use overrides::VirtualOverridePreview;
pub use hover::Hover;
pub use locals::{Local, LocalCompletion, LocalKind};
pub use refs::SymbolRefs;
pub use semantic::{MODIFIERS as SEMANTIC_MODIFIERS, SemTok, TOKEN_TYPES as SEMANTIC_TYPES};
pub use types::signature::{SigHelp, SigInfo};

use std::sync::Arc;

use rayon::prelude::*;

use crate::workspace::index::{Index, find_occurrences};
use crate::lexer::{Token, TokenKind, lex_into};
use crate::base::source::SourceFile;
use crate::symbols::{SymbolFlags, SymbolId};

/// File contents, either mapped from disk or an editor buffer.
pub enum Text {
    File(SourceFile),
    Shared(Arc<str>),
}

impl Text {
    pub fn as_str(&self) -> &str {
        match self {
            Self::File(f) => f.text(),
            Self::Shared(s) => s,
        }
    }
}

/// Where query code gets file contents; the LSP overlays open buffers on disk.
pub trait TextSource: Sync {
    fn text(&self, path: &str) -> Option<Text>;

    /// Same as `text`, but verified against the disk where that is cheap enough to do per file
    /// (whole-project scans), so a change the file watcher missed is never answered from.
    fn text_checked(&self, path: &str) -> Option<Text> {
        self.text(path)
    }
}

pub struct DiskText;

impl TextSource for DiskText {
    fn text(&self, path: &str) -> Option<Text> {
        SourceFile::load(path).ok().map(Text::File)
    }
}

/// A source range in an indexed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub file: u32,
    pub start: u32,
    pub end: u32,
}

pub(crate) fn sig_tokens(text: &str) -> Vec<Token> {
    let mut t = Vec::with_capacity(text.len() / 6 + 16);
    lex_into(text, &mut t);
    t.retain(|t| t.kind != TokenKind::Comment);
    t
}

/// Byte range of the identifier touching `offset`.
pub fn identifier_at(text: &str, offset: u32) -> Option<(u32, u32)> {
    let toks = sig_tokens(text);
    let t = &toks[ident_at(&toks, text, offset)?];
    Some((t.start, t.start + t.len))
}

/// Byte range of the navigable token touching `offset`, including `'~'` on destructors (`~Widget`, `~ /* c */ Widget`).
pub fn origin_span_at(text: &str, offset: u32) -> Option<(u32, u32)> {
    let toks = sig_tokens(text);
    let i = ident_at(&toks, text, offset)?;
    let t = &toks[i];
    if definition::ctor_refs_enabled()
        && i > 0
        && toks[i - 1].kind == TokenKind::Tilde
        && ctor_syntax::dtor_ident_at(&toks, text, toks[i - 1].start) == Some(i)
    {
        return Some((toks[i - 1].start, t.start + t.len));
    }
    Some((t.start, t.start + t.len))
}

/// Index of the identifier token touching `offset` (stepping past `'~'` on `~ClassName`).
fn ident_at(toks: &[Token], text: &str, offset: u32) -> Option<usize> {
    if let Some(i) = toks.partition_point(|t| t.start <= offset).checked_sub(1) {
        let t = &toks[i];
        if t.kind == TokenKind::Ident && t.keyword != crate::lexer::Keyword::Reserved && offset <= t.start + t.len {
            return Some(i);
        }
    }
    definition::ctor_refs_enabled().then(|| ctor_syntax::dtor_ident_at(toks, text, offset)).flatten()
}

/// Using-directives and namespace aliases in effect at one point: those in
/// the file before it plus the namespace-level ones of everything it includes.
struct Decls {
    local: crate::scope_decls::ScopeDecls,
    included: Option<std::sync::Arc<crate::scope_decls::ScopeDecls>>,
}

impl Decls {
    fn names_contain(&self, name: &str) -> bool {
        self.local.names_contain(name) || self.included.as_ref().is_some_and(|d| d.names_contain(name))
    }

    fn alias(&self, alias: &str) -> Option<&str> {
        self.local.alias(alias).or_else(|| self.included.as_ref().and_then(|d| d.alias(alias)))
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Kinds that can be forward declared (`class X;`, `enum class E : int;`).
fn is_forward_decl_kind(db: &crate::symbols::SymbolDb, c: SymbolId) -> bool {
    let k = db.symbol(c).kind;
    k.is_record() || k == crate::symbols::SymbolKind::Enum
}

/// Removes forward declarations that have a definition with the same
/// qualified name among `cands`, so scoring can't prefer them (e.g. for
/// being in the same file as the use).
fn drop_forward_declarations(db: &crate::symbols::SymbolDb, cands: &mut Vec<SymbolId>) {
    let is_def = |c: SymbolId| db.symbol(c).flags.contains(SymbolFlags::DEFINITION);
    let fwd = |c: &SymbolId| is_forward_decl_kind(db, *c) && !is_def(*c);
    if !cands.iter().any(fwd) || !cands.iter().any(|&c| is_forward_decl_kind(db, c) && is_def(c)) {
        return;
    }
    let qname = |c: SymbolId| {
        let mut s = String::new();
        db.write_qualified_name(c, &mut s);
        s
    };
    let defined: Vec<String> = cands.iter().copied().filter(|&c| is_forward_decl_kind(db, c) && is_def(c)).map(qname).collect();
    cands.retain(|c| !fwd(c) || !defined.contains(&qname(*c)));
}

/// Number of top-level arguments in the call whose `(` is `toks[open]`.
fn call_arity(toks: &[Token], open: usize) -> u32 {
    let (mut depth, mut commas, mut empty) = (0i32, 0u32, true);
    for t in &toks[open..] {
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            TokenKind::Comma if depth == 1 => commas += 1,
            _ if depth >= 1 && !(t.kind == TokenKind::LParen && depth == 1) => empty = false,
            _ => {}
        }
        if depth == 1 && t.kind != TokenKind::LParen && t.kind != TokenKind::Comma {
            empty = false;
        }
    }
    if empty { 0 } else { commas + 1 }
}

static NEXT_QUERY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct CachedScopeCursor {
    key: Option<(u64, usize, usize, usize, usize, bool)>,
    path: String,
    cursor: crate::scope_decls::ScopeDeclCursor,
}

impl Default for CachedScopeCursor {
    fn default() -> Self {
        Self { key: None, path: String::new(), cursor: crate::scope_decls::ScopeDeclCursor::new(false) }
    }
}

thread_local! {
    /// Per-thread resumable `scope_decls` cursor keyed by `(query_id, toks, text, exported)` so
    /// sequential lookups advance in O(Δtokens) without cross-thread contention in `par_iter`.
    static SCOPE_DECL_CURSOR: std::cell::RefCell<CachedScopeCursor> = std::cell::RefCell::new(CachedScopeCursor::default());
}

pub struct Query<'a> {
    pub idx: &'a Index,
    pub texts: &'a dyn TextSource,
    pub(super) query_id: u64,
    /// Polled by long scans; once it returns true the answer is partial and must be discarded.
    cancel: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Member accesses whose receiver type is unknown, and qualified names whose qualifier resolves to nothing,
    /// match every same-named symbol, and the answer only depends on the name, arity and which of the two it is;
    /// thousands of such sites in one request share it. Lives as long as this
    /// `Query`, which borrows the index and so can never outlive an index change.
    unknown_receiver: std::sync::Mutex<std::collections::HashMap<(crate::symbols::NameId, Option<u32>, bool), Arc<Vec<SymbolId>>>>,
    /// Per-file elementary-interval table `(start, innermost_symbol)` for O(log S) `scopes_at`.
    file_scopes: std::sync::RwLock<std::collections::HashMap<usize, Arc<Vec<(u32, Option<SymbolId>)>>>>,
}

impl<'a> Query<'a> {
    pub fn new(idx: &'a Index, texts: &'a dyn TextSource) -> Self {
        let query_id = NEXT_QUERY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            idx,
            texts,
            query_id,
            cancel: None,
            unknown_receiver: Default::default(),
            file_scopes: Default::default(),
        }
    }

    pub fn with_cancel(mut self, cancel: &'a (dyn Fn() -> bool + Sync)) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub(crate) fn index(&self) -> &'a Index {
        self.idx
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c())
    }

    /// True if any `using namespace ...;` directive is in effect at `at` (either in `path`
    /// before `at` or exported by any included header).
    pub(crate) fn has_using_namespace_at(&self, path: &str, toks: &[Token], text: &str, at: usize) -> bool {
        let local = self.scope_decls_at(path, toks, text, at, false);
        if !local.names.is_empty() {
            return true;
        }
        if let Some(fi) = self.idx.file_index(path) {
            let inc = self.idx.included_decls(fi);
            if !inc.names.is_empty() {
                return true;
            }
        }
        false
    }

    /// `scope_decls::scan` using a thread-local resumable cursor keyed by `(query_id, path, toks, text, exported)`.
    pub(super) fn scope_decls_at(&self, path: &str, toks: &[Token], text: &str, at: usize, exported: bool) -> crate::scope_decls::ScopeDecls {
        let key = Some((self.query_id, toks.as_ptr() as usize, toks.len(), text.as_ptr() as usize, text.len(), exported));
        SCOPE_DECL_CURSOR.with(|cell| {
            let mut guard = cell.borrow_mut();
            if guard.key != key || guard.path != path || !guard.cursor.can_advance_to(at, exported) {
                guard.key = key;
                guard.path.clear();
                guard.path.push_str(path);
                guard.cursor.reset(exported);
            }
            guard.cursor.advance_to(toks, text, at);
            guard.cursor.snapshot()
        })
    }

    /// Builds a sorted `(offset, best_symbol)` table covering all symbol extents in `fi`.
    /// Each entry applies to `[offset, next_offset)` with the exact tie-breaking of a linear
    /// `file_symbols(fi)` scan (shortest extent, breaking ties by highest `SymbolId`).
    fn build_scope_table(&self, fi: usize) -> Vec<(u32, Option<SymbolId>)> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let db = &self.idx.db;
        let mut intervals: Vec<(u32, u32, SymbolId)> = Vec::new();
        let mut pts: Vec<u32> = Vec::new();
        for id in self.idx.file_symbols(fi) {
            let s = db.symbol(id);
            if s.extent_start < s.extent_end {
                intervals.push((s.extent_start, s.extent_end, id));
                pts.push(s.extent_start);
                pts.push(s.extent_end);
            }
        }
        if intervals.is_empty() {
            return Vec::new();
        }
        intervals.sort_unstable_by_key(|&(start, _, id)| (start, id));
        pts.sort_unstable();
        pts.dedup();

        let mut heap: BinaryHeap<(Reverse<u32>, SymbolId, u32)> = BinaryHeap::new();
        let mut table: Vec<(u32, Option<SymbolId>)> = Vec::with_capacity(pts.len());
        let mut next_iv = 0usize;
        for p in pts {
            while next_iv < intervals.len() && intervals[next_iv].0 == p {
                let (start, end, id) = intervals[next_iv];
                heap.push((Reverse(end - start), id, end));
                next_iv += 1;
            }
            while heap.peek().is_some_and(|&(_, _, end)| end <= p) {
                heap.pop();
            }
            let best = heap.peek().map(|&(_, id, _)| id);
            if table.last().is_none_or(|&(_, prev)| prev != best) {
                table.push((p, best));
            }
        }
        table
    }

    fn scope_table(&self, fi: usize) -> Arc<Vec<(u32, Option<SymbolId>)>> {
        let cached = self.file_scopes.read().unwrap().get(&fi).cloned();
        match cached {
            Some(t) => t,
            None => {
                let built = Arc::new(self.build_scope_table(fi));
                self.file_scopes.write().unwrap().insert(fi, built.clone());
                built
            }
        }
    }

    /// Scope declarations enclosing `offset`, innermost first. Out-of-line
    /// definitions contribute their class through the in-class declaration.
    pub fn scopes_at(&self, fi: Option<usize>, offset: u32) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let best = if let Some(fi) = fi {
            let table = self.scope_table(fi);
            table.partition_point(|&(start, _)| start <= offset).checked_sub(1).and_then(|k| table[k].1)
        } else {
            None
        };
        let mut out = Vec::new();
        let mut cur = best.map(|id| hier.canonical(id));
        while let Some(x) = cur {
            if db.symbol(x).kind.is_scope() {
                out.push(x);
            }
            cur = db.symbol(x).parent.map(|p| hier.canonical(p));
        }
        out
    }

    /// Enclosing non-lambda callable definition in `fi` whose extent contains `offset`
    /// (with `offset > name_offset`). Walks up to the outermost enclosing callable
    /// definition so local declarations in outer functions remain visible.
    pub(crate) fn enclosing_callable(&self, fi: Option<usize>, offset: u32) -> Option<SymbolId> {
        let fi = fi?;
        let table = self.scope_table(fi);
        let best = table.partition_point(|&(start, _)| start <= offset).checked_sub(1).and_then(|k| table[k].1)?;
        let db = &self.idx.db;
        let mut cur = Some(best);
        let mut found = None;
        while let Some(id) = cur {
            let s = db.symbol(id);
            if s.kind.is_callable() && s.flags.contains(SymbolFlags::DEFINITION) && offset > s.name_offset {
                found = Some(id);
            }
            cur = s.parent;
        }
        found
    }

    /// True if `offset` lies inside a callable definition's body (after its name).
    pub(crate) fn in_callable_body(&self, fi: Option<usize>, offset: u32) -> bool {
        let Some(fi) = fi else { return false };
        let table = self.scope_table(fi);
        let best = table.partition_point(|&(start, _)| start <= offset).checked_sub(1).and_then(|k| table[k].1);
        let Some(id) = best else { return false };
        let s = self.idx.db.symbol(id);
        s.kind.is_callable() && s.flags.contains(SymbolFlags::DEFINITION) && offset > s.name_offset
    }

    /// True if `offset` in file `fi` lies inside any template function, method, or class template.
    pub(crate) fn in_template_scope(&self, fi: Option<usize>, offset: u32) -> bool {
        let Some(fi) = fi else { return false };
        let table = self.scope_table(fi);
        let best = table.partition_point(|&(start, _)| start <= offset).checked_sub(1).and_then(|k| table[k].1);
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let mut cur = best;
        while let Some(id) = cur {
            if db.symbol(id).flags.contains(SymbolFlags::TEMPLATE) {
                return true;
            }
            let canon = hier.canonical(id);
            if canon != id && db.symbol(canon).flags.contains(SymbolFlags::TEMPLATE) {
                return true;
            }
            cur = db.symbol(canon).parent;
        }
        false
    }

    fn scope_set(&self, scopes: &[SymbolId]) -> (Vec<SymbolId>, Vec<SymbolId>) {
        let mut bases = Vec::new();
        for &s in scopes {
            if self.idx.db.symbol(s).kind.is_record() {
                self.idx.hier.all_bases(s, &mut bases);
            }
        }
        (scopes.to_vec(), bases)
    }

    /// For a destructor symbol `id`, lexes past `'~'` and any trivia/comments to the real identifier span `(start, end)`.
    pub(super) fn dtor_ident_range(&self, id: SymbolId) -> Option<(u32, u32)> {
        let s = self.idx.db.symbol(id);
        if s.kind != crate::symbols::SymbolKind::Destructor {
            return None;
        }
        let path = self.idx.db.files.path(s.file);
        let text = self.texts.text(path)?;
        let src = text.as_str();
        let base = s.name_offset as usize;
        let tail = src.get(base..src.len().min(s.extent_end as usize))?;
        let mut lex = crate::lexer::Lexer::new(tail);
        let first = lex.next()?;
        if first.kind != TokenKind::Tilde {
            return None;
        }
        loop {
            let tok = lex.next()?;
            if tok.kind == TokenKind::Comment {
                continue;
            }
            if tok.kind == TokenKind::Ident {
                return Some((s.name_offset + tok.start, s.name_offset + tok.end()));
            }
            return None;
        }
    }

    /// Full name span of `id` in its declaring file (spanning `'~'` through the end of the identifier on spaced/commented destructors).
    pub(crate) fn symbol_name_range(&self, id: SymbolId) -> (u32, u32) {
        let s = self.idx.db.symbol(id);
        if definition::ctor_refs_enabled()
            && s.kind == crate::symbols::SymbolKind::Destructor
            && let Some((_, end)) = self.dtor_ident_range(id)
        {
            return (s.name_offset, end);
        }
        if s.kind.is_record() && self.idx.db.name(id).starts_with("<anon ") {
            let len = self
                .texts
                .text(self.idx.db.files.path(s.file))
                .and_then(|t| t.as_str().get(s.name_offset as usize..).and_then(|tail| crate::lexer::Lexer::new(tail).next()).map(|tok| tok.len))
                .unwrap_or(match s.kind {
                    crate::symbols::SymbolKind::Struct => 6,
                    crate::symbols::SymbolKind::Class | crate::symbols::SymbolKind::Union => 5,
                    _ => 0,
                });
            return (s.name_offset, s.name_offset.saturating_add(len).min(s.extent_end));
        }
        self.idx.db.name_range(id)
    }

    /// Where `id`'s name is written.
    pub fn location(&self, id: SymbolId) -> Option<Location> {
        let s = self.idx.db.symbol(id);
        let file = self.idx.file_index(self.idx.db.files.path(s.file))?;
        let (start, end) = self.symbol_name_range(id);
        Some(Location { file: file as u32, start, end })
    }

    /// The class (or struct/union) named at `offset`, at a declaration or a use;
    /// type aliases and constructors/destructors are followed to their record.
    pub fn class_at(&self, path: &str, text: &str, offset: u32) -> Option<SymbolId> {
        let db = &self.idx.db;
        let ids: Vec<SymbolId> = self.symbol_at(path, offset).into_iter().chain(self.definition(path, text, offset)).collect();
        ids.into_iter().find_map(|id| {
            let id = self.idx.hier.canonical(id);
            let s = db.symbol(id);
            if s.kind.is_record() {
                Some(id)
            } else if definition::ctor_refs_enabled() && matches!(s.kind, crate::symbols::SymbolKind::Constructor | crate::symbols::SymbolKind::Destructor) {
                s.parent.map(|p| self.idx.hier.canonical(p)).filter(|&p| db.symbol(p).kind.is_record())
            } else {
                self.resolve_records([id]).first().copied()
            }
        })
    }

    /// Symbol whose name is written at `offset` in `path` (a declaration site).
    pub fn symbol_at(&self, path: &str, offset: u32) -> Option<SymbolId> {
        let fi = self.idx.file_index(path)?;
        self.idx.file_symbols(fi).find(|&id| {
            let (a, b) = self.symbol_name_range(id);
            a <= offset && offset <= b
        })
    }

    /// Every lexical occurrence of `name`, found by consulting the identifier
    /// index and scanning only candidate files, in parallel. Because virtual
    /// overrides share a name, references to a base method include its overriders.
    pub fn references(&self, name: &str) -> Vec<Location> {
        if self.cancelled() {
            return Vec::new();
        }
        let files: Vec<(usize, &str)> =
            self.idx.live_files().filter(|(_, f)| f.may_contain(name)).map(|(i, f)| (i, f.path.as_str())).collect();
        let mut out: Vec<Location> = files
            .par_iter()
            .map_init(
                || (Vec::<Token>::new(), Vec::<(u32, u32)>::new()),
                |(toks, occ), &(fi, path)| {
                    if self.cancelled() {
                        return Vec::new();
                    }
                    occ.clear();
                    if let Some(t) = self.texts.text(path) {
                        find_occurrences(t.as_str(), name, toks, occ);
                    }
                    occ.iter().map(|&(start, end)| Location { file: fi as u32, start, end }).collect::<Vec<_>>()
                },
            )
            .flatten_iter()
            .collect();
        if self.cancelled() {
            return Vec::new();
        }
        out.sort_unstable();
        out
    }
}
