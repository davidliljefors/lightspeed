//! `textDocument/signatureHelp`: the overloads of the call being typed, best
//! match first. With nothing typed the shortest overload leads; every
//! completed argument whose type is known then pulls matching overloads up.

use super::{Cx, Ty, declared_type_tail, matching_back, matching_fwd, split_call_args, top_level};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::query::{Query, sig_tokens};
use crate::symbols::{SymbolDb, SymbolFlags, SymbolId, SymbolKind};

/// One overload: the text shown and the byte-free (UTF-16) range of each parameter in it.
pub struct SigInfo {
    pub label: String,
    pub params: Vec<(u32, u32)>,
    pub doc: Option<String>,
    pub variadic: bool,
}

pub struct SigHelp {
    /// Best match first, at most the requested number.
    pub signatures: Vec<SigInfo>,
    pub active_signature: usize,
    pub active_param: usize,
    /// Overloads that did not fit in `signatures`.
    pub more: usize,
}

struct Overload {
    id: SymbolId,
    /// Other symbols (e.g. header declaration + `.cpp` definition) that deduplicated into this label.
    alts: Vec<SymbolId>,
    info: SigInfo,
    tys: Vec<Option<Ty>>,
}

const MAX_CANDIDATES: usize = 128;

/// If `toks[i]` (`<`) opens a template argument list inside a call argument, returns the
/// index of its matching `>`. Comparisons (`a < b, c`) return `None`.
fn template_angle_end(toks: &[Token], head: &str, i: usize, open: usize, db: &SymbolDb) -> Option<usize> {
    if i <= open + 1 {
        return None;
    }
    let prev = &toks[i - 1];
    if prev.kind != K::Ident {
        return None;
    }
    let prev_text = prev.text(head);
    let is_cast = matches!(prev_text, "static_cast" | "dynamic_cast" | "reinterpret_cast" | "const_cast" | "bit_cast");
    if prev.keyword != Keyword::None && !is_cast {
        return None;
    }
    let (mut angle, mut inner_nest) = (0i32, 0i32);
    let mut close = None;
    for (j, t) in toks.iter().enumerate().skip(i) {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => inner_nest += 1,
            K::RParen | K::RBracket | K::RBrace => {
                if inner_nest == 0 {
                    return None;
                }
                inner_nest -= 1;
            }
            K::Lt if inner_nest == 0 => angle += 1,
            K::Gt if inner_nest == 0 => {
                // `>=` lexes as `K::Gt` followed immediately by `K::Eq` with no space.
                if toks.get(j + 1).is_some_and(|n| n.kind == K::Eq && !n.space_before()) {
                    return None;
                }
                angle -= 1;
                if angle == 0 {
                    close = Some(j);
                    break;
                }
            }
            K::Semi | K::Eq | K::EqEq | K::NotEq | K::Le | K::PipePipe | K::AmpAmp | K::Question if inner_nest == 0 => {
                return None;
            }
            _ => {}
        }
    }
    let close = close?;
    if let Some(after) = toks.get(close + 1)
        && (matches!(after.kind, K::Number | K::String | K::Char | K::Eq)
            || (after.kind == K::Ident && after.keyword == Keyword::None))
    {
        return None;
    }
    let known_tmpl = is_cast
        || db.lookup(prev_text).iter().any(|&s| db.symbol(s).flags.contains(SymbolFlags::TEMPLATE));
    let fallback_tmpl = match toks.get(close + 1) {
        Some(t) if matches!(t.kind, K::LBrace | K::ColonColon) => true,
        Some(t) if t.kind == K::LParen => !(toks[i].space_before() && t.space_before()),
        _ => false,
    };
    (known_tmpl || fallback_tmpl).then_some(close)
}

/// First token index of a possibly qualified name (`[::]A[<...>][::B[<...>]]::name`) ending at `i`.
fn qual_start(toks: &[Token], mut i: usize) -> usize {
    while i >= 2 && toks[i - 1].kind == K::ColonColon {
        let mut prev = i - 1;
        if prev > 0 && toks[prev - 1].kind == K::Gt {
            let Some(lt) = matching_back(toks, prev - 1) else { break };
            prev = lt;
        }
        if prev > 0 && toks[prev - 1].kind == K::Ident {
            i = prev - 1;
        } else {
            break;
        }
    }
    if i > 0 && toks[i - 1].kind == K::ColonColon {
        i -= 1;
    }
    i
}

