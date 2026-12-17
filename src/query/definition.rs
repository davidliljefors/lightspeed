//! Go-to-definition: resolves the identifier under the cursor to the declarations it may name.

use super::ctor_syntax::{self, BracketCtx};
use super::{Decls, Query, call_arity, drop_forward_declarations, ident_at, is_forward_decl_kind, sig_tokens, types};
use crate::base::ids::Idx;
use crate::lexer::{Token, TokenKind};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// Rollback escape hatch: setting `LIGHTSPEED_DISABLE_CTOR_REFS` (to anything other than `""` or `"0"`)
/// disables constructor/destructor overload resolution and restores class-target resolution.
pub(crate) fn ctor_refs_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("LIGHTSPEED_DISABLE_CTOR_REFS").is_none_or(|v| v.is_empty() || v == "0"))
}

impl Query<'_> {
    /// Declarations the identifier at `offset` may refer to, best first
    /// (all top-scoring candidates). Out-of-line members resolve to their
    /// definitions when one exists, otherwise to the declaration.
    pub fn definition(&self, path: &str, text: &str, offset: u32) -> Vec<SymbolId> {
        let toks = sig_tokens(text);
        if let Some(i) = ident_at(&toks, text, offset) {
            self.definition_in(&toks, path, text, i)
        } else {
            self.operator_definition(&toks, path, text, offset)
        }
    }

    /// [`Self::definition`] for the identifier token `toks[i]` of an already lexed file.
    pub(super) fn definition_in(&self, toks: &[Token], path: &str, text: &str, i: usize) -> Vec<SymbolId> {
        let mut out = self.resolve_identifier(toks, path, text, i, &|_| true, &mut false, true, ctor_refs_enabled(), BracketCtx::Single, None);
        if out.len() > 1
            && let Some(f) = self.idx.file_index(path)
        {
            let reach = self.idx.reachable_files(f);
            let in_reach: Vec<SymbolId> = out
                .iter()
                .copied()
                .filter(|&c| self.location(c).is_some_and(|l| reach.contains(&l.file)))
                .collect();
            if !in_reach.is_empty() {
                out = in_reach;
            }
        }
        out
    }

    /// [`Self::definition_in`] considering only symbols whose kind satisfies `kind_ok`.
    pub(super) fn definition_of_kind(&self, toks: &[Token], path: &str, text: &str, i: usize, kind_ok: &dyn Fn(SymbolKind) -> bool) -> Vec<SymbolId> {
        self.resolve_identifier(toks, path, text, i, kind_ok, &mut false, false, false, BracketCtx::Single, None)
    }

    /// [`Self::definition_in`] that also says whether it had to guess: `guessed` is set for a member
    /// access whose receiver type is unknown, which then matches every member of that name.
    pub(super) fn definition_checked(&self, toks: &[Token], path: &str, text: &str, i: usize) -> (Vec<SymbolId>, bool) {
        self.definition_checked_with(toks, path, text, i, ctor_refs_enabled(), BracketCtx::Single)
    }

    /// [`Self::definition_checked`] with explicit constructor-resolution toggle and prebuilt file brackets.
    pub(super) fn definition_checked_with(
        &self,
        toks: &[Token],
        path: &str,
        text: &str,
        i: usize,
        resolve_ctors: bool,
        ctx: BracketCtx<'_>,
    ) -> (Vec<SymbolId>, bool) {
        self.definition_checked_sites(toks, path, text, i, resolve_ctors, ctx, None)
    }

    /// [`Self::definition_checked_with`] reusing an already computed [`ctor_syntax::CtorSites`].
    #[allow(clippy::too_many_arguments)]
    pub(super) fn definition_checked_sites(
        &self,
        toks: &[Token],
        path: &str,
        text: &str,
        i: usize,
        resolve_ctors: bool,
        ctx: BracketCtx<'_>,
        pre_sites: Option<&ctor_syntax::CtorSites>,
    ) -> (Vec<SymbolId>, bool) {
        let mut guessed = false;
        super::types::take_guess();
        let r = self.resolve_identifier(toks, path, text, i, &|_| true, &mut guessed, true, resolve_ctors, ctx, pre_sites);
        (r, guessed | super::types::take_guess())
    }

    /// `any_kind` says `kind_ok` accepts everything, which is what lets the unknown-receiver answer be shared.
    #[allow(clippy::too_many_arguments)]
    fn resolve_identifier(
        &self,
        toks: &[Token],
        path: &str,
        text: &str,
        i: usize,
        kind_ok: &dyn Fn(SymbolKind) -> bool,
        guessed: &mut bool,
        any_kind: bool,
        resolve_ctors: bool,
        ctx: BracketCtx<'_>,
        pre_sites: Option<&ctor_syntax::CtorSites>,
    ) -> Vec<SymbolId> {
        let offset = toks[i].start;
        let name = toks[i].text(text);
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let fi = self.idx.file_index(path);

        // A constructor or destructor declaration/definition spells the class name, so match its exact
        // declaration token via the name table when `~` or `(`/`<` is present (never walking all `file_symbols`).
        if ctor_refs_enabled() {
            let tilde_start = (i > 0 && toks[i - 1].kind == TokenKind::Tilde).then(|| toks[i - 1].start);
            let can_be_ctor_dtor_decl = tilde_start.is_some()
                || matches!(toks.get(i + 1).map(|t| t.kind), Some(TokenKind::LParen | TokenKind::Lt));
            if can_be_ctor_dtor_decl {
                let bucket: &[SymbolId] = if tilde_start.is_some() {
                    db.names.lookup(&format!("~{name}")).map_or(&[], |id| db.lookup_id(id))
                } else {
                    db.lookup(name)
                };
                for &sym in bucket {
                    let s = db.symbol(sym);
                    let exact = match s.kind {
                        SymbolKind::Constructor => s.name_offset == offset && db.file_path(sym) == path,
                        SymbolKind::Destructor => tilde_start == Some(s.name_offset) && db.file_path(sym) == path,
                        _ => false,
                    };
                    if exact && kind_ok(s.kind) {
                        return if s.flags.contains(SymbolFlags::DEFINITION) {
                            vec![sym]
                        } else {
                            vec![self.prefer_ctor_def(hier.canonical(sym))]
                        };
                    }
                }
            }
        }

        if matches!(toks.get(i + 1).map(|t| t.kind), Some(TokenKind::LParen | TokenKind::Lt)) {
            let tok_start = toks[i].start;
            for &sym in db.lookup(name) {
                let s = db.symbol(sym);
                if matches!(s.kind, SymbolKind::Function | SymbolKind::Method)
                    && s.name_offset == tok_start
                    && db.file_path(sym) == path
                    && kind_ok(s.kind)
                {
                    if s.flags.contains(SymbolFlags::DEFINITION) {
                        return vec![sym];
                    }
                    if s.kind == SymbolKind::Method {
                        let defs = hier.out_of_line_defs(hier.canonical(sym));
                        return if defs.is_empty() { vec![sym] } else { defs.to_vec() };
                    }
                    let defs = self.linked_functions(sym);
                    return if defs.is_empty() { vec![sym] } else { defs };
                }
            }
        }

        let scopes = self.scopes_at(fi, offset);
        if ctor_refs_enabled() && ctor_syntax::is_destructor_call(toks, text, i, ctx) {
            return self.resolve_dtor_call(toks, path, text, i, &scopes, kind_ok, guessed, resolve_ctors);
        }

        let member = i > 0 && matches!(toks[i - 1].kind, TokenKind::Dot | TokenKind::Arrow);
        let mut qual: Vec<&str> = Vec::new();
        let mut j = i;
        while j >= 2
            && toks[j - 1].kind == TokenKind::ColonColon
            && toks[j - 2].kind == TokenKind::Ident
            && !crate::lexer::is_reserved_keyword(toks[j - 2].text(text))
        {
            qual.push(toks[j - 2].text(text));
            j -= 2;
        }
        qual.reverse();
        let global = j >= 1 && toks[j - 1].kind == TokenKind::ColonColon;
        if j == i && i >= 2 && toks[i - 1].kind == TokenKind::ColonColon && matches!(toks[i - 2].kind, TokenKind::Gt | TokenKind::RParen | TokenKind::RBracket) {
            // `Tmpl<T>::name`: the qualifier is a type we do not follow, so it cannot be told from a bare name.
            *guessed = true;
        }
        let arity = (toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::LParen)).then(|| call_arity(toks, i + 1));

        let (in_scope, in_bases) = self.scope_set(&scopes);

        let elaborated = i > 0 && matches!(toks[i - 1].keyword, crate::lexer::Keyword::Class | crate::lexer::Keyword::Struct | crate::lexer::Keyword::Union | crate::lexer::Keyword::Enum);
        let name_id = db.names.lookup(name);
        let same_name = || name_id.map_or(&[][..], |n| db.lookup_id(n));
        let strip_ctors = ctor_refs_enabled() && qual.last().copied() != Some(name);
        let keep = |c: SymbolId| {
            let k = db.symbol(c).kind;
            (!strip_ctors || !matches!(k, SymbolKind::Constructor | SymbolKind::Destructor))
                && kind_ok(k)
                && (!elaborated || k.is_type() || k == SymbolKind::Macro)
                && self.function_local_visible(c, fi, offset)
        };
        let all_named = || -> Vec<SymbolId> {
            let mut v: Vec<SymbolId> = same_name().iter().map(|&c| hier.canonical(c)).filter(|&c| keep(c)).collect();
            v.sort_unstable();
            v.dedup();
            v
        };

        // A popular name (`copyFields`) has thousands of same-named symbols, so the bucket by name is only walked
        // when nothing narrower is known: a receiver type or written qualifier is looked up through its scope instead.
        let mut cands: Vec<SymbolId> = Vec::new();
        let mut narrowed = false;
        let mut shared_key = None;
        // Template arguments after the name would change which specialization is picked.
        let shareable = any_kind && toks.get(i + 1).is_none_or(|t| t.kind != TokenKind::Lt);
        if member {
            let recv = toks[i - 1].start;
            let types = self.receiver_types_in(path, text, &toks[..i - 1], recv as usize, &scopes);
            *guessed = types.is_empty();
            if types.is_empty() && shareable && qual.is_empty()
                && let Some(n) = name_id
            {
                let key = (n, arity, true);
                if let Some(hit) = self.unknown_receiver.lock().unwrap().get(&key) {
                    return hit.to_vec();
                }
                shared_key = Some(key);
            }
            if !types.is_empty() {
                let mut owners = Vec::new();
                for &t in &types {
                    owners.push(t);
                    hier.all_bases(t, &mut owners);
                }
                if let Some(n) = name_id {
                    cands = owners
                        .iter()
                        .flat_map(|&o| db.children(o).iter().copied())
                        .filter(|&c| db.symbol(c).name == n)
                        .map(|c| hier.canonical(c))
                        .filter(|&c| keep(c) && db.symbol(c).parent.is_some_and(|p| owners.contains(&p)))
                        .collect();
                    cands.sort_unstable();
                    cands.dedup();
                }
                if cands.is_empty() {
                    *guessed = true;
                } else {
                    narrowed = true;
                }
            }
        }
        if !narrowed && qual.is_empty() {
            cands = all_named();
        }
        if !qual.is_empty() {
        }

        // Computed on first use: most lookups never need them.
        let decls = std::cell::OnceCell::new();
        let decls_at = || -> &Decls {
            decls.get_or_init(|| Decls {
                local: self.scope_decls_at(path, toks, text, i, false),
                included: fi.map(|f| self.idx.included_decls(f)),
            })
        };

        if global && qual.is_empty() {
            let top: Vec<SymbolId> = cands.iter().copied().filter(|&c| db.symbol(c).parent.is_none()).collect();
            if !top.is_empty() {
                cands = top;
            }
        }
        if !qual.is_empty() {
            let mut buf = String::new();
            let enclosing: Vec<String> = scopes.iter().map(|&s| db.qualified_name(s)).collect();
            let seed: Option<Vec<SymbolId>> = narrowed.then(|| cands.clone());
            let unscoped_enum_owner = |c: SymbolId| -> Option<SymbolId> {
                if db.symbol(c).kind != SymbolKind::EnumConstant {
                    return None;
                }
                let ep = db.symbol(c).parent?;
                let es = db.symbol(ep);
                (es.kind == SymbolKind::Enum && !es.flags.contains(SymbolFlags::SCOPED))
                    .then_some(es.parent)
                    .flatten()
            };
            let mut by_qualifier = |want: &str| -> Vec<SymbolId> {
                // Only a symbol whose parent (or enclosing owner for an unscoped enum constant)
                // is called like the last written component can match, so that is all we walk.
                let under: Vec<SymbolId> = match &seed {
                    Some(s) => s.clone(),
                    None => match (name_id, db.names.lookup(want.rsplit("::").next().unwrap_or(want))) {
                        (Some(n), Some(q)) => db
                            .lookup_id(n)
                            .iter()
                            .map(|&c| hier.canonical(c))
                            .filter(|&c| {
                                keep(c)
                                    && (db.symbol(c).parent.is_some_and(|p| db.symbol(p).name == q)
                                        || unscoped_enum_owner(c).is_some_and(|p| db.symbol(p).name == q))
                            })
                            .collect(),
                        _ => Vec::new(),
                    },
                };
                // (length of the namespace prefix before the written qualifier, whether an enclosing scope spells it, whether a `using` brings it in)
                let mut hits: Vec<(SymbolId, usize, bool, bool)> = Vec::new();
                for &c in &under {
                    for p in [db.symbol(c).parent, unscoped_enum_owner(c)].into_iter().flatten() {
                        buf.clear();
                        db.write_qualified_name(p, &mut buf);
                        if buf == want {
                            hits.push((c, 0, true, false));
                            break;
                        } else if !global && let Some(r) = buf.strip_suffix(want).and_then(|r| r.strip_suffix("::")) {
                            let in_using = decls_at().names_contain(r.rsplit("::").next().unwrap_or(r));
                            hits.push((c, r.len() + 2, enclosing.iter().any(|e| e == r), in_using));
                            break;
                        }
                    }
                }
                // `X::` written inside `n` means `n::X` (innermost wins); from outside it means the global `X`,
                // and only when nothing else is spelled that way may a `using namespace` reach a deeper one.
                let valid = hits.iter().filter(|h| h.2).map(|h| h.1).max();
                match valid {
                    Some(len) => hits.iter().filter(|h| h.2 && h.1 == len).map(|h| h.0).collect(),
                    None => {
                        let used: Vec<SymbolId> = hits.iter().filter(|h| h.3).map(|h| h.0).collect();
                        if !used.is_empty() { used } else { hits.iter().map(|h| h.0).collect() }
                    }
                }
            };
            let mut filtered = by_qualifier(&qual.join("::"));
            if filtered.is_empty()
                && let Some(target) = decls_at().alias(qual[0])
            {
                // `namespace fs = std::filesystem;` makes `fs::` mean `std::filesystem::`.
                let mut want = target.to_owned();
                for q in &qual[1..] {
                    want.push_str("::");
                    want.push_str(q);
                }
                filtered = by_qualifier(&want);
            }
            if filtered.is_empty() {
                // `using RD = RenderingDevice;` makes `RD::` mean `RenderingDevice::`. A class's own alias
                // (`using Super_t = Base;`) is found through the scope we are in before any other of that name.
                let nested: Vec<SymbolId> = db
                    .names
                    .lookup(qual[0])
                    .map(|n| in_scope.iter().chain(&in_bases).flat_map(|&s| db.children(s).iter().copied()).filter(|&c| db.symbol(c).name == n && db.symbol(c).kind == crate::symbols::SymbolKind::TypeAlias).collect())
                    .unwrap_or_default();
                let aliases: Vec<SymbolId> = if nested.is_empty() {
                    db.lookup(qual[0])
                        .iter()
                        .copied()
                        .filter(|&c| {
                            let s = db.symbol(c);
                            s.kind == crate::symbols::SymbolKind::TypeAlias
                                && self.function_local_visible(c, fi, offset)
                                && !s.parent.is_some_and(|p| {
                                    let p = hier.canonical(p);
                                    db.symbol(p).kind.is_record() && !in_scope.contains(&p) && !in_bases.contains(&p)
                                })
                        })
                        .collect()
                } else {
                    nested
                };
                let mut targets = self.resolve_qualifiers(aliases);
                for &m in db.lookup(qual[0]).iter().filter(|&&c| db.symbol(c).kind == crate::symbols::SymbolKind::Macro) {
                    if let Some(t) = self.object_macro_target(m) {
                        let last = t.rsplit("::").next().unwrap_or(&t);
                        let named: Vec<SymbolId> = db.lookup(last).iter().copied().filter(|&c| db.symbol(c).kind.is_type()).collect();
                        targets.extend(self.resolve_records(named));
                    }
                }
                for rec in targets {
                    let mut want = db.qualified_name(rec);
                    for q in &qual[1..] {
                        want.push_str("::");
                        want.push_str(q);
                    }
                    filtered.extend(by_qualifier(&want));
                }
                if filtered.is_empty()
                    && let Some(&last_q) = qual.last()
                {
                    // `Derived::member` where `member` is declared in a base class of `Derived`.
                    let want_rec = qual.join("::");
                    let mut bases = Vec::new();
                    for &rec in db.lookup(last_q) {
                        if db.symbol(rec).kind.is_record() && self.function_local_visible(rec, fi, offset) {
                            let rq = db.qualified_name(rec);
                            if rq == want_rec || (!global && rq.strip_suffix(&want_rec).is_some_and(|p| p.ends_with("::"))) {
                                hier.all_bases(rec, &mut bases);
                            }
                        }
                    }
                    for b in bases {
                        filtered.extend(by_qualifier(&db.qualified_name(b)));
                    }
                }
                filtered.sort_unstable();
                filtered.dedup();
            }
            if filtered.is_empty() {
                // Nothing lives under the written qualifier, so any survivor is a same-named stranger.
                *guessed = true;
                if !narrowed {
                    let base_fallback = if !member && !global {
                        in_scope
                            .iter()
                            .copied()
                            .find(|&s| db.symbol(s).kind.is_record())
                            .filter(|&cls| {
                                let want_q = qual.join("::");
                                let cls_q = db.qualified_name(cls);
                                !(cls_q == want_q || cls_q.strip_suffix(&want_q).is_some_and(|p| p.ends_with("::")))
                            })
                            .map(|cls| {
                                let mut bases = Vec::new();
                                hier.all_bases(cls, &mut bases);
                                bases
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if base_fallback.is_empty()
                        && shareable
                        && !member
                        && let Some(n) = name_id
                    {
                        let key = (n, arity, false);
                        if let Some(hit) = self.unknown_receiver.lock().unwrap().get(&key) {
                            return hit.to_vec();
                        }
                        shared_key = Some(key);
                    }
                    cands = all_named();
                    if !base_fallback.is_empty() {
                        let from_bases: Vec<SymbolId> = cands
                            .iter()
                            .copied()
                            .filter(|&c| db.symbol(c).parent.is_some_and(|p| base_fallback.contains(&hier.canonical(p))))
                            .collect();
                        if !from_bases.is_empty() {
                            cands = from_bases;
                        }
                    }
                }
            } else {
                filtered.sort_unstable();
                filtered.dedup();
                cands = filtered;
            }
        }

        drop_forward_declarations(db, &mut cands);
        // Names with internal linkage belong to one translation unit: only the querying file and what it includes see them.
        let mut saw_internal = false;
        if let Some(f) = fi {
            let mut reach = None;
            cands.retain(|&c| {
                if !self.has_internal_linkage(c) {
                    return true;
                }
                saw_internal = true;
                let Some(file) = self.location(c).map(|l| l.file) else { return true };
                file as usize == f || reach.get_or_insert_with(|| self.idx.reachable_files(f)).contains(&file)
            });
        }
        if cands.iter().any(|&c| db.symbol(c).flags.contains(crate::symbols::SymbolFlags::SPECIALIZATION)) {
            let args = (toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Lt))
                .then(|| types::matching_fwd(toks, i + 1))
                .flatten()
                .map(|c| types::split_args(&toks[i + 2..c], text));
            self.choose_specialization(&mut cands, args.as_deref());
        }
        if !member && qual.is_empty() && !(i > 0 && toks[i - 1].kind == TokenKind::ColonColon) {
            cands.retain(|&c| db.symbol(c).kind.is_callable() || self.visible_unqualified(c, &in_scope, &in_bases, || decls_at()));
            // A bare name never reaches a method of a class we are not inside of when something else can be meant.
            let in_class = |c: SymbolId| db.symbol(c).parent.is_some_and(|p| db.symbol(p).kind.is_record());
            let reachable = |c: SymbolId| db.symbol(c).parent.is_some_and(|p| in_scope.iter().any(|&x| self.same_scope(x, p)) || in_bases.contains(&p));
            let kept: Vec<SymbolId> = cands.iter().copied().filter(|&c| !(db.symbol(c).kind.is_callable() && in_class(c) && !reachable(c))).collect();
            if !kept.is_empty() {
                cands = kept;
            }
        }

        if arity.is_none() && !member && qual.is_empty() && cands.iter().any(|&c| db.symbol(c).kind.is_record()) {
            // Without a call, a class name means the class, not its constructors.
            let is_ctor = |c: SymbolId| {
                let s = db.symbol(c);
                s.kind.is_callable() && s.parent.is_some_and(|p| db.symbol(p).kind.is_record() && db.symbol(p).name == s.name)
            };
            cands.retain(|&c| !is_ctor(c));
        }

        let mut best: (i32, Vec<SymbolId>) = (i32::MIN, Vec::new());
        for &c in &cands {
            let s = db.symbol(c);
            let mut score = 0i32;
            let parent_kind = s.parent.map(|p| db.symbol(p).kind);
            let is_member = parent_kind.is_some_and(|k| k.is_record());
            if member {
                score += if is_member { 4 } else { -6 };
            } else if qual.is_empty() {
                if let Some(p) = s.parent {
                    if let Some(pos) = in_scope.iter().position(|&x| self.same_scope(x, p)) {
                        if db.symbol(p).kind.is_record() {
                            score += 9 - pos.min(1) as i32;
                        } else {
                            let ns_pos = in_scope[..pos].iter().filter(|&&x| !db.symbol(x).kind.is_record()).count();
                            score += 6 - ns_pos.min(3) as i32;
                        }
                    } else if in_bases.contains(&p) {
                        score += 7;
                    } else if db.symbol(p).kind == crate::symbols::SymbolKind::Namespace && decls_at().names_contain(db.names.get(db.symbol(p).name)) {
                        // Named by a `using namespace` in effect here.
                        score += 5;
                    }
                }
                if s.kind == crate::symbols::SymbolKind::EnumConstant
                    && let Some(p) = s.parent.filter(|&p| db.symbol(p).flags.contains(SymbolFlags::SCOPED))
                    && !in_scope.contains(&p)
                {
                    // `enum class` constants need their qualifier.
                    score -= 10;
                }
                if fi.is_some_and(|f| self.idx.files[f].syms.0 <= c.index() as u32 && (c.index() as u32) < self.idx.files[f].syms.1) {
                    score += 1;
                }
            }
            if let Some(n) = arity {
                match db.signature(c) {
                    Some(sig) if u32::from(sig.arity) == n => score += 3,
                    Some(sig) if u32::from(sig.arity) > n => score += 1,
                    Some(_) => score -= 5,
                    None if s.kind.is_record() => score += 1,
                    None => score -= 2,
                }
                if s.kind.is_callable() || s.kind.is_record() {
                    score += 1;
                }
            }
            if score > best.0 {
                best = (score, vec![c]);
            } else if score == best.0 {
                best.1.push(c);
            }
        }

        let mut picked = best.1;
        let same_class = picked.iter().all(|&c| match (db.symbol(c).parent, db.symbol(picked[0]).parent) {
            (Some(a), Some(b)) => self.same_scope(a, b),
            (None, None) => true,
            _ => false,
        });
        let mut by_overloads = false;
        if arity.is_some() && picked.len() > 1 && same_class && picked.iter().all(|&c| db.symbol(c).kind.is_callable()) {
            picked = self.best_overloads(path, text, toks, i, picked);
            by_overloads = true;
        }
        if picked.iter().any(|&c| is_forward_decl_kind(db, c) && db.symbol(c).flags.contains(SymbolFlags::DEFINITION)) {
            picked.retain(|&c| !is_forward_decl_kind(db, c) || db.symbol(c).flags.contains(SymbolFlags::DEFINITION));
        }
        // `typedef struct Foo { ... } Foo;` / `typedef enum Bar { ... } Bar;`:
        // prefer the record/enum declaration over its redundant same-named typedef alias.
        if picked.len() > 1 && picked.iter().any(|&c| db.symbol(c).kind == SymbolKind::TypeAlias) {
            let redundant: Vec<SymbolId> = picked
                .iter()
                .copied()
                .filter(|&c| {
                    db.symbol(c).kind == SymbolKind::TypeAlias && {
                        let q = db.qualified_name(c);
                        picked.iter().any(|&other| {
                            other != c
                                && (db.symbol(other).kind.is_record() || db.symbol(other).kind == SymbolKind::Enum)
                                && db.qualified_name(other) == q
                        })
                    }
                })
                .collect();
            if !redundant.is_empty() && redundant.len() < picked.len() {
                picked.retain(|c| !redundant.contains(c));
            }
        }
        let mut out = Vec::new();
        let push_uniq = |out: &mut Vec<SymbolId>, id: SymbolId| {
            if !out.contains(&id) {
                out.push(id);
            }
        };
        for c in picked {
            let s = db.symbol(c);
            let defs = hier.out_of_line_defs(c);
            if s.flags.contains(SymbolFlags::DEFINITION) {
                push_uniq(&mut out, c);
            } else if !defs.is_empty() {
                for &d in defs {
                    push_uniq(&mut out, d);
                }
            } else if s.kind == SymbolKind::Function {
                let linked = self.linked_functions(c);
                if linked.is_empty() {
                    push_uniq(&mut out, c);
                } else {
                    for d in linked {
                        push_uniq(&mut out, d);
                    }
                }
            } else {
                push_uniq(&mut out, c);
            }
        }
        if resolve_ctors && out.iter().any(|&c| db.symbol(hier.canonical(c)).kind.is_record()) {
            let owned;
            let sites = match pre_sites {
                Some(s) => s,
                None => {
                    owned = ctor_syntax::classify_ctor_site(toks, text, i, ctx);
                    &owned
                }
            };
            if !sites.is_empty() {
                let mut resolved = Vec::new();
                for &c in &out {
                    let rec = hier.canonical(c);
                    if db.symbol(rec).kind.is_record() {
                        for site in sites.as_slice() {
                            for r in self.resolve_ctor_call(path, text, toks, i, rec, site) {
                                if kind_ok(db.symbol(r).kind) && !resolved.contains(&r) {
                                    resolved.push(r);
                                }
                            }
                        }
                    } else if !resolved.contains(&c) {
                        resolved.push(c);
                    }
                }
                out = resolved;
                by_overloads = true;
            }
        }
        if let Some(key) = shared_key
            && !by_overloads
            && !saw_internal
            && !out.iter().any(|&c| db.is_function_local(c))
        {
            self.unknown_receiver.lock().unwrap().insert(key, std::sync::Arc::new(out.clone()));
        }
        out
    }

    /// Resolves an explicit destructor call `~T()` (`p->~T()`, `x.~T()`, `p->ns::T::~T()`).
    #[allow(clippy::too_many_arguments)]
    fn resolve_dtor_call(
        &self,
        toks: &[Token],
        path: &str,
        text: &str,
        i: usize,
        scopes: &[SymbolId],
        kind_ok: &dyn Fn(SymbolKind) -> bool,
        guessed: &mut bool,
        resolve_ctors: bool,
    ) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let name = toks[i].text(text);
        let tilde = i - 1;
        let mut recs: Vec<SymbolId> = Vec::new();
        let mut raw_types: Vec<SymbolId> = Vec::new();

        if tilde >= 2 && toks[tilde - 1].kind == TokenKind::ColonColon && toks[tilde - 2].kind == TokenKind::Ident {
            let qual_types = self.resolve_identifier(toks, path, text, tilde - 2, &|k| k.is_type(), guessed, false, false, BracketCtx::Single, None);
            raw_types.clone_from(&qual_types);
            recs = self.resolve_records(qual_types);
        } else {
            if tilde >= 1 && matches!(toks[tilde - 1].kind, TokenKind::Dot | TokenKind::Arrow) {
                let recv = self.receiver_types_in(path, text, &toks[..tilde - 1], toks[tilde - 1].start as usize, scopes);
                for r in recv {
                    let r_canon = hier.canonical(r);
                    // Derived injected-class-name hides same-named base (`b::Obj` hides `a::Obj` in `q->~Obj()`).
                    if db.symbol(r_canon).kind.is_record() && db.name(r_canon) == name {
                        if !recs.contains(&r_canon) {
                            recs.push(r_canon);
                        }
                        continue;
                    }
                    let mut bases = Vec::new();
                    hier.all_bases(r, &mut bases);
                    for c in bases {
                        let canon = hier.canonical(c);
                        if db.symbol(canon).kind.is_record() && db.name(canon) == name && !recs.contains(&canon) {
                            recs.push(canon);
                        }
                    }
                }
            }
            if recs.is_empty() {
                let (in_scope, in_bases) = self.scope_set(scopes);
                let fi = self.idx.file_index(path);
                let decls = std::cell::OnceCell::new();
                let decls_at = || -> &Decls {
                    decls.get_or_init(|| Decls {
                        local: self.scope_decls_at(path, toks, text, i, false),
                        included: fi.map(|f| self.idx.included_decls(f)),
                    })
                };
                let mut cands: Vec<SymbolId> = db
                    .lookup(name)
                    .iter()
                    .map(|&c| hier.canonical(c))
                    .filter(|&c| {
                        db.symbol(c).kind.is_type()
                            && self.function_local_visible(c, fi, toks[i].start)
                            && self.visible_unqualified(c, &in_scope, &in_bases, decls_at)
                    })
                    .collect();
                cands.sort_unstable();
                cands.dedup();
                drop_forward_declarations(db, &mut cands);
                raw_types.clone_from(&cands);
                recs = self.resolve_records(cands);
            }
        }

        if !resolve_ctors {
            // Preserve `TypeAlias` candidates (e.g. `p->~WAlias()`) so renaming/referencing `WAlias` edits all its uses without touching `Widget`.
            let src_cands = if raw_types.iter().any(|&c| db.symbol(c).kind == SymbolKind::TypeAlias) { &raw_types } else { &recs };
            return src_cands.iter().copied().filter(|&r| kind_ok(db.symbol(r).kind)).collect();
        }
        let mut out = Vec::new();
        for rec in recs {
            if let Some(&dtor) = db.children(rec).iter().find(|&&c| db.symbol(c).kind == SymbolKind::Destructor) {
                let d = self.prefer_ctor_def(hier.canonical(dtor));
                if kind_ok(db.symbol(d).kind) && !out.contains(&d) {
                    out.push(d);
                }
            } else if kind_ok(db.symbol(rec).kind) && !out.contains(&rec) {
                out.push(rec);
            }
        }
        out
    }

    /// Whether `a` and `b` are the same scope; reopened namespaces are separate
    /// symbols, so those compare by their chain of names.
    pub(super) fn same_scope(&self, mut a: SymbolId, mut b: SymbolId) -> bool {
        use crate::symbols::SymbolKind as K;
        let db = &self.idx.db;
        loop {
            if a == b {
                return true;
            }
            let (sa, sb) = (db.symbol(a), db.symbol(b));
            if sa.kind != K::Namespace || sb.kind != K::Namespace || sa.name != sb.name {
                return false;
            }
            match (sa.parent, sb.parent) {
                (None, None) => return true,
                (Some(pa), Some(pb)) => (a, b) = (pa, pb),
                _ => return false,
            }
        }
    }

    /// True when `c` is visible from `(fi, offset)`: non-local symbols are always
    /// visible here; function-local symbols are only visible from the same file and
    /// inside their enclosing callable's extent (`extent_start..=extent_end`).
    pub(super) fn function_local_visible(&self, c: SymbolId, fi: Option<usize>, offset: u32) -> bool {
        let db = &self.idx.db;
        let Some(enc) = db.enclosing_callable(c) else { return true };
        let Some(fi) = fi else { return false };
        let enc_s = db.symbol(enc);
        self.idx.file_index(db.files.path(enc_s.file)) == Some(fi)
            && offset >= enc_s.extent_start
            && offset <= enc_s.extent_end
    }

    /// Whether `c` can be named without qualification from a scope whose
    /// enclosing scopes are `in_scope` (and inherited ones `in_bases`).
    /// Members of other namespaces and classes need a qualifier or a `using`.
    pub(super) fn visible_unqualified<'t>(&self, c: SymbolId, in_scope: &[SymbolId], in_bases: &[SymbolId], decls: impl FnOnce() -> &'t Decls) -> bool {
        use crate::symbols::SymbolKind as K;
        let db = &self.idx.db;
        if db.symbol(c).kind.is_record() && db.out_of_line_qualifier(c).is_some() {
            let q = db.qualified_name(c);
            let owner = q.rfind("::").map_or("", |i| &q[..i]);
            return in_scope.iter().chain(in_bases).any(|&s| db.qualified_name(s) == owner);
        }
        // Unscoped enumerators and anonymous namespaces belong to the enclosing scope.
        let mut parent = db.symbol(c).parent;
        while let Some(p) = parent {
            let s = db.symbol(p);
            let transparent = (s.kind == K::Enum && !s.flags.contains(SymbolFlags::SCOPED)) || (s.kind == K::Namespace && db.names.get(s.name).is_empty());
            if !transparent {
                break;
            }
            parent = s.parent;
        }
        let Some(p) = parent else { return true };
        let kind = db.symbol(p).kind;
        if !matches!(kind, K::Namespace | K::Enum) && !kind.is_record() {
            return true;
        }
        if in_scope.iter().any(|&s| self.same_scope(s, p)) || in_bases.contains(&p) {
            return true;
        }
        let name = db.names.get(db.symbol(p).name);
        decls().names_contain(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::DiskText;
    use crate::workspace::compile_commands::CompileDb;
    use crate::workspace::index::{Index, IndexConfig};

    struct TestIdx {
        _dir: tempfile::TempDir,
        root: String,
        idx: Index,
    }

    impl TestIdx {
        fn new(files: &[(&str, &str)], tus: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_str().unwrap().replace('\\', "/");
            for (rel, content) in files {
                let p = dir.path().join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, content).unwrap();
            }
            let entries: Vec<String> = tus
                .iter()
                .map(|f| {
                    format!(
                        r#"{{"directory":"{}","file":"{f}","arguments":["clang++","-c","{f}","-I","{}"]}}"#,
                        root, root
                    )
                })
                .collect();
            let cdb = CompileDb::from_json(&format!("[{}]", entries.join(","))).unwrap();
            let idx = Index::build(cdb, IndexConfig::default());
            Self { _dir: dir, root, idx }
        }

        fn path(&self, rel: &str) -> String {
            format!("{}/{rel}", self.root)
        }

        fn defs_at(&self, rel: &str, src: &str, offset: usize) -> Vec<String> {
            let q = Query::new(&self.idx, &DiskText);
            let mut out: Vec<String> = q
                .definition(&self.path(rel), src, offset as u32)
                .into_iter()
                .map(|id| self.idx.db.qualified_name(id))
                .collect();
            out.sort();
            out
        }
    }

    #[test]
    fn unrelated_member_typedef_does_not_leak() {
        let src = "\
struct UnrelatedTarget { static void foo(); };
struct OtherTypedef { typedef UnrelatedTarget Alias; };
struct OtherUsing { using Alias2 = UnrelatedTarget; };
struct Base { virtual void foo() {} };
struct Derived : public Base {
    void foo() override {
        Alias::foo();
        Alias2::foo();
    }
};
";
        let ti = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        let off1 = src.find("Alias::foo()").unwrap() + "Alias::".len();
        let off2 = src.find("Alias2::foo()").unwrap() + "Alias2::".len();
        assert_eq!(ti.defs_at("a.cpp", src, off1), vec!["Base::foo"]);
        assert_eq!(ti.defs_at("a.cpp", src, off2), vec!["Base::foo"]);
    }

    #[test]
    fn global_and_namespace_type_aliases_still_resolve() {
        let src = "\
struct Target { static void foo(); };
using GlobalAlias = Target;
namespace ns {
struct NsTarget { static void bar(); };
using NsAlias = NsTarget;
void inside() {
    NsAlias::bar();
}
}
void caller() {
    GlobalAlias::foo();
}
";
        let ti = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        let off1 = src.find("GlobalAlias::foo()").unwrap() + "GlobalAlias::".len();
        let off2 = src.find("NsAlias::bar()").unwrap() + "NsAlias::".len();
        assert_eq!(ti.defs_at("a.cpp", src, off1), vec!["Target::foo"]);
        assert_eq!(ti.defs_at("a.cpp", src, off2), vec!["ns::NsTarget::bar"]);
    }

    #[test]
    fn unresolved_qualified_call_in_method_prefers_base_class() {
        let src = "\
struct Other { void foo() {} };
struct Base { virtual void foo() {} };
struct Derived : public Base {
    void foo() override {
        UnknownBaseAlias::foo();
    }
};
";
        let ti = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        let off = src.find("UnknownBaseAlias::foo()").unwrap() + "UnknownBaseAlias::".len();
        assert_eq!(ti.defs_at("a.cpp", src, off), vec!["Base::foo"]);
    }

    #[test]
    fn class_own_super_alias_resolves_to_custom_base() {
        let src = "\
struct Base { virtual void foo() {} };
struct CustomBase : public Base { void foo() override {} };
struct Derived : public CustomBase {
    using Super = CustomBase;
    void foo() override {
        Super::foo();
    }
};
";
        let ti = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        let off = src.find("Super::foo()").unwrap() + "Super::".len();
        assert_eq!(ti.defs_at("a.cpp", src, off), vec!["CustomBase::foo"]);
    }
}
