//! Completion: scope, `Qual::`, and `receiver.` / `receiver->` member lists.

use super::{Query, Text, is_ident_byte, sig_tokens};
use crate::base::ids::Idx;
use crate::lexer::TokenKind;
use crate::symbols::{Access, SymbolFlags, SymbolId, SymbolKind};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

/// A scored completion candidate produced by [`Query::completions_scored`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionCandidate {
    pub id: SymbolId,
    /// 1 = direct members / innermost scope, 2 = inherited bases / outer scopes,
    /// 3 = global & namespace symbols / unknown-receiver fallback.
    pub tier: u8,
    /// Inheritance or scope nesting depth (0 = direct, 1 = immediate base, ...).
    pub depth: u8,
    /// Semantic penalty (lower is better).
    pub score: u16,
}

/// Returns a prefix-match penalty (lower is better), or `None` if `name` does not match `prefix`.
/// When `allow_subseq` is true, case-insensitive subsequence matches (e.g. `gt` -> `GetTexture`) are accepted.
pub(crate) fn prefix_match_penalty(name: &str, prefix: &str, allow_subseq: bool) -> Option<u16> {
    if prefix.is_empty() {
        return Some(0);
    }
    if name.starts_with(prefix) {
        return Some(0);
    }
    if name.len() >= prefix.len()
        && name.is_char_boundary(prefix.len())
        && name[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        return Some(10);
    }
    if !allow_subseq {
        return None;
    }
    let nb = name.as_bytes();
    let pb = prefix.as_bytes();
    let mut ni = 0usize;
    let mut boundary_hits = 0u16;
    for &pc in pb {
        let plc = pc.to_ascii_lowercase();
        let mut found = false;
        while ni < nb.len() {
            let nc = nb[ni];
            let is_boundary = ni == 0
                || nb[ni - 1] == b'_'
                || (nc.is_ascii_uppercase() && nb[ni - 1].is_ascii_lowercase());
            ni += 1;
            if nc.to_ascii_lowercase() == plc {
                if is_boundary {
                    boundary_hits = boundary_hits.saturating_add(1);
                }
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }
    let bonus = boundary_hits.min(10);
    Some(35u16.saturating_sub(bonus))
}

fn semantic_penalty(
    kind: SymbolKind,
    access: Access,
    flags: SymbolFlags,
    name: &str,
    is_member_access: bool,
    same_file: bool,
) -> u16 {
    let kind_pen: u16 = if is_member_access {
        if flags.contains(SymbolFlags::STATIC) {
            22
        } else {
            match kind {
                SymbolKind::Method => 0,
                SymbolKind::Field => 4,
                SymbolKind::EnumConstant => 26,
                SymbolKind::Class
                | SymbolKind::Struct
                | SymbolKind::Union
                | SymbolKind::Enum
                | SymbolKind::TypeAlias => 34,
                _ => 18,
            }
        }
    } else {
        match kind {
            SymbolKind::Variable | SymbolKind::Field => 0,
            SymbolKind::Function | SymbolKind::Method => 4,
            SymbolKind::EnumConstant => 10,
            SymbolKind::Class
            | SymbolKind::Struct
            | SymbolKind::Union
            | SymbolKind::Enum
            | SymbolKind::TypeAlias => 14,
            SymbolKind::Namespace => 20,
            SymbolKind::Macro => 28,
            _ => 24,
        }
    };

    let access_pen: u16 = match access {
        Access::Public => 0,
        Access::Protected => 14,
        Access::Private => 28,
    };

    let mut hygiene_pen: u16 = 0;
    if name.starts_with("operator") {
        hygiene_pen += 60;
    } else if name.starts_with("__") {
        hygiene_pen += 50;
    }
    if flags.contains(SymbolFlags::DELETED) {
        hygiene_pen += 120;
    }

    let file_pen: u16 = if same_file { 0 } else { 4 };
    kind_pen + access_pen + hygiene_pen + file_pen
}

impl Query<'_> {
    /// Completion candidates for the cursor at `offset`. Returns symbols and
    /// whether the list was truncated.
    pub fn completions(&self, path: &str, text: &str, offset: u32, limit: usize) -> (Vec<SymbolId>, bool) {
        let (ranked, truncated) = self.completions_ranked(path, text, offset, limit);
        (ranked.into_iter().map(|(id, _)| id).collect(), truncated)
    }

    /// Ranked completion candidates `(symbol, tier)` for the cursor at `offset`,
    /// where `1` = direct members / innermost scope, `2` = inherited bases /
    /// outer scopes, and `3` = global & namespace symbols / unknown-receiver fallback.
    /// Returns whether the list is incomplete (including empty unqualified prefix).
    pub fn completions_ranked(&self, path: &str, text: &str, offset: u32, limit: usize) -> (Vec<(SymbolId, u8)>, bool) {
        let (scored, truncated) = self.completions_scored(path, text, offset, limit);
        (scored.into_iter().map(|c| (c.id, c.tier)).collect(), truncated)
    }

    /// Semantically scored completion candidates sorted by `(tier, depth, score, name)`.
    pub fn completions_scored(
        &self,
        path: &str,
        text: &str,
        offset: u32,
        limit: usize,
    ) -> (Vec<CompletionCandidate>, bool) {
        let b = text.as_bytes();
        let off = (offset as usize).min(b.len());
        let mut ps = off;
        while ps > 0 && is_ident_byte(b[ps - 1]) {
            ps -= 1;
        }
        let prefix = &text[ps..off];
        let mut k = ps;
        while k > 0 && b[k - 1].is_ascii_whitespace() {
            k -= 1;
        }
        let fi = self.idx.file_index(path);
        let cur_syms: Option<(u32, u32)> = fi.map(|i| self.idx.files[i].syms);
        let is_same_file = |id: SymbolId| cur_syms.is_some_and(|(lo, hi)| id.index() >= lo as usize && id.index() < hi as usize);
        let scopes = self.scopes_at(fi, offset);
        let gather_cap = limit.saturating_mul(6).max(limit);
        let mut out: Vec<CompletionCandidate> = Vec::new();
        let mut truncated = false;
        let db = &self.idx.db;

        let push_children = |out: &mut Vec<CompletionCandidate>,
                             owner: SymbolId,
                             tier: u8,
                             depth: u8,
                             is_member_access: bool,
                             allow_subseq: bool,
                             truncated: &mut bool| {
            for &m in db.children(owner) {
                let sym = db.symbol(m);
                if is_member_access
                    && (matches!(sym.kind, SymbolKind::Constructor | SymbolKind::Destructor)
                        || sym.flags.contains(SymbolFlags::DELETED))
                {
                    continue;
                }
                let name = db.name(m);
                let Some(match_pen) = prefix_match_penalty(name, prefix, allow_subseq) else {
                    continue;
                };
                if out.len() >= gather_cap {
                    *truncated = true;
                    return;
                }
                let same_file = is_same_file(m);
                let score = match_pen
                    .saturating_add(semantic_penalty(sym.kind, sym.access, sym.flags, name, is_member_access, same_file));
                out.push(CompletionCandidate { id: m, tier, depth, score });
            }
        };

        let push_bases = |out: &mut Vec<CompletionCandidate>,
                          owner: SymbolId,
                          tier: u8,
                          base_depth_start: u8,
                          is_member_access: bool,
                          allow_subseq: bool,
                          truncated: &mut bool| {
            if !db.symbol(owner).kind.is_record() {
                return;
            }
            let mut seen: FxHashSet<SymbolId> = FxHashSet::default();
            seen.insert(owner);
            let mut queue: VecDeque<(SymbolId, u8)> = VecDeque::new();
            for &base in self.idx.hier.bases(owner) {
                if seen.insert(base) {
                    queue.push_back((base, base_depth_start));
                }
            }
            while let Some((base, d)) = queue.pop_front() {
                push_children(out, base, tier, d, is_member_access, allow_subseq, truncated);
                if *truncated {
                    return;
                }
                let next_d = d.saturating_add(1).min(30);
                for &parent_base in self.idx.hier.bases(base) {
                    if seen.insert(parent_base) {
                        queue.push_back((parent_base, next_d));
                    }
                }
            }
        };

        if k >= 2 && &b[k - 2..k] == b"::" {
            let mut qual: Vec<&str> = Vec::new();
            let mut e = k - 2;
            loop {
                while e > 0 && b[e - 1].is_ascii_whitespace() {
                    e -= 1;
                }
                let mut s = e;
                while s > 0 && is_ident_byte(b[s - 1]) {
                    s -= 1;
                }
                if s == e {
                    break;
                }
                qual.push(&text[s..e]);
                if s >= 2 && &b[s - 2..s] == b"::" {
                    e = s - 2;
                } else {
                    break;
                }
            }
            qual.reverse();
            if let Some(&last) = qual.last() {
                let want = qual.join("::");
                let mut buf = String::new();
                let mut matched = Vec::new();
                for &c in db.lookup(last) {
                    let c = self.idx.hier.canonical(c);
                    if !db.symbol(c).kind.is_scope() || !self.function_local_visible(c, fi, offset) {
                        continue;
                    }
                    buf.clear();
                    db.write_qualified_name(c, &mut buf);
                    if buf == want || buf.strip_suffix(want.as_str()).is_some_and(|r| r.ends_with("::")) {
                        matched.push(c);
                    }
                }
                for &c in &matched {
                    push_children(&mut out, c, 1, 0, false, true, &mut truncated);
                }
                for &c in &matched {
                    push_bases(&mut out, c, 2, 1, false, true, &mut truncated);
                }
            }
        } else if k >= 1 && (b[k - 1] == b'.' || (k >= 2 && &b[k - 2..k] == b"->")) {
            let recv_end = if b[k - 1] == b'.' { k - 1 } else { k - 2 };
            let types = self.receiver_types(path, text, recv_end as u32, &scopes);
            for &t in &types {
                push_children(&mut out, t, 1, 0, true, true, &mut truncated);
            }
            for &t in &types {
                push_bases(&mut out, t, 2, 1, true, true, &mut truncated);
            }
        } else {
            if let Some((&inner, outer)) = scopes.split_first() {
                let allow_scope = |s: SymbolId| !prefix.is_empty() || db.symbol(s).kind != SymbolKind::Namespace;
                if allow_scope(inner) {
                    push_children(&mut out, inner, 1, 0, false, true, &mut truncated);
                    push_bases(&mut out, inner, 2, 1, false, true, &mut truncated);
                }
                for (oi, &s) in outer.iter().enumerate() {
                    if !allow_scope(s) {
                        continue;
                    }
                    let sd = (oi as u8).saturating_add(1).min(30);
                    push_children(&mut out, s, 2, sd, false, true, &mut truncated);
                    push_bases(&mut out, s, 2, sd.saturating_add(1).min(30), false, true, &mut truncated);
                }
            }
            if prefix.is_empty() {
                truncated = true;
            } else {
                'outer: for (n, s) in db.names.iter() {
                    let Some(match_pen) = prefix_match_penalty(s, prefix, false) else {
                        continue;
                    };
                    for &m in db.lookup_id(n) {
                        let sym = db.symbol(m);
                        if matches!(sym.kind, SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Destructor) {
                            continue;
                        }
                        let canon = self.idx.hier.canonical(m);
                        if db.symbol(canon).parent.is_none_or(|p| db.symbol(p).kind == SymbolKind::Namespace) {
                            if out.len() >= gather_cap {
                                truncated = true;
                                break 'outer;
                            }
                            let same_file = is_same_file(m);
                            let score = match_pen
                                .saturating_add(semantic_penalty(sym.kind, sym.access, sym.flags, s, false, same_file));
                            out.push(CompletionCandidate { id: m, tier: 3, depth: 0, score });
                        }
                    }
                }
            }
        }
        // Keep best `(tier, depth, score)` per SymbolId, then sort semantically (not by SymbolId).
        out.sort_unstable_by_key(|c| (c.id, c.tier, c.depth, c.score));
        out.dedup_by_key(|c| c.id);
        out.sort_unstable_by(|a, b| {
            (a.tier, a.depth, a.score)
                .cmp(&(b.tier, b.depth, b.score))
                .then_with(|| {
                    let na = db.name(a.id);
                    let nb = db.name(b.id);
                    na.bytes()
                        .map(|c| c.to_ascii_lowercase())
                        .cmp(nb.bytes().map(|c| c.to_ascii_lowercase()))
                        .then_with(|| na.cmp(nb))
                })
        });
        if out.len() > limit {
            out.truncate(limit);
            truncated = true;
        }
        (out, truncated)
    }

    /// One-line declaration text for each symbol (`virtual Foo* get() const`,
    /// `int count`), for completion detail. Files are read once per call.
    pub fn summaries(&self, ids: &[SymbolId]) -> Vec<Option<String>> {
        let db = &self.idx.db;
        let mut files: FxHashMap<&str, Option<Text>> = FxHashMap::default();
        ids.iter()
            .map(|&id| {
                let s = db.symbol(id);
                let path = db.files.path(s.file);
                let text = files.entry(path).or_insert_with(|| self.texts.text(path));
                let all = text.as_ref()?.as_str();
                if s.kind == SymbolKind::Macro {
                    let line = all.get(s.name_offset as usize..)?.lines().next()?;
                    return Some(truncate(&format!("#define {}", line.trim())));
                }
                let src = all.get(s.extent_start as usize..s.extent_end as usize)?;
                summarize(src, s.kind)
            })
            .collect()
    }
}

const SUMMARY_MAX: usize = 120;

/// The declaration head of `src`: up to the body, initializer or base list.
fn summarize(src: &str, kind: SymbolKind) -> Option<String> {
    let toks = sig_tokens(src);
    let is_fn = matches!(kind, SymbolKind::Function | SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Destructor);
    let mut depth = 0i32;
    let mut end = toks.len();
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket => depth += 1,
            TokenKind::RParen | TokenKind::RBracket => depth -= 1,
            TokenKind::Semi | TokenKind::LBrace if depth <= 0 => end = i,
            TokenKind::Colon | TokenKind::Eq if depth <= 0 && !(is_fn && t.kind == TokenKind::Eq) => end = i,
            _ => continue,
        }
        if end == i {
            break;
        }
    }
    let (first, last) = (toks.first()?, toks.get(end.checked_sub(1)?)?);
    let head = src.get(first.start as usize..last.end() as usize)?;
    let mut out = String::with_capacity(head.len().min(SUMMARY_MAX + 4));
    for w in head.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    Some(truncate(&out))
}

fn truncate(s: &str) -> String {
    match s.char_indices().nth(SUMMARY_MAX) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}