/// Skips backward past any sequence of `[[...]]` attributes, `ident(...)` specifiers
/// (`alignas(16)`, `__declspec(dllexport)`), and export macros (`MY_API`).
fn skip_decl_attrs_back(toks: &[Token], mut k: usize) -> usize {
    loop {
        if k > 0 && toks[k - 1].kind == K::RBracket {
            let Some(lb) = matching_back(toks, k - 1) else { break };
            k = lb;
        } else if k > 0 && toks[k - 1].kind == K::RParen {
            let Some(lp) = matching_back(toks, k - 1) else { break };
            if lp > 0 && toks[lp - 1].kind == K::Ident {
                k = lp - 1;
            } else {
                break;
            }
        } else if k > 0 && toks[k - 1].kind == K::Ident && toks[k - 1].keyword == Keyword::None {
            k -= 1;
        } else {
            break;
        }
    }
    k
}

/// Whether `toks[colon_idx]` (`:`) introduces a class/struct/union/enum base or underlying-type list
/// (as opposed to a constructor member-init list, access specifier `public:`, `case`, label, or ternary).
fn is_type_header_colon(toks: &[Token], colon_idx: usize) -> bool {
    let mut k = colon_idx;
    if k > 0 && toks[k - 1].keyword == Keyword::Final {
        k -= 1;
    }
    if k > 0 && toks[k - 1].kind == K::Gt {
        let Some(lt) = matching_back(toks, k - 1) else { return false };
        k = lt;
    }
    if k == 0 || toks[k - 1].kind != K::Ident {
        return false;
    }
    k = skip_decl_attrs_back(toks, qual_start(toks, k - 1));
    k > 0 && matches!(toks[k - 1].keyword, Keyword::Class | Keyword::Struct | Keyword::Union | Keyword::Enum)
}

/// Returns `true` when tokens before `qstart` show that `{` opens a type/namespace/function/base
/// block rather than a constructor brace-init expression.
fn is_disallowed_brace_prefix(toks: &[Token], qstart: usize) -> bool {
    if qstart == 0 {
        return false;
    }
    let prev = &toks[qstart - 1];
    if matches!(
        prev.keyword,
        Keyword::Public | Keyword::Private | Keyword::Protected | Keyword::Virtual | Keyword::Requires
    ) {
        return true;
    }
    let mut arrow_k = qstart;
    while arrow_k > 0 && matches!(toks[arrow_k - 1].keyword, Keyword::Const | Keyword::Volatile | Keyword::Typename) {
        arrow_k -= 1;
    }
    if arrow_k > 0 && toks[arrow_k - 1].kind == K::Arrow {
        return true;
    }
    if prev.kind == K::Colon {
        return is_type_header_colon(toks, qstart - 1);
    }
    if prev.kind == K::Comma {
        // Reject secondary bases in `struct Sub : Base1, Base2 {`, while allowing `Sub() : a(1), Base{...}` and `foo(1, Widget{...})`.
        let mut k = qstart - 1;
        while k > 0 {
            match toks[k - 1].kind {
                K::RParen | K::RBracket | K::RBrace | K::Gt => {
                    let Some(open) = matching_back(toks, k - 1) else { break };
                    k = open;
                }
                K::Colon => return is_type_header_colon(toks, k - 1),
                K::Ident | K::ColonColon | K::Comma => k -= 1,
                K::Keyword
                    if matches!(
                        toks[k - 1].keyword,
                        Keyword::Public | Keyword::Private | Keyword::Protected | Keyword::Virtual
                    ) =>
                {
                    k -= 1;
                }
                _ => break,
            }
        }
    }
    // Reject `struct [attrs/macros] Widget {`, `namespace [attrs] N {`, etc.
    let attr_k = skip_decl_attrs_back(toks, qstart);
    attr_k > 0
        && matches!(
            toks[attr_k - 1].keyword,
            Keyword::Class | Keyword::Struct | Keyword::Union | Keyword::Enum | Keyword::Namespace
        )
}

