//! Symbol-aware references (and the rename edit set built on them).
//!
//! Every lexical occurrence of the name is re-resolved with [`Query::definition_in`]
//! and kept only if it lands on the same symbol: virtual families, out-of-line
//! definitions and a class together with its constructors/destructor count as
//! one symbol. Occurrences that bind to a parameter/local never match.

use rayon::prelude::*;

use super::ctor_syntax::{self, BracketCtx, EnclosingBrackets};
use super::definition::ctor_refs_enabled;
use super::{Location, Query, ident_at, sig_tokens};
use crate::lexer::{Keyword, TokenKind as K};
use crate::symbols::{SymbolId, SymbolKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefMode {
    /// `textDocument/references` and `textDocument/documentHighlight`:
    /// ctor/dtor declarations resolve per-overload; class tokens (including construction sites) keep class-wide refs.
    References,
    /// `callHierarchy/incomingCalls`: both ctor/dtor declarations and construction/dtor call sites scope to that callable.
    Callable,
    /// `textDocument/rename`: class, constructors, destructor, and specializations always form one atomic group.
    Rename,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Ctor,
    Dtor,
    ClassOrRename,
    Other,
}

pub struct SymbolRefs {
    pub name: String,
    /// Every symbol that is "the same thing" as the one asked about, sorted.
    pub targets: Vec<SymbolId>,
    /// Declaration/definition identifier sites for `targets`, sorted.
    pub decls: Vec<Location>,
    /// Occurrences that resolve to the targets only (safe to rename).
    pub certain: Vec<Location>,
    /// Same spelling, but resolution was ambiguous or failed (unknown receiver type, ...).
    pub uncertain: Vec<Location>,
}

/// Symbols of different classes never share references, whatever their spelling.
fn kind_class(k: SymbolKind) -> u8 {
    use SymbolKind::*;
    match k {
        Method | Constructor | Destructor => 1,
        Function => 2,
        Field | Variable => 3,
        Class | Struct | Union | Enum | TypeAlias => 4,
        Namespace => 5,
        EnumConstant => 6,
        Macro => 7,
    }
}

/// `goto name;` or a `name:` label at the start of a statement.
fn is_label(toks: &[crate::lexer::Token], text: &str, i: usize) -> bool {
    let prev = i.checked_sub(1).map(|p| &toks[p]);
    if prev.is_some_and(|p| p.kind == K::Ident && p.text(text) == "goto") {
        return true;
    }
    toks.get(i + 1).is_some_and(|n| n.kind == K::Colon) && prev.is_none_or(|p| matches!(p.kind, K::Semi | K::LBrace | K::RBrace))
}

impl Query<'_> {
    /// All symbols equivalent to `id` for renaming purposes.
    pub(super) fn equivalents(&self, id: SymbolId, out: &mut Vec<SymbolId>) {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let mut seed = hier.canonical(id);
        if matches!(db.symbol(seed).kind, SymbolKind::Constructor | SymbolKind::Destructor)
            && let Some(p) = db.symbol(seed).parent.filter(|&p| db.symbol(p).kind.is_record())
        {
            seed = p;
        }
        // `typedef struct Foo { ... } Foo;` / `typedef enum Bar { ... } Bar;` declares both a tag
        // and a same-named `TypeAlias`; treat them as one symbol from either side.
        if db.symbol(seed).kind == SymbolKind::TypeAlias {
            let q = db.qualified_name(seed);
            if let Some(&tag) = db
                .lookup(db.name(seed))
                .iter()
                .find(|&&c| (db.symbol(c).kind.is_record() || db.symbol(c).kind == SymbolKind::Enum) && db.qualified_name(c) == q)
            {
                seed = hier.canonical(tag);
            }
        }
        let mut items = vec![seed, id];
        if db.symbol(seed).kind.is_record() || db.symbol(seed).kind == SymbolKind::Enum {
            let q = db.qualified_name(seed);
            items.extend(
                db.lookup(db.name(seed))
                    .iter()
                    .copied()
                    .filter(|&c| db.symbol(c).kind == SymbolKind::TypeAlias && db.qualified_name(c) == q),
            );
        }
        if db.symbol(seed).kind.is_record() {
            // Specializations share the template's name.
            let q = db.qualified_name(seed);
            let spec = |c: SymbolId| db.symbol(c).flags.contains(crate::symbols::SymbolFlags::SPECIALIZATION);
            let seed_spec = spec(seed);
            items.extend(db.lookup(db.name(seed)).iter().copied().filter(|&c| db.symbol(c).kind.is_record() && (seed_spec || spec(c)) && db.qualified_name(c) == q));
        }
        if db.symbol(seed).kind.is_record() {
            items.extend(db.children(seed).iter().copied().filter(|&c| matches!(db.symbol(c).kind, SymbolKind::Constructor | SymbolKind::Destructor)));
        }
        if let Some(f) = db.symbol(seed).family {
            items.extend_from_slice(hier.family(f));
        }
        let defs: Vec<SymbolId> = items.iter().flat_map(|&s| hier.out_of_line_defs(s).iter().copied()).collect();
        let linked: Vec<SymbolId> = items.iter().flat_map(|&s| self.linked_functions(s)).collect();
        out.extend(items);
        out.extend(defs);
        out.extend(linked);
    }

    /// Equivalent symbols for `mode`: `Rename` (or rollback) merges a class with all its constructors/destructor,
    /// while `References`/`Callable` keep an explicit constructor scoped to itself + out-of-line defs and expand
    /// virtual destructors across their override `FamilyId` (never across `Rename`).
    fn equivalents_for_mode(&self, id: SymbolId, mode: RefMode, out: &mut Vec<SymbolId>) {
        if !ctor_refs_enabled() || mode == RefMode::Rename {
            self.equivalents(id, out);
            return;
        }
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let canon = hier.canonical(id);
        match db.symbol(canon).kind {
            SymbolKind::Constructor => {
                out.push(canon);
                out.push(id);
                out.extend_from_slice(hier.out_of_line_defs(canon));
            }
            SymbolKind::Destructor => {
                let mut items = vec![canon, id];
                if let Some(f) = db.symbol(canon).family {
                    items.extend_from_slice(hier.family(f));
                }
                for m in items {
                    let mc = hier.canonical(m);
                    out.push(mc);
                    out.push(m);
                    out.extend_from_slice(hier.out_of_line_defs(mc));
                }
            }
            _ => self.equivalents(id, out),
        }
    }

    /// Location of the identifier token for `id` (shifting past `'~'` and any trivia on destructors
    /// when ctor-refs is enabled so `scan_file` matches `"Widget"`).
    pub(super) fn ident_location(&self, id: SymbolId) -> Option<Location> {
        let mut loc = self.location(id)?;
        if ctor_refs_enabled()
            && self.idx.db.symbol(id).kind == SymbolKind::Destructor
            && let Some((start, end)) = self.dtor_ident_range(id)
        {
            loc.start = start;
            loc.end = end;
        }
        Some(loc)
    }

    /// What the symbol at `offset` is, ready to scan files for. `None` for locals or unresolved names.
    fn ref_target(&self, path: &str, text: &str, offset: u32, mode: RefMode) -> Option<RefTarget> {
        let db = &self.idx.db;
        let toks = sig_tokens(text);
        let hit = ident_at(&toks, text, offset)?;
        if self.local_in(&toks, path, text, hit).is_some() {
            return None;
        }
        let name = toks[hit].text(text);
        let tilde_start = (hit > 0 && toks[hit - 1].kind == K::Tilde).then(|| toks[hit - 1].start);
        let at_decl: Vec<SymbolId> = match self.idx.file_index(path) {
            // The name being declared here is the symbol; no need to guess from its spelling.
            Some(f) => self
                .idx
                .file_symbols(f)
                .filter(|&c| {
                    let s = db.symbol(c);
                    if s.kind == SymbolKind::Destructor {
                        tilde_start == Some(s.name_offset)
                    } else {
                        s.name_offset == toks[hit].start && db.name(c) == name
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        let seeds = if !at_decl.is_empty() {
            at_decl
        } else {
            let resolve_ctors = match mode {
                RefMode::Callable => ctor_refs_enabled(),
                RefMode::References => ctor_refs_enabled() && ctor_syntax::is_destructor_call(&toks, text, hit, BracketCtx::Single),
                RefMode::Rename => false,
            };
            self.definition_checked_with(&toks, path, text, hit, resolve_ctors, BracketCtx::Single).0
        };
        if seeds.is_empty() {
            return None;
        }
        let seed_canon = self.idx.hier.canonical(seeds[0]);
        let seed_kind = db.symbol(seed_canon).kind;
        let kind = if !ctor_refs_enabled() {
            TargetKind::Other
        } else if mode == RefMode::Rename && (seed_kind.is_record() || matches!(seed_kind, SymbolKind::Constructor | SymbolKind::Destructor)) {
            TargetKind::ClassOrRename
        } else {
            match seed_kind {
                SymbolKind::Constructor => TargetKind::Ctor,
                SymbolKind::Destructor => TargetKind::Dtor,
                k if k.is_record() => TargetKind::ClassOrRename,
                _ => TargetKind::Other,
            }
        };
        let owner_record = (kind == TargetKind::Ctor).then(|| db.symbol(seed_canon).parent.map(|p| self.idx.hier.canonical(p))).flatten();
        let class = match kind {
            TargetKind::ClassOrRename => kind_class(SymbolKind::Class),
            _ => kind_class(db.symbol(seeds[0]).kind),
        };
        let mut targets = Vec::new();
        for s in seeds {
            self.equivalents_for_mode(s, mode, &mut targets);
        }
        targets.sort_unstable();
        targets.dedup();
        let mut extra_names: Vec<String> = Vec::new();
        if kind == TargetKind::Dtor {
            for &t_id in &targets {
                if let Some(stripped) = db.name(t_id).strip_prefix('~')
                    && stripped != name
                    && !extra_names.iter().any(|e| e == stripped)
                {
                    extra_names.push(stripped.to_owned());
                }
            }
        }
        let mut decl_sites: Vec<Location> = targets.iter().filter_map(|&t| self.ident_location(t)).collect();
        decl_sites.sort_unstable();
        decl_sites.dedup();
        // Declarations of other symbols with this spelling are never occurrences of ours.
        let mut other_sites: Vec<Location> = Vec::new();
        for spell in std::iter::once(name).chain(extra_names.iter().map(String::as_str)) {
            other_sites.extend(
                db.lookup(spell)
                    .iter()
                    .filter(|c| targets.binary_search(c).is_err())
                    .filter_map(|&c| self.ident_location(c)),
            );
            if let Some(dtor_name) = db.names.lookup(&format!("~{spell}")) {
                other_sites.extend(
                    db.lookup_id(dtor_name)
                        .iter()
                        .filter(|c| targets.binary_search(c).is_err())
                        .filter_map(|&c| self.ident_location(c)),
                );
            }
        }
        other_sites.sort_unstable();
        other_sites.dedup();
        Some(RefTarget { name: name.to_owned(), extra_names, class, kind, owner_record, targets, decl_sites, other_sites })
    }

    /// Occurrences of `t` in one file, as `(certain, uncertain)`.
    fn scan_file(&self, t: &RefTarget, fi: usize, path: &str, text: &str) -> (Vec<Location>, Vec<Location>) {
        let (mut certain, mut uncertain) = (Vec::new(), Vec::new());
        let (name, targets, decl_sites, other_sites) = (t.name.as_str(), &t.targets, &t.decl_sites, &t.other_sites);
        if self.cancelled() {
            return (certain, uncertain);
        }
        let has_any = memchr::memmem::find(text.as_bytes(), name.as_bytes()).is_some()
            || t.extra_names.iter().any(|en| memchr::memmem::find(text.as_bytes(), en.as_bytes()).is_some());
        if !has_any {
            return (certain, uncertain);
        }
        let toks = sig_tokens(text);
        let mut fn_cache: Option<(SymbolId, Vec<usize>)> = None;
        let mut brackets: Option<EnclosingBrackets> = None;
        let mut hits_seen = 0u32;
        for (i, tok) in toks.iter().enumerate() {
            if tok.kind != K::Ident {
                continue;
            }
            let ttext = tok.text(text);
            if ttext != name && !t.extra_names.iter().any(|en| en == ttext) {
                continue;
            }
            // Poll cancellation across all matching-name tokens, even those skipped by fast paths.
            if hits_seen % 256 == 255 && self.cancelled() {
                break;
            }
            hits_seen += 1;
            if super::occurrences::in_include_directive(text, tok.start as usize) {
                continue;
            }
            let loc = Location { file: fi as u32, start: tok.start, end: tok.end() };
            if decl_sites.binary_search_by(|d| (d.file, d.start).cmp(&(loc.file, loc.start))).is_ok() {
                certain.push(loc);
                continue;
            }
            if other_sites.binary_search_by(|d| (d.file, d.start).cmp(&(loc.file, loc.start))).is_ok() {
                continue;
            }
            // Fast path 1b: destructor references can only appear right after `'~'`.
            if t.kind == TargetKind::Dtor && (i == 0 || toks[i - 1].kind != K::Tilde) {
                continue;
            }
            // Fast path 1a: skip obvious non-construction tokens before local/bracket/type analysis.
            if t.kind == TargetKind::Ctor {
                if (i > 0 && toks[i - 1].kind == K::Tilde)
                    || toks.get(i + 1).map(|x| x.kind) == Some(K::ColonColon)
                    || (i > 0
                        && matches!(toks[i - 1].keyword, Keyword::Class | Keyword::Struct | Keyword::Union | Keyword::Enum)
                        && toks.get(i + 1).map(|x| x.kind) == Some(K::Semi))
                {
                    continue;
                }
            }
            let scoped = i > 0 && matches!(toks[i - 1].kind, K::Dot | K::Arrow | K::ColonColon | K::Tilde);
            let is_local = !scoped && self.is_local_in(&toks, fi, text, i, &mut fn_cache);
            if is_local {
                continue;
            }
            if is_label(&toks, text, i) {
                continue;
            }
            let ctor_sites = if t.kind == TargetKind::Ctor {
                let b = brackets.get_or_insert_with(|| EnclosingBrackets::build(&toks, text));
                let sites = ctor_syntax::classify_ctor_site(&toks, text, i, BracketCtx::File(b));
                if sites.is_empty() {
                    continue;
                }
                Some(sites)
            } else {
                None
            };
            let (mut r, guessed) = match t.kind {
                TargetKind::Ctor => {
                    let b = brackets.get_or_insert_with(|| EnclosingBrackets::build(&toks, text));
                    self.definition_checked_sites(&toks, path, text, i, true, BracketCtx::File(b), ctor_sites.as_ref())
                }
                TargetKind::Dtor => {
                    let b = brackets.get_or_insert_with(|| EnclosingBrackets::build(&toks, text));
                    self.definition_checked_with(&toks, path, text, i, true, BracketCtx::File(b))
                }
                // Fast path 3: class references and rename never need Stage 2 constructor overload scoring.
                TargetKind::ClassOrRename => self.definition_checked_with(&toks, path, text, i, false, BracketCtx::Single),
                TargetKind::Other => self.definition_checked_with(&toks, path, text, i, false, BracketCtx::Single),
            };
            // A different kind of symbol with the same spelling is never this symbol.
            let had = !r.is_empty();
            r.retain(|c| targets.binary_search(c).is_ok() || kind_class(self.idx.db.symbol(*c).kind) == t.class);
            if had && r.is_empty() {
                continue;
            }
            let inside = r.iter().filter(|c| targets.binary_search(c).is_ok()).count();
            let same_ctor_owner = t.kind == TargetKind::Ctor
                && !guessed
                && inside > 0
                && t.owner_record.is_some()
                && r.iter().all(|&c| {
                    let k = self.idx.hier.canonical(c);
                    self.idx.db.symbol(k).kind == SymbolKind::Constructor && self.idx.db.symbol(k).parent == t.owner_record
                });
            if inside > 0 && (inside == r.len() || same_ctor_owner) {
                certain.push(loc);
            } else if r.is_empty() || inside > 0 {
                uncertain.push(loc);
            }
        }
        (certain, uncertain)
    }

    fn symbol_refs_with_mode(&self, path: &str, text: &str, offset: u32, mode: RefMode) -> Option<SymbolRefs> {
        let t = self.ref_target(path, text, offset, mode)?;
        let nh = crate::workspace::index::ident_hash(&t.name);
        let extra_hashes: Vec<u32> = t.extra_names.iter().map(|en| crate::workspace::index::ident_hash(en)).collect();
        let files: Vec<(usize, &str)> = self
            .idx
            .live_files()
            .filter(|(_, f)| f.idents.binary_search(&nh).is_ok() || extra_hashes.iter().any(|h| f.idents.binary_search(h).is_ok()))
            .map(|(i, f)| (i, f.path.as_str()))
            .collect();
        let per_file: Vec<(Vec<Location>, Vec<Location>)> = files
            .par_iter()
            .map(|&(fi, path)| match self.texts.text(path) {
                Some(text) => self.scan_file(&t, fi, path, text.as_str()),
                None => (Vec::new(), Vec::new()),
            })
            .collect();

        let (mut certain, mut uncertain) = (Vec::new(), Vec::new());
        for (c, u) in per_file {
            certain.extend(c);
            uncertain.extend(u);
        }
        certain.sort_unstable();
        uncertain.sort_unstable();
        Some(SymbolRefs { name: t.name, targets: t.targets, decls: t.decl_sites, certain, uncertain })
    }

    /// Equivalent targets for renaming the symbol at `offset` (without scanning all files).
    pub fn rename_targets(&self, path: &str, text: &str, offset: u32) -> Option<Vec<SymbolId>> {
        self.ref_target(path, text, offset, RefMode::Rename).map(|t| t.targets)
    }

    /// Occurrences of the symbol named at `offset`; `None` for parameters/locals
    /// (see [`Query::local_at`]) or when the name resolves to nothing.
    pub fn symbol_refs(&self, path: &str, text: &str, offset: u32) -> Option<SymbolRefs> {
        self.symbol_refs_with_mode(path, text, offset, RefMode::References)
    }

    /// Callable-scoped occurrences of the function, method, constructor, or destructor at `offset` (for `incomingCalls`).
    pub(crate) fn callable_refs(&self, path: &str, text: &str, offset: u32) -> Option<SymbolRefs> {
        self.symbol_refs_with_mode(path, text, offset, RefMode::Callable)
    }

    /// Atomic rename occurrences of the symbol group at `offset` (merging a class with all its constructors/destructor).
    pub fn rename_refs(&self, path: &str, text: &str, offset: u32) -> Option<SymbolRefs> {
        self.symbol_refs_with_mode(path, text, offset, RefMode::Rename)
    }

    /// Occurrences of the symbol at `offset` inside `path` only, sorted. Cheap enough to run on every cursor move.
    pub fn symbol_refs_in_file(&self, path: &str, text: &str, offset: u32) -> Option<Vec<Location>> {
        self.symbol_refs_in_file_with_kind(path, text, offset).map(|(_, locs)| locs)
    }

    /// Like [`Self::symbol_refs_in_file`], also returning the canonical target's [`SymbolKind`].
    pub fn symbol_refs_in_file_with_kind(&self, path: &str, text: &str, offset: u32) -> Option<(SymbolKind, Vec<Location>)> {
        let t = self.ref_target(path, text, offset, RefMode::References)?;
        let fi = self.idx.file_index(path)?;
        let (mut certain, uncertain) = self.scan_file(&t, fi, path, text);
        certain.extend(uncertain);
        certain.sort_unstable();
        let kind = self.idx.db.symbol(self.idx.hier.canonical(t.targets[0])).kind;
        Some((kind, certain))
    }
}

/// The symbol a references request is about.
struct RefTarget {
    name: String,
    extra_names: Vec<String>,
    class: u8,
    kind: TargetKind,
    owner_record: Option<SymbolId>,
    targets: Vec<SymbolId>,
    decl_sites: Vec<Location>,
    other_sites: Vec<Location>,
}