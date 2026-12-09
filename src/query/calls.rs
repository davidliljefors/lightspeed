//! Call hierarchy: which functions call a function, and which functions it calls.

use std::collections::BTreeMap;

use super::ctor_syntax::{self, BracketCtx, EnclosingBrackets};
use super::definition::ctor_refs_enabled;
use super::{Query, sig_tokens};
use crate::base::ids::Idx;
use crate::lexer::TokenKind as K;
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// A function together with where, inside the function the request is about
/// (outgoing) or inside this function itself (incoming), the call is written.
pub struct CallSite {
    pub function: SymbolId,
    /// Byte ranges in `function`'s file for incoming calls, and in the caller's file for outgoing ones.
    pub ranges: Vec<(u32, u32)>,
}

/// Byte `(after_params_start, body_open_start)` of a constructor's `: ...` member-initializer list.
fn ctor_init_span(toks: &[crate::lexer::Token], first: usize, name_end: u32, extent_end: u32) -> Option<(u32, u32)> {
    let lparen = (first..toks.len()).take_while(|&k| toks[k].start < extent_end).find(|&k| toks[k].start >= name_end && toks[k].kind == K::LParen)?;
    let rparen = ctor_syntax::matching_fwd(toks, lparen)?;
    let (mut j, mut saw_colon) = (rparen + 1, false);
    while let Some(t) = toks.get(j) {
        if t.start >= extent_end {
            break;
        }
        match t.kind {
            K::Semi => break,
            K::Colon => saw_colon = true,
            K::LParen => j = ctor_syntax::matching_fwd(toks, j).unwrap_or(j),
            K::LBrace if saw_colon && j > 0 && matches!(toks[j - 1].kind, K::Ident | K::Gt) => {
                j = ctor_syntax::matching_fwd(toks, j).unwrap_or(j);
            }
            K::LBrace => return saw_colon.then_some((toks[rparen].end(), t.start)),
            _ => {}
        }
        j += 1;
    }
    None
}