impl Query<'_> {
    pub fn signature_help(&self, path: &str, text: &str, offset: u32, max: usize) -> Option<SigHelp> {
        self.signature_help_with(path, text, offset, max, None)
    }

    pub fn signature_help_with(&self, path: &str, text: &str, offset: u32, max: usize, prev_label: Option<&str>) -> Option<SigHelp> {
        let head = text.get(..(offset as usize).min(text.len()))?;
        let toks = sig_tokens(head);

        let mut depth = 0i32;
        let mut open = None;
        let mut is_brace = false;
        for i in (0..toks.len()).rev() {
            match toks[i].kind {
                K::RParen | K::RBracket | K::RBrace => depth += 1,
                K::LParen if depth == 0 => {
                    open = Some(i);
                    break;
                }
                K::LBrace if depth == 0 => {
                    open = Some(i);
                    is_brace = true;
                    break;
                }
                K::LParen | K::LBracket | K::LBrace if depth > 0 => depth -= 1,
                K::LBracket if depth == 0 => return None,
                K::Semi if depth == 0 => return None,
                _ => {}
            }
        }
        let open = open?;
        let mut name_end = open;
        if name_end > 0 && toks[name_end - 1].kind == K::Gt {
            name_end = matching_back(&toks, name_end - 1)?;
        }
        let name_idx = name_end.checked_sub(1)?;
        let nt = &toks[name_idx];
        if nt.kind != K::Ident || nt.keyword == Keyword::Reserved {
            return None;
        }
        if is_brace && nt.keyword != Keyword::None {
            return None;
        }

        let db = &self.idx.db;

        // Completed arguments and the position of the one being typed.
        // Bracket nesting is tracked separately from `<` / `>` so comparisons (`a < b, c` / `a > b`)
        // never corrupt `active`, while verified template arg lists (`Pair<int, int>{1, 2}, x`) stay grouped.
        let (mut nest, mut start) = (0i32, open + 1);
        let mut done: Vec<(usize, usize)> = Vec::new();
        let mut i = open + 1;
        while i < toks.len() {
            match toks[i].kind {
                K::LParen | K::LBracket | K::LBrace => nest += 1,
                K::RParen | K::RBracket | K::RBrace => nest = (nest - 1).max(0),
                K::Lt if nest == 0 => {
                    if let Some(close) = template_angle_end(&toks, head, i, open, db) {
                        i = close;
                    }
                }
                K::Comma if nest == 0 => {
                    done.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        let active = done.len();

        let mut cands: Vec<SymbolId> = Vec::new();
        let mut scope_offset = nt.start;
        if is_brace {
            let qstart = qual_start(&toks, name_idx);
            if is_disallowed_brace_prefix(&toks, qstart) {
                return None;
            }
            let type_ok = |k: SymbolKind| k.is_record() || k == SymbolKind::TypeAlias;
            let mut records = Vec::new();
            // Variable declaration with brace-init (`Widget state{1, 2}`, `ns::Box<int> b{1, 2}`):
            // probe the leading type BEFORE `name_idx` so a variable name that happens to match an
            // unrelated `struct state` still resolves `Widget`'s constructors.
            if qstart == name_idx && name_idx > 0 {
                let mut ty_end = name_idx;
                if toks[ty_end - 1].kind == K::Gt {
                    ty_end = matching_back(&toks, ty_end - 1).unwrap_or(0);
                }
                if let Some(ty_idx) = ty_end.checked_sub(1)
                    && toks[ty_idx].kind == K::Ident
                    && toks[ty_idx].keyword == Keyword::None
                {
                    let ty_qstart = qual_start(&toks, ty_idx);
                    if !is_disallowed_brace_prefix(&toks, ty_qstart) {
                        records = self.resolve_records(self.definition_of_kind(&toks, path, head, ty_idx, &type_ok));
                        if !records.is_empty() {
                            scope_offset = toks[ty_idx].start;
                        }
                    }
                }
            }
            if records.is_empty() {
                records = self.resolve_records(self.definition_of_kind(&toks, path, head, name_idx, &type_ok));
            }
            for r in records {
                cands.extend(
                    db.children(r)
                        .iter()
                        .copied()
                        .filter(|&c| db.symbol(c).kind == SymbolKind::Constructor && !db.symbol(c).flags.contains(SymbolFlags::DELETED)),
                );
            }
        } else {
            let found = self.definition_in(&toks, path, head, name_idx);
            let name = nt.text(head);
            let overloadable = |c: SymbolId| {
                let s = db.symbol(c);
                matches!(s.kind, SymbolKind::Function | SymbolKind::Method) && !s.flags.contains(SymbolFlags::DELETED)
            };
            for &f in &found {
                let s = db.symbol(f);
                if s.kind.is_record() {
                    cands.extend(db.children(f).iter().copied().filter(|&c| db.symbol(c).kind == SymbolKind::Constructor && !db.symbol(c).flags.contains(SymbolFlags::DELETED)));
                } else if overloadable(f) || s.kind == SymbolKind::Constructor {
                    match s.parent {
                        Some(p) => cands.extend(db.children(p).iter().copied().filter(|&c| db.symbol(c).kind == s.kind && db.name(c) == name && !db.symbol(c).flags.contains(SymbolFlags::DELETED))),
                        None => cands.extend(db.lookup(name).iter().copied().filter(|&c| overloadable(c) && db.symbol(c).parent.is_none())),
                    }
                }
            }
        }
        cands.sort_unstable();
        cands.dedup();
        cands.truncate(MAX_CANDIDATES);
        if cands.is_empty() {
            return None;
        }

        let scopes = self.scopes_at(self.idx.file_index(path), scope_offset);
        let cx = Cx { path, text, scopes: &scopes, offset: scope_offset };
        let typed: Vec<Option<Ty>> = done.iter().map(|&(a, b)| if a < b { self.expr_ty(&cx, &toks[..a], &toks[a..b], 1) } else { None }).collect();

        let mut overloads: Vec<Overload> = Vec::new();
        for c in cands {
            let Some(o) = self.describe(&cx, c) else { continue };
            if let Some(existing) = overloads.iter_mut().find(|x| x.info.label == o.info.label) {
                existing.alts.push(o.id);
            } else {
                overloads.push(o);
            }
        }
        if overloads.is_empty() {
            return None;
        }
        let accepts = |o: &Overload| {
            let n = o.info.params.len();
            (active == 0 && n == 0) || o.info.variadic || active < n
        };
        let rank = |o: &Overload| {
            let n = o.info.params.len();
            let score: i32 = typed.iter().zip(&o.tys).filter_map(|(a, p)| Some(self.arg_fit(&cx, a.as_ref()?, p.as_ref()?, true))).sum();
            (std::cmp::Reverse(accepts(o)), std::cmp::Reverse(score), n, o.id)
        };
        overloads.sort_by_cached_key(rank);

        let cap = max.max(1);
        let mut active_signature = 0usize;
        if let Some(lbl) = prev_label
            && let Some(mut pos) = overloads.iter().position(|o| o.info.label == lbl && accepts(o))
        {
            if pos >= cap {
                overloads.swap(pos, cap - 1);
                pos = cap - 1;
            }
            active_signature = pos;
        }

        let more = overloads.len().saturating_sub(cap);
        overloads.truncate(cap);

        let doc_of = |id: SymbolId| -> Option<String> {
            let s = db.symbol(id);
            self.source_of(&cx, s, |src| crate::query::hover::doc_comment(src, s.extent_start as usize))
                .or_else(|| {
                    let canon = self.idx.hier.canonical(id);
                    (canon != id)
                        .then(|| {
                            let cs = db.symbol(canon);
                            self.source_of(&cx, cs, |src| crate::query::hover::doc_comment(src, cs.extent_start as usize))
                        })
                        .flatten()
                })
        };
        for o in &mut overloads {
            o.info.doc = doc_of(o.id).or_else(|| o.alts.iter().copied().find_map(&doc_of));
        }

        Some(SigHelp {
            signatures: overloads.into_iter().map(|o| o.info).collect(),
            active_signature,
            active_param: active,
            more,
        })
    }

    fn describe(&self, cx: &Cx, c: SymbolId) -> Option<Overload> {
        let db = &self.idx.db;
        let s = db.symbol(c);
        let name = db.name(c);
        self.source_of(cx, s, |src| {
            let from = s.name_offset as usize;
            let head = src.get(from..(from + 2000).min(s.extent_end as usize).min(src.len()))?;
            let toks = sig_tokens(head);
            let open = toks.iter().position(|t| t.kind == K::LParen)?;
            let close = matching_fwd(&toks, open)?;
            let inner = &toks[open + 1..close];
            let mut label = format!("{name}(");
            let (mut params, mut tys) = (Vec::new(), Vec::new());
            let mut variadic = false;
            if !(inner.is_empty() || (inner.len() == 1 && inner[0].text(head) == "void")) {
                for (i, p) in split_call_args(inner).into_iter().enumerate() {
                    if i > 0 {
                        label.push_str(", ");
                    }
                    let (a, b) = (p.first()?.start as usize, p.last()?.end() as usize);
                    let text = head[a..b].split_whitespace().collect::<Vec<_>>().join(" ");
                    let from = label.encode_utf16().count() as u32;
                    label.push_str(&text);
                    params.push((from, from + text.encode_utf16().count() as u32));
                    variadic |= top_level(p, K::Ellipsis).is_some();
                    let mut ty = &p[..top_level(p, K::Eq).unwrap_or(p.len())];
                    let named = |t: &Token| matches!(t.kind, K::Ident | K::Gt | K::Star | K::Amp | K::AmpAmp);
                    if ty.len() >= 2 && ty[ty.len() - 1].kind == K::Ident && named(&ty[ty.len() - 2]) {
                        ty = &ty[..ty.len() - 1];
                    }
                    tys.push(declared_type_tail(ty, head));
                }
            }
            label.push(')');
            Some(Overload { id: c, alts: Vec::new(), info: SigInfo { label, params, doc: None, variadic }, tys })
        })
    }
}