impl Query<'_> {
    /// A function, variable or enumerator that only its own translation unit (and files including its header) can name:
    /// `static` at namespace scope, or declared inside an unnamed namespace.
    pub(super) fn has_internal_linkage(&self, id: SymbolId) -> bool {
        let db = &self.idx.db;
        let s = db.symbol(id);
        s.flags.contains(SymbolFlags::INTERNAL)
            || (s.flags.contains(SymbolFlags::STATIC)
                && matches!(s.kind, crate::symbols::SymbolKind::Function | crate::symbols::SymbolKind::Variable)
                && !s.parent.is_some_and(|p| db.symbol(p).kind.is_record()))
    }

    /// For a free function, its other declarations (when `id` is a definition) or definitions (when it is
    /// a declaration): same qualified name and parameter signature. Members are linked by the hierarchy instead.
    pub(super) fn linked_functions(&self, id: SymbolId) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        if s.kind != crate::symbols::SymbolKind::Function {
            return Vec::new();
        }
        // Internal linkage: only declarations in the same file are the same function.
        let s_internal = self.has_internal_linkage(id);
        let is_def = s.flags.contains(SymbolFlags::DEFINITION);
        let is_template = s.flags.contains(SymbolFlags::TEMPLATE);
        let sig = db.signature(id).map(|x| (x.arity, x.hash));
        let mut q = None;
        db.lookup_id(s.name)
            .iter()
            .copied()
            .filter(|&c| {
                let o = db.symbol(c);
                c != id
                    && o.kind == s.kind
                    && o.flags.contains(SymbolFlags::DEFINITION) != is_def
                    && o.flags.contains(SymbolFlags::TEMPLATE) == is_template
                    && (o.file == s.file || !(s_internal || self.has_internal_linkage(c)))
                    && db.signature(c).map(|x| (x.arity, x.hash)) == sig
                    && *q.get_or_insert_with(|| db.qualified_name(id)) == db.qualified_name(c)
            })
            .collect()
    }

    /// The function declared or called at `offset`, as the symbol that carries its body when it has one.
    pub fn call_target(&self, path: &str, text: &str, offset: u32) -> Option<SymbolId> {
        let id = self
            .symbol_at(path, offset)
            .filter(|&s| self.idx.db.symbol(s).kind.is_callable())
            .or_else(|| self.definition(path, text, offset).into_iter().find(|&s| self.idx.db.symbol(s).kind.is_callable()))?;
        Some(self.with_body(id))
    }

    /// `id`, or the definition of it when `id` is only a declaration.
    fn with_body(&self, id: SymbolId) -> SymbolId {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        if db.symbol(id).flags.contains(SymbolFlags::DEFINITION) {
            return id;
        }
        let canon = hier.canonical(id);
        if db.symbol(canon).flags.contains(SymbolFlags::DEFINITION) {
            return canon;
        }
        hier.out_of_line_defs(canon).iter().copied().find(|&d| db.symbol(d).flags.contains(SymbolFlags::DEFINITION)).or_else(|| self.linked_functions(id).into_iter().min()).unwrap_or(id)
    }

    /// Functions containing a reference to the function at `offset`. Uncertain matches are left out when `certain_only`.
    pub fn incoming_calls(&self, path: &str, text: &str, offset: u32, certain_only: bool) -> Vec<CallSite> {
        let db = &self.idx.db;
        let Some(refs) = self.callable_refs(path, text, offset) else { return Vec::new() };
        if !refs.targets.first().is_some_and(|&t| db.symbol(t).kind.is_callable()) {
            return Vec::new();
        }
        let is_ctor_or_dtor = refs.targets.iter().any(|&t| matches!(db.symbol(t).kind, SymbolKind::Constructor | SymbolKind::Destructor));
        let mut target_sites: Vec<(u32, u32)> = refs.targets.iter().filter_map(|&t| self.ident_location(t)).map(|l| (l.file, l.start)).collect();
        target_sites.sort_unstable();
        let mut by_file: BTreeMap<u32, Vec<(u32, u32)>> = BTreeMap::new();
        let uncertain: &[crate::query::Location] = if certain_only { &[] } else { &refs.uncertain };
        for l in refs.certain.iter().chain(uncertain) {
            if target_sites.binary_search(&(l.file, l.start)).is_err() {
                by_file.entry(l.file).or_default().push((l.start, l.end));
            }
        }
        if ctor_refs_enabled()
            && let Some(owner_rec) = refs
                .targets
                .iter()
                .find(|&&t| db.symbol(t).kind == SymbolKind::Constructor)
                .and_then(|&t| db.symbol(self.idx.hier.canonical(t)).parent)
                .map(|p| self.idx.hier.canonical(p))
        {
            self.collect_member_init_callers(&refs.targets, owner_rec, certain_only, &mut by_file);
        }
        let mut callers: BTreeMap<SymbolId, Vec<(u32, u32)>> = BTreeMap::new();
        for (file, mut occ) in by_file {
            if self.cancelled() {
                break;
            }
            occ.sort_unstable();
            occ.dedup();
            let bodies: Vec<SymbolId> = self.idx.file_symbols(file as usize).filter(|&s| db.symbol(s).kind.is_callable() && db.symbol(s).flags.contains(SymbolFlags::DEFINITION)).collect();
            for (start, end) in occ {
                let enclosing = bodies
                    .iter()
                    .copied()
                    .filter(|&f| {
                        let s = db.symbol(f);
                        let (n0, n1) = self.symbol_name_range(f);
                        // A constructor or destructor site in a return type or at class scope is not a call.
                        let outside_name = if is_ctor_or_dtor { start >= n1 } else { !(n0 <= start && start < n1) };
                        s.extent_start <= start && end <= s.extent_end && outside_name
                    })
                    .min_by_key(|&f| db.symbol(f).extent_end - db.symbol(f).extent_start);
                if let Some(f) = enclosing {
                    callers.entry(f).or_default().push((start, end));
                }
            }
        }
        callers.into_iter().map(|(function, ranges)| CallSite { function, ranges }).collect()
    }

    /// Find `: field(args)` / `: field{args}` member-initializer sites constructing a field of
    /// `owner_rec` via one of `targets` (symmetric counterpart to `outgoing_calls` member-init).
    fn collect_member_init_callers(
        &self,
        targets: &[SymbolId],
        owner_rec: SymbolId,
        certain_only: bool,
        by_file: &mut BTreeMap<u32, Vec<(u32, u32)>>,
    ) {
        use rayon::prelude::*;

        let db = &self.idx.db;
        let rec_name = db.name(owner_rec);
        let rec_hash = crate::workspace::index::ident_hash(rec_name);
        let mut type_hashes = vec![rec_hash];
        let mut type_names = vec![rec_name];

        // 1. Check TypeAliases declared in `owner_rec`'s own header (at most 1 file) whose span mentions `rec_name`.
        let owner_fi = db.symbol(owner_rec).file.index();
        if let Some(owner_f) = self.idx.files.get(owner_fi)
            && let Some(otext) = self.texts.text(&owner_f.path)
        {
            let otext = otext.as_str();
            for sym in self.idx.file_symbols(owner_fi) {
                let ss = db.symbol(sym);
                if ss.kind == SymbolKind::TypeAlias {
                    let span = otext.get(ss.extent_start as usize..(ss.extent_end as usize).min(otext.len())).unwrap_or("");
                    if memchr::memmem::find(span.as_bytes(), rec_name.as_bytes()).is_some()
                        && self.resolve_records(std::iter::once(sym)).contains(&owner_rec)
                    {
                        let aname = db.name(sym);
                        let h = crate::workspace::index::ident_hash(aname);
                        if !type_hashes.contains(&h) {
                            type_hashes.push(h);
                            type_names.push(aname);
                        }
                    }
                }
            }
        }

        // 2. Pre-filter in RAM to files that actually declare a `Field` on a record that has >= 1 `Constructor`.
        let cand_field_files: Vec<(usize, &str, Vec<(SymbolId, SymbolId)>)> = self
            .idx
            .live_files()
            .filter_map(|(fi, f)| {
                if !type_hashes.iter().any(|h| f.idents.binary_search(h).is_ok()) {
                    return None;
                }
                let mut flds = Vec::new();
                for sym in self.idx.file_symbols(fi) {
                    let fs = db.symbol(sym);
                    if fs.kind != SymbolKind::Field {
                        continue;
                    }
                    let Some(holder) = fs.parent.filter(|&p| db.symbol(p).kind.is_record()).map(|p| self.idx.hier.canonical(p)) else {
                        continue;
                    };
                    if db.children(holder).iter().any(|&c| db.symbol(c).kind == SymbolKind::Constructor) {
                        flds.push((sym, holder));
                    }
                }
                (!flds.is_empty()).then_some((fi, f.path.as_str(), flds))
            })
            .collect();

        if cand_field_files.is_empty() || self.cancelled() {
            return;
        }

        let holder_fields: Vec<(SymbolId, &str)> = cand_field_files
            .par_iter()
            .flat_map_iter(|&(fi, fpath, ref flds)| {
                if self.cancelled() {
                    return Vec::new();
                }
                let Some(ftext) = self.texts.text(fpath) else { return Vec::new() };
                let ftext = ftext.as_str();
                // Also pick up same-file `using LocalAlias = Inner;` without extra I/O.
                let mut local_names: Vec<&str> = type_names.clone();
                for sym in self.idx.file_symbols(fi) {
                    let ss = db.symbol(sym);
                    if ss.kind == SymbolKind::TypeAlias {
                        let span = ftext.get(ss.extent_start as usize..(ss.extent_end as usize).min(ftext.len())).unwrap_or("");
                        if local_names.iter().any(|tn| memchr::memmem::find(span.as_bytes(), tn.as_bytes()).is_some())
                            && self.resolve_records(std::iter::once(sym)).contains(&owner_rec)
                        {
                            let aname = db.name(sym);
                            if !local_names.contains(&aname) {
                                local_names.push(aname);
                            }
                        }
                    }
                }
                let mut local = Vec::new();
                for &(fld, holder) in flds {
                    let fs = db.symbol(fld);
                    let decl_head = ftext.get(fs.extent_start as usize..(fs.name_offset as usize).min(ftext.len())).unwrap_or("");
                    if !local_names.iter().any(|tn| memchr::memmem::find(decl_head.as_bytes(), tn.as_bytes()).is_some()) {
                        continue;
                    }
                    if self.field_records(fpath, ftext, fs.name_offset, fld).contains(&owner_rec) {
                        local.push((holder, db.name(fld)));
                    }
                }
                local
            })
            .collect();

        if holder_fields.is_empty() || self.cancelled() {
            return;
        }

        let mut ctor_defs: BTreeMap<u32, Vec<(SymbolId, Vec<&str>)>> = BTreeMap::new();
        for (holder, fname) in holder_fields {
            for &child in db.children(holder) {
                if db.symbol(child).kind != SymbolKind::Constructor {
                    continue;
                }
                let cdef = self.with_body(child);
                let cs = db.symbol(cdef);
                if !cs.flags.contains(SymbolFlags::DEFINITION) {
                    continue;
                }
                let f_u32 = cs.file.index() as u32;
                // Only inspect constructor files whose identifier bloom/sorted list actually contains `fname`.
                if let Some(finfo) = self.idx.files.get(f_u32 as usize) {
                    let fh = crate::workspace::index::ident_hash(fname);
                    if finfo.idents.binary_search(&fh).is_err() {
                        continue;
                    }
                }
                let entry = ctor_defs.entry(f_u32).or_default();
                if let Some((_, names)) = entry.iter_mut().find(|(id, _)| *id == cdef) {
                    if !names.contains(&fname) {
                        names.push(fname);
                    }
                } else {
                    entry.push((cdef, vec![fname]));
                }
            }
        }

        let ctor_files: Vec<(u32, Vec<(SymbolId, Vec<&str>)>)> = ctor_defs.into_iter().collect();
        let hits: Vec<(u32, Vec<(u32, u32)>)> = ctor_files
            .par_iter()
            .filter_map(|&(file_u32, ref defs)| {
                if self.cancelled() {
                    return None;
                }
                let file_entry = self.idx.files.get(file_u32 as usize)?;
                let hpath = file_entry.path.as_str();
                let htext = self.texts.text(hpath)?;
                let htext = htext.as_str();

                // Cheap byte check on each constructor's extent before lexing the whole file:
                // skip constructors whose source text has no `:` or none of `fnames`.
                let any_candidate = defs.iter().any(|(cdef, fnames)| {
                    let cs = db.symbol(*cdef);
                    let ext = htext.get(cs.name_offset as usize..(cs.extent_end as usize).min(htext.len())).unwrap_or("");
                    ext.as_bytes().contains(&b':')
                        && fnames.iter().any(|fnm| memchr::memmem::find(ext.as_bytes(), fnm.as_bytes()).is_some())
                });
                if !any_candidate {
                    return None;
                }

                let htoks = sig_tokens(htext);
                let hbrackets = EnclosingBrackets::build(&htoks, htext);
                let hctx = BracketCtx::File(&hbrackets);
                let mut file_hits = Vec::new();
                for (cdef, fnames) in defs {
                    let cs = *db.symbol(*cdef);
                    let ext = htext.get(cs.name_offset as usize..(cs.extent_end as usize).min(htext.len())).unwrap_or("");
                    if !ext.as_bytes().contains(&b':')
                        || !fnames.iter().any(|fnm| memchr::memmem::find(ext.as_bytes(), fnm.as_bytes()).is_some())
                    {
                        continue;
                    }
                    let (_, cname1) = self.symbol_name_range(*cdef);
                    let cfirst = htoks.partition_point(|t| t.start < cs.extent_start);
                    let Some((s0, s1)) = ctor_init_span(&htoks, cfirst, cname1, cs.extent_end) else { continue };
                    let k0 = htoks.partition_point(|t| t.start < s0);
                    for k in k0..htoks.len() {
                        let tk = htoks[k];
                        if tk.start >= s1 {
                            break;
                        }
                        if tk.kind != K::Ident || !fnames.contains(&tk.text(htext)) {
                            continue;
                        }
                        let sites = ctor_syntax::classify_ctor_site(&htoks, htext, k, hctx);
                        if sites.is_empty() {
                            continue;
                        }
                        let mut r = Vec::new();
                        let mut guessed = false;
                        for site in sites.as_slice() {
                            super::types::take_guess();
                            r.extend(self.resolve_ctor_call(hpath, htext, &htoks, k, owner_rec, site));
                            guessed |= super::types::take_guess();
                        }
                        r.sort_unstable();
                        r.dedup();
                        let inside = r.iter().filter(|c| targets.binary_search(c).is_ok()).count();
                        let same_ctor_owner = !guessed
                            && inside > 0
                            && r.iter().all(|&c| {
                                let ck = self.idx.hier.canonical(c);
                                db.symbol(ck).kind == SymbolKind::Constructor && db.symbol(ck).parent == Some(owner_rec)
                            });
                        if inside > 0 && (!certain_only || inside == r.len() || same_ctor_owner) {
                            file_hits.push((tk.start, tk.end()));
                        }
                    }
                }
                (!file_hits.is_empty()).then_some((file_u32, file_hits))
            })
            .collect();

        for (file_u32, file_hits) in hits {
            by_file.entry(file_u32).or_default().extend(file_hits);
        }
    }

    /// Functions called from the body of `function`.
    pub fn outgoing_calls(&self, function: SymbolId) -> Vec<CallSite> {
        let db = &self.idx.db;
        let s = *db.symbol(function);
        let path = db.file_path(function);
        let Some(text) = self.texts.text(path) else { return Vec::new() };
        let text = text.as_str();
        let toks = sig_tokens(text);
        let (_, name1) = self.symbol_name_range(function);
        let mut callees: BTreeMap<SymbolId, Vec<(u32, u32)>> = BTreeMap::new();
        let first = toks.partition_point(|t| t.start < s.extent_start);
        let brackets = EnclosingBrackets::build(&toks, text);
        let ctx = BracketCtx::File(&brackets);
        let ctor_enabled = ctor_refs_enabled();
        let init_span = (ctor_enabled && s.kind == SymbolKind::Constructor).then(|| ctor_init_span(&toks, first, name1, s.extent_end)).flatten();
        let local_kinds = self.local_kinds(&toks, text, path, s.extent_start, s.extent_end);
        let is_local = |idx: usize| {
            !(idx > 0 && matches!(toks[idx - 1].kind, K::Dot | K::Arrow | K::ColonColon))
                && local_kinds.get(idx).and_then(|x| *x).is_some()
        };

        for i in first..toks.len() {
            if (i - first) % 256 == 255 && self.cancelled() {
                break;
            }
            let t = toks[i];
            if t.start >= s.extent_end {
                break;
            }
            if t.kind != K::Ident || t.keyword == crate::lexer::Keyword::Reserved || t.start < name1 {
                continue;
            }
            if ctor_enabled && i > 0 && toks[i - 1].kind == K::Tilde && ctor_syntax::is_destructor_call(&toks, text, i, ctx) {
                let mut found: Vec<SymbolId> = self.definition_checked_with(&toks, path, text, i, true, ctx).0.into_iter().filter(|&c| db.symbol(c).kind.is_callable()).collect();
                found.iter_mut().for_each(|c| *c = self.with_body(*c));
                found.sort_unstable();
                found.dedup();
                for c in found {
                    callees.entry(c).or_default().push((t.start, t.end()));
                }
                continue;
            }
            if ctor_enabled {
                let sites = ctor_syntax::classify_ctor_site(&toks, text, i, ctx);
                if !sites.is_empty() {
                    if is_local(i) {
                        continue;
                    }
                    let resolved = self.definition_checked_sites(&toks, path, text, i, true, ctx, Some(&sites)).0;
                    let mut found: Vec<SymbolId> = resolved.iter().copied().filter(|&c| db.symbol(c).kind.is_callable()).collect();
                    if found.is_empty() && resolved.iter().any(|&c| db.symbol(c).kind == SymbolKind::TypeAlias) {
                        let recs = self.resolve_records(resolved.iter().copied().filter(|&c| db.symbol(c).kind == SymbolKind::TypeAlias));
                        for rec in recs {
                            for site in sites.as_slice() {
                                found.extend(self.resolve_ctor_call(path, text, &toks, i, rec, site).into_iter().filter(|&c| db.symbol(c).kind.is_callable()));
                            }
                        }
                    }
                    if found.is_empty() && init_span.is_some_and(|(s0, s1)| s0 <= t.start && t.start < s1) {
                        for &fld in resolved.iter().filter(|&&c| db.symbol(c).kind == SymbolKind::Field) {
                            for rec in self.field_records(path, text, t.start, fld) {
                                for site in sites.as_slice() {
                                    found.extend(self.resolve_ctor_call(path, text, &toks, i, rec, site).into_iter().filter(|&c| db.symbol(c).kind.is_callable()));
                                }
                            }
                        }
                    }
                    found.iter_mut().for_each(|c| *c = self.with_body(*c));
                    found.sort_unstable();
                    found.dedup();
                    for c in found {
                        callees.entry(c).or_default().push((t.start, t.end()));
                    }
                    continue;
                }
            }
            let after_name = toks.get(i + 1).map(|n| n.kind);
            if !matches!(after_name, Some(K::LParen | K::Lt | K::LBrace)) {
                continue;
            }
            if is_local(i) {
                continue;
            }
            let resolved = self.definition_checked_with(&toks, path, text, i, ctor_enabled, ctx).0;
            let mut found: Vec<SymbolId> = resolved.iter().copied().filter(|&c| db.symbol(c).kind.is_callable()).collect();
            if after_name != Some(K::LParen) && found.is_empty() {
                continue;
            }
            found.iter_mut().for_each(|c| *c = self.with_body(*c));
            found.sort_unstable();
            found.dedup();
            for c in found {
                callees.entry(c).or_default().push((t.start, t.end()));
            }
        }
        callees.into_iter().map(|(function, ranges)| CallSite { function, ranges }).collect()
    }
}
