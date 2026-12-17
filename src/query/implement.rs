//! Out-of-line definitions for declarations that have none: where they go, and what they say.

use std::collections::BTreeMap;

use super::{Query, sig_tokens};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// Text to insert at `offset` of the indexed file `file`.
pub struct Insertion {
    pub file: usize,
    pub offset: u32,
    pub text: String,
}

/// Text in `[start, end)` of the indexed file `file`, replaced by `text`.
pub struct Replacement {
    pub file: usize,
    pub start: u32,
    pub end: u32,
    pub text: String,
}

/// Where the editor should move the caret after applying an `Implementation`,
/// expressed as a UTF-8 byte offset inside a specific edit's `newText`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditFocus {
    pub file: usize,
    /// Index into the file's edit list (inserts for that file come before replaces).
    pub edit_index: usize,
    pub utf8_offset: u32,
}

pub struct Implementation {
    pub title: String,
    pub inserts: Vec<Insertion>,
    pub replaces: Vec<Replacement>,
    pub focus: Option<EditFocus>,
}

pub(super) fn first_non_ws(s: &str) -> u32 {
    s.bytes().position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')).unwrap_or(0) as u32
}

/// Where a new definition goes relative to existing text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Anchor {
    /// Right after the `}` (or `;`) that ends the previous definition.
    After(u32),
    /// At the start of the line the next definition begins on.
    Before(u32),
    /// At the start of a line, after everything: the closing brace of a namespace, or the end of the file.
    Tail(u32),
}

pub(super) struct Planned {
    file: usize,
    anchor: Anchor,
    order: u32,
    text: String,
}

pub(super) fn is_header(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "h" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp" | "cuh")
}

pub(super) fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

pub(super) fn dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

pub(super) fn line_start(text: &str, off: u32) -> u32 {
    text[..off as usize].rfind('\n').map_or(0, |i| i as u32 + 1)
}

pub(super) fn matching(toks: &[Token], open: usize) -> Option<usize> {
    let (mut paren, mut brack, mut brace) = (0i32, 0i32, 0i32);
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            K::LParen => paren += 1,
            K::RParen => paren -= 1,
            K::LBracket => brack += 1,
            K::RBracket => brack -= 1,
            K::LBrace => brace += 1,
            K::RBrace => brace -= 1,
            _ => {}
        }
        if paren == 0 && brack == 0 && brace == 0 {
            return Some(i);
        }
    }
    None
}

/// Token range `[template, >]` of each `template <...>` header directly before `toks[i]`, outermost first.
pub(super) fn template_headers(toks: &[Token], text: &str, mut i: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    while i > 0 && toks[i - 1].kind == K::Gt {
        let close = i - 1;
        let mut depth = 0i32;
        let mut nest = 0i32;
        let mut j = close;
        let open = loop {
            match toks[j].kind {
                K::RParen | K::RBracket | K::RBrace => nest += 1,
                K::LParen | K::LBracket | K::LBrace => nest -= 1,
                K::Gt if nest == 0 => depth += 1,
                K::Lt if nest == 0 => {
                    // A `<` that is not the header's own opening one, with nothing closing it, is a comparison.
                    if depth == 1 && !(j > 0 && toks[j - 1].text(text) == "template") {
                        if j == 0 {
                            break None;
                        }
                        j -= 1;
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break Some(j);
                    }
                }
                _ => {}
            }
            if j == 0 {
                break None;
            }
            j -= 1;
        };
        match open {
            Some(o) if o > 0 && toks[o - 1].text(text) == "template" => {
                out.push((o - 1, close));
                i = o - 1;
            }
            _ => break,
        }
    }
    out.reverse();
    out
}

/// Joins source tokens, keeping a space wherever the source had one.
pub(super) struct Emitter<'a> {
    text: &'a str,
    pub(super) out: String,
    last_end: Option<u32>,
}

impl<'a> Emitter<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self { text, out: String::new(), last_end: None }
    }

    pub(super) fn tok(&mut self, t: &Token) {
        self.tok_as(t, t.text(self.text));
    }

    /// Like [`Self::tok`], writing `s` in place of the token's own text.
    pub(super) fn tok_as(&mut self, t: &Token, s: &str) {
        if self.last_end.is_some_and(|e| e != t.start) {
            self.out.push(' ');
        }
        self.out.push_str(s);
        self.last_end = Some(t.end());
    }

    /// Pretends the source had nothing between the last emitted token and 	oks[next].
    pub(super) fn rejoin(&mut self, next: &Token) {
        self.last_end = Some(next.start);
    }

    /// Literal text glued directly in front of the next token (`Class::`), after a space if one is due.
    fn glue(&mut self, s: &str, next: &Token) {
        if !self.out.is_empty() && self.last_end != Some(next.start) {
            self.out.push(' ');
        }
        self.out.push_str(s);
        self.last_end = Some(next.start);
    }
}

/// `toks[i]` is a `<` that opens template arguments: it follows a name and a `>` closes it before `limit`, outside
/// any parenthesis, bracket or brace opened after it. Otherwise it is a comparison.
pub(super) fn opens_angle(toks: &[Token], i: usize, limit: usize) -> bool {
    if i == 0 || toks[i - 1].kind != K::Ident {
        return false;
    }
    let (mut angle, mut nest) = (1i32, 0i32);
    for t in &toks[i + 1..limit.min(toks.len())] {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => nest += 1,
            K::RParen | K::RBracket | K::RBrace => {
                nest -= 1;
                if nest < 0 {
                    return false;
                }
            }
            K::Semi => return false,
            K::Eq | K::EqEq | K::PipePipe | K::Question if nest == 0 => return false,
            K::Lt if nest == 0 => angle += 1,
            K::Gt if nest == 0 => {
                angle -= 1;
                if angle == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Index of the token that ends the default value starting at `toks[eq]`: a top-level `,` or the closer.
fn default_end(toks: &[Token], eq: usize, limit: usize, closer: K) -> usize {
    let (mut depth, mut angle) = (0i32, 0i32);
    for j in eq + 1..limit {
        match toks[j].kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace => {
                if depth == 0 && closer != K::Gt {
                    return j;
                }
                depth -= 1;
            }
            K::Lt if depth == 0 && opens_angle(toks, j, limit) => angle += 1,
            K::Gt if depth == 0 => {
                if angle > 0 {
                    angle -= 1;
                } else if closer == K::Gt {
                    return j;
                }
            }
            K::Comma if depth == 0 && angle == 0 => return j,
            _ => {}
        }
    }
    limit
}

/// The `template <...>` header covering `toks[a..=b]` without default arguments, and the argument list that
/// names its parameters (`<T, N, Ts...>`).
fn template_header(toks: &[Token], text: &str, (a, b): (usize, usize)) -> (String, String) {
    let mut e = Emitter::new(text);
    let mut names: Vec<String> = Vec::new();
    let open = (a..=b).find(|&i| toks[i].kind == K::Lt).unwrap_or(a);
    for t in &toks[a..=open] {
        e.tok(t);
    }
    // Names the parameter in `seg` (a synthetic one if it has none, written into the header) for the argument list.
    let flush = |seg: &mut Vec<usize>, names: &mut Vec<String>, e: &mut Emitter| {
        if seg.is_empty() {
            return;
        }
        let first = &toks[seg[0]];
        let type_param = matches!(first.keyword, Keyword::Class | Keyword::Typename);
        let pack = {
            let mut angle = 0i32;
            seg.iter().any(|&i| {
                match toks[i].kind {
                    K::Lt => angle += 1,
                    K::Gt => angle -= 1,
                    _ => {}
                }
                toks[i].kind == K::Ellipsis && angle == 0
            })
        };
        let named = if type_param {
            seg[1..].iter().rev().map(|&i| &toks[i]).find(|t| t.kind == K::Ident && t.keyword == Keyword::None)
        } else {
            let last = &toks[*seg.last().unwrap()];
            let n = seg.len();
            let typed = n > 1 && toks[seg[n - 2]].kind != K::ColonColon && seg[..n - 1].iter().any(|&i| matches!(toks[i].kind, K::Ident | K::Star | K::Amp | K::AmpAmp | K::Gt | K::Ellipsis));
            (last.kind == K::Ident && last.keyword == Keyword::None && typed).then_some(last)
        };
        let name = match named {
            Some(t) => t.text(text).to_string(),
            None => {
                let synthetic = format!("_{}{}", if type_param { "T" } else { "" }, names.len());
                e.out.push(' ');
                e.out.push_str(&synthetic);
                synthetic
            }
        };
        names.push(if pack { format!("{name}...") } else { name });
        seg.clear();
    };
    let (mut seg, mut angle, mut nest, mut i) = (Vec::new(), 0i32, 0i32, open + 1);
    while i < b {
        let t = &toks[i];
        match t.kind {
            K::Eq if angle == 0 && nest == 0 => {
                flush(&mut seg, &mut names, &mut e);
                i = default_end(toks, i, b, K::Gt);
                e.rejoin(&toks[i]);
                continue;
            }
            K::Comma if angle == 0 && nest == 0 => {
                flush(&mut seg, &mut names, &mut e);
                e.tok(t);
            }
            _ => {
                match t.kind {
                    K::LParen | K::LBracket | K::LBrace => nest += 1,
                    K::RParen | K::RBracket | K::RBrace => nest -= 1,
                    K::Lt if nest == 0 => angle += 1,
                    K::Gt if nest == 0 => angle -= 1,
                    _ => {}
                }
                seg.push(i);
                e.tok(t);
            }
        }
        i += 1;
    }
    flush(&mut seg, &mut names, &mut e);
    e.tok(&toks[b]);
    (e.out, format!("<{}>", names.join(", ")))
}
impl Query<'_> {
    /// The declarations to implement for a cursor at `offset`: the method whose name it is on, or every missing
    /// member of the class whose name it is on. `None` when there is nothing to implement.
    pub fn implementation_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let text = self.texts.text(path)?;
        let text_str = text.as_str();
        let on_callable = |id: SymbolId| {
            let s = db.symbol(id);
            if !s.kind.is_callable() || offset < s.extent_start || offset >= s.extent_end {
                return false;
            }
            let (n0, n1) = db.name_range(id);
            super::relocate::offset_on_callable_name(text_str, n0, n1, s.extent_start, offset)
        };
        let on_record = |id: SymbolId| {
            let s = db.symbol(id);
            if !s.kind.is_record() {
                return false;
            }
            let (n0, n1) = db.name_range(id);
            offset >= n0 && offset <= n1
        };
        let smallest_callable = || {
            idx.file_symbols(fi)
                .filter(|&id| on_callable(id))
                .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)
        };
        if let Some(m) = smallest_callable().filter(|&m| self.is_unimplemented(m)) {
            let inserts = self.implement(&[m]);
            let first = inserts.first()?;
            let target = first.file;
            let focus = Some(EditFocus { file: target, edit_index: 0, utf8_offset: first_non_ws(&first.text) });
            let title = format!("Implement '{}' in {}", db.qualified_name(m), idx.files[target].path.rsplit('/').next().unwrap_or(""));
            return Some(Implementation { title, inserts, replaces: Vec::new(), focus });
        }
        if smallest_callable().is_some() {
            return None;
        }
        let class = idx
            .file_symbols(fi)
            .filter(|&id| on_record(id))
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        let missing: Vec<SymbolId> = db.children(class).iter().copied().filter(|&c| db.symbol(c).file == db.symbol(class).file && self.is_unimplemented(c)).collect();
        if missing.is_empty() {
            return None;
        }
        let inserts = self.implement(&missing);
        let first = inserts.first()?;
        let target = first.file;
        let focus = Some(EditFocus { file: target, edit_index: 0, utf8_offset: first_non_ws(&first.text) });
        let fname = idx.files[target].path.rsplit('/').next().unwrap_or("");
        let title = if missing.len() == 1 {
            format!("Implement '{}' in {}", db.qualified_name(missing[0]), fname)
        } else {
            format!("Implement {} missing members of '{}' in {}", missing.len(), db.name(class), fname)
        };
        Some(Implementation { title, inserts, replaces: Vec::new(), focus })
    }

    /// Title of the implementation action at `offset`, without reading or formatting the target file.
    pub fn implementation_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let text = self.texts.text(path)?;
        let text_str = text.as_str();
        let on_callable = |id: SymbolId| {
            let s = db.symbol(id);
            if !s.kind.is_callable() || offset < s.extent_start || offset >= s.extent_end {
                return false;
            }
            let (n0, n1) = db.name_range(id);
            super::relocate::offset_on_callable_name(text_str, n0, n1, s.extent_start, offset)
        };
        let on_record = |id: SymbolId| {
            let s = db.symbol(id);
            if !s.kind.is_record() {
                return false;
            }
            let (n0, n1) = db.name_range(id);
            offset >= n0 && offset <= n1
        };
        if let Some(m) = idx
            .file_symbols(fi)
            .filter(|&id| on_callable(id))
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)
        {
            if !self.is_unimplemented(m) {
                return None;
            }
            let target = self.target_file(m, &self.siblings(m))?;
            return Some(format!("Implement '{}' in {}", db.qualified_name(m), idx.files[target].path.rsplit('/').next().unwrap_or("")));
        }
        let class = idx
            .file_symbols(fi)
            .filter(|&id| on_record(id))
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        let missing: Vec<SymbolId> = db.children(class).iter().copied().filter(|&c| db.symbol(c).file == db.symbol(class).file && self.is_unimplemented(c)).collect();
        if missing.is_empty() {
            return None;
        }
        let target = self.target_file(missing[0], &self.siblings(missing[0]))?;
        let fname = idx.files[target].path.rsplit('/').next().unwrap_or("");
        if missing.len() == 1 {
            Some(format!("Implement '{}' in {}", db.qualified_name(missing[0]), fname))
        } else {
            Some(format!("Implement {} missing members of '{}' in {}", missing.len(), db.name(class), fname))
        }
    }

    /// A function declaration without a body or any definition elsewhere, that belongs in a source file.
    fn is_unimplemented(&self, id: SymbolId) -> bool {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let s = db.symbol(id);
        let skip = SymbolFlags::DEFINITION | SymbolFlags::PURE | SymbolFlags::DELETED | SymbolFlags::DEFAULTED | SymbolFlags::INLINE | SymbolFlags::SCOPED;
        if !s.kind.is_callable() || s.flags.intersects(skip) || hier.canonical(id) != id || db.is_function_local(id) {
            return false;
        }
        match s.parent.map(|p| db.symbol(p).kind) {
            Some(k) if k.is_record() => {
                if !hier.out_of_line_defs(id).is_empty() {
                    return false;
                }
            }
            Some(SymbolKind::Namespace) | None => {
                if s.kind != SymbolKind::Function || !self.linked_functions(id).is_empty() || s.flags.contains(SymbolFlags::TEMPLATE) {
                    return false;
                }
            }
            _ => return false,
        }
        let path = db.file_path(id);
        let header = is_header(path);
        if !header && !s.parent.is_some_and(|p| db.symbol(p).kind.is_record()) {
            return false;
        }
        let Some(text) = self.texts.text(path) else { return false };
        let Some(slice) = text.as_str().get(s.extent_start as usize..s.extent_end as usize) else { return false };
        let toks = sig_tokens(slice);
        let (name0, name1) = db.name_range(id);
        let (Some(rel0), Some(rel1)) = (name0.checked_sub(s.extent_start), name1.checked_sub(s.extent_start)) else { return false };
        let Some(name_tok) = toks.iter().position(|t| t.start == rel0) else { return false };
        let Some(lparen) = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= rel1) else { return false };
        if matching(&toks, lparen).is_none() {
            return false;
        }
        !header || !toks.iter().any(|t| matches!(t.text(slice), "constexpr" | "consteval" | "inline" | "friend"))
    }

    /// Insertions that define each of `ids` (declarations that share an owner), in header order at their sorted places.
    pub fn implement(&self, ids: &[SymbolId]) -> Vec<Insertion> {
        self.emit(ids.iter().filter_map(|&id| self.plan(id, false)).collect())
    }

    /// `planned` definitions as insertions, grouped by anchor.
    pub(super) fn emit(&self, mut planned: Vec<Planned>) -> Vec<Insertion> {
        planned.sort_by_key(|p| (p.file, p.anchor, p.order));
        let mut out: Vec<Insertion> = Vec::new();
        let mut i = 0;
        while i < planned.len() {
            let j = (i..planned.len()).find(|&j| (planned[j].file, planned[j].anchor) != (planned[i].file, planned[i].anchor)).unwrap_or(planned.len());
            let group = &planned[i..j];
            let (file, anchor) = (group[0].file, group[0].anchor);
            let target = self.texts.text(&self.idx.files[file].path);
            let target = target.as_ref().map_or("", |t| t.as_str());
            let defs: Vec<&str> = group.iter().map(|p| p.text.as_str()).collect();
            let (offset, text) = match anchor {
                Anchor::After(o) => (o, defs.iter().map(|d| format!("\n\n{d}")).collect::<String>()),
                Anchor::Before(o) => (o, defs.iter().map(|d| format!("{d}\n\n")).collect::<String>()),
                Anchor::Tail(o) => {
                    let before = &target[..o as usize];
                    let newlines = before.bytes().rev().take_while(|&b| b == b'\n').count();
                    let opens_block = before.trim_end().ends_with('{');
                    let pre = if o == 0 || opens_block { 0 } else { 2usize.saturating_sub(newlines) };
                    (o, format!("{}{}\n", "\n".repeat(pre), defs.join("\n\n")))
                }
            };
            out.push(Insertion { file, offset, text });
            i = j;
        }
        out
    }

    /// Declarations that sit next to `id` in its header: the owner's callable members, in source order.
    pub(super) fn siblings(&self, id: SymbolId) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        let mut v: Vec<SymbolId> = match s.parent {
            Some(p) => db.children(p).to_vec(),
            None => self.idx.file_symbols(self.idx.file_index(db.file_path(id)).unwrap_or(usize::MAX)).filter(|&c| db.symbol(c).parent.is_none()).collect(),
        };
        v.retain(|&c| db.symbol(c).file == s.file && db.symbol(c).kind.is_callable());
        v.sort_by_key(|&c| db.symbol(c).extent_start);
        v
    }

    /// Definitions of the declaration `decl` that live in file `file`.
    fn definitions_in(&self, decl: SymbolId, file: usize) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let defs: Vec<SymbolId> = if db.symbol(decl).parent.is_some_and(|p| db.symbol(p).kind.is_record()) {
            hier.out_of_line_defs(decl).to_vec()
        } else {
            self.linked_functions(decl)
        };
        defs.into_iter().filter(|&d| self.idx.file_index(db.file_path(d)) == Some(file)).collect()
    }

    /// `class` and the records enclosing it, outermost first.
    pub(super) fn record_chain(&self, class: SymbolId) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let mut v: Vec<SymbolId> = std::iter::successors(Some(class), |&c| db.symbol(c).parent.filter(|&p| db.symbol(p).kind.is_record())).collect();
        v.reverse();
        v
    }

    /// Explicit qualifier written before a record's own name (e.g. `Outer` in `struct Outer::Inner { ... }`), if any.
    fn record_header_qualifier(&self, r: SymbolId) -> Option<String> {
        let db = &self.idx.db;
        let s = db.symbol(r);
        let (name0, _) = db.name_range(r);
        let text = self.texts.text(db.file_path(r))?;
        let prefix = text.as_str().get(s.extent_start as usize..name0 as usize)?;
        let toks = sig_tokens(prefix);
        let mut i = toks.len();
        let mut parts: Vec<String> = Vec::new();
        while i >= 2 && toks[i - 1].kind == K::ColonColon {
            i -= 1; // step onto `::`
            let seg_end = toks[i].start as usize;
            if i > 0 && toks[i - 1].kind == K::Gt {
                let mut depth = 1i32;
                i -= 1;
                while i > 0 && depth > 0 {
                    i -= 1;
                    match toks[i].kind {
                        K::Gt => depth += 1,
                        K::Lt => depth -= 1,
                        _ => {}
                    }
                }
                if depth != 0 {
                    break;
                }
            }
            if i > 0 && toks[i - 1].kind == K::Ident {
                i -= 1;
                let seg_start = toks[i].start as usize;
                let seg = prefix[seg_start..seg_end].trim();
                if !seg.is_empty() {
                    parts.push(seg.to_string());
                }
            } else {
                break;
            }
        }
        if parts.is_empty() {
            None
        } else {
            parts.reverse();
            Some(parts.join("::"))
        }
    }

    /// Full qualified name of record `r`, preserving any explicit `Outer::` qualifier from out-of-line
    /// nested class definitions (`class Outer::Inner { ... };`) without duplicating enclosing namespaces.
    pub(super) fn full_record_qname(&self, r: SymbolId) -> String {
        let db = &self.idx.db;
        let name = db.name(r);
        let parent_q = match db.symbol(r).parent {
            Some(p) if db.symbol(p).kind.is_record() => self.full_record_qname(p),
            Some(p) => db.qualified_name(p),
            None => String::new(),
        };
        let Some(hdr_qual) = self.record_header_qualifier(r) else {
            return if parent_q.is_empty() { name.to_string() } else { format!("{parent_q}::{name}") };
        };
        if parent_q.is_empty() {
            format!("{hdr_qual}::{name}")
        } else if parent_q == hdr_qual || parent_q.ends_with(&format!("::{hdr_qual}")) {
            format!("{parent_q}::{name}")
        } else if hdr_qual.starts_with(&format!("{parent_q}::")) {
            format!("{hdr_qual}::{name}")
        } else {
            format!("{parent_q}::{hdr_qual}::{name}")
        }
    }

    /// The source file a new definition of `id` is written in.
    pub(super) fn target_file(&self, id: SymbolId, siblings: &[SymbolId]) -> Option<usize> {
        let (db, idx) = (&self.idx.db, self.idx);
        let s = db.symbol(id);
        let header = idx.file_index(db.file_path(id))?;
        let owner_is_class = s.parent.is_some_and(|p| db.symbol(p).kind.is_record());
        let templated_owner = s.parent.filter(|_| owner_is_class).is_some_and(|p| self.record_chain(p).iter().any(|&r| db.symbol(r).flags.contains(SymbolFlags::TEMPLATE)));
        if owner_is_class && (!is_header(&idx.files[header].path) || idx.files[header].is_tu || templated_owner) {
            return Some(header);
        }
        let mut count: BTreeMap<usize, usize> = BTreeMap::new();
        for &sib in siblings {
            let defs: Vec<SymbolId> = if owner_is_class { self.idx.hier.out_of_line_defs(sib).to_vec() } else { self.linked_functions(sib) };
            for d in defs {
                if let Some(f) = idx.file_index(db.file_path(d)).filter(|&f| f != header) {
                    *count.entry(f).or_default() += 1;
                }
            }
        }
        if let Some((&f, _)) = count.iter().max_by_key(|&(f, n)| (*n, std::cmp::Reverse(*f))) {
            return Some(f);
        }
        let hpath = &idx.files[header].path;
        idx.live_files()
            .filter(|(f, info)| *f != header && info.is_tu && stem(&info.path) == stem(hpath) && !is_header(&info.path))
            .min_by_key(|(_, info)| (dir(&info.path) != dir(hpath), info.path.len()))
            .map(|(f, _)| f)
    }

    /// With `moving`, the definition carries the body written for `id` rather than an empty one.
    pub(super) fn plan(&self, id: SymbolId, moving: bool) -> Option<Planned> {
        let (db, idx) = (&self.idx.db, self.idx);
        let s = *db.symbol(id);
        let siblings = self.siblings(id);
        let target = self.target_file(id, &siblings)?;
        let header = idx.file_index(db.file_path(id))?;
        let target_path = &idx.files[target].path;
        let target_text = self.texts.text(target_path)?;
        let target_text = target_text.as_str();
        let toks = sig_tokens(target_text);

        let pos = siblings.iter().position(|&c| c == id)?;
        let defs_of = |c: SymbolId| -> Vec<SymbolId> { self.definitions_in(c, target) };
        let end_of = |d: SymbolId| db.symbol(d).extent_end;
        let next = siblings[pos + 1..].iter().flat_map(|&c| defs_of(c)).min_by_key(|&d| db.symbol(d).extent_start);
        let nearest_prev = siblings[..pos].iter().rev().find(|&&c| !defs_of(c).is_empty()).and_then(|&c| defs_of(c).into_iter().max_by_key(|&d| end_of(d)));

        let (anchor, neighbour) = if let Some(d) = nearest_prev {
            (Anchor::After(end_of(d)), Some(d))
        } else if let Some(d) = next {
            let first = toks.partition_point(|t| t.start < db.symbol(d).extent_start);
            let begin = template_headers(&toks, target_text, first).first().map_or(db.symbol(d).extent_start, |&(a, _)| toks[a].start);
            let mut at = line_start(target_text, begin);
            while at > 0 {
                let prev_start = line_start(target_text, at - 1);
                let line = target_text[prev_start as usize..at as usize].trim();
                if line.starts_with("//") || line.starts_with("/*") || line.starts_with('*') || line.ends_with("*/") {
                    at = prev_start;
                } else {
                    break;
                }
            }
            (Anchor::Before(at), Some(d))
        } else if target == header {
            let class = db.symbol(*self.record_chain(s.parent?).first()?);
            let mut end = class.extent_end as usize;
            if target_text[end..].trim_start().starts_with(';') {
                end += target_text[end..].find(';')? + 1;
            }
            (Anchor::After(end as u32), None)
        } else {
            let ns = std::iter::successors(s.parent, |&p| db.symbol(p).parent).find(|&p| db.symbol(p).kind == SymbolKind::Namespace).map(|p| db.qualified_name(p));
            let block = ns.and_then(|ns| {
                idx.file_symbols(target)
                    .filter(|&n| db.symbol(n).kind == SymbolKind::Namespace && db.qualified_name(n) == ns)
                    .map(|n| db.symbol(n).extent_end)
                    .max()
                    .and_then(|end| {
                        let at = line_start(target_text, end - 1);
                        target_text[at as usize..end as usize - 1].trim().is_empty().then_some(at)
                    })
            });
            (Anchor::Tail(block.unwrap_or(target_text.len() as u32)), None)
        };

        let offset = match anchor {
            Anchor::After(o) | Anchor::Before(o) | Anchor::Tail(o) => o,
        };
        let allman = neighbour.is_some_and(|d| {
            let body = &target_text[db.symbol(d).extent_start as usize..db.symbol(d).extent_end as usize];
            body.find('{').is_some_and(|b| body[..b].rsplit('\n').next().is_some_and(|l| l.trim().is_empty()) && body[..b].contains('\n'))
        });
        let text = self.definition_text(id, target, offset, allman, moving)?;
        Some(Planned { file: target, anchor, order: s.extent_start, text })
    }

    /// The qualified `Class::member(params) const { }` for `id`, as written inside `target` at `offset`.
    fn definition_text(&self, id: SymbolId, target: usize, offset: u32, allman: bool, moving: bool) -> Option<String> {
        let (db, idx) = (&self.idx.db, self.idx);
        let s = *db.symbol(id);
        let path = db.file_path(id);
        let text = self.texts.text(path)?;
        let text = text.as_str();
        let toks = sig_tokens(text);

        let owner = s.parent;
        let owner_is_class = owner.is_some_and(|p| db.symbol(p).kind.is_record());
        // Namespaces the definition is already written inside need no qualifier.
        let enclosing_ns = idx
            .file_symbols(target)
            .filter(|&n| {
                let ns = db.symbol(n);
                ns.kind == SymbolKind::Namespace && ns.extent_start <= offset && offset <= ns.extent_end
            })
            .map(|n| db.qualified_name(n))
            .max_by_key(|n| n.len())
            .unwrap_or_default();
        let strip = |q: String| -> String {
            if enclosing_ns.is_empty() {
                return q;
            }
            if q == enclosing_ns {
                return String::new();
            }
            match q.strip_prefix(&format!("{enclosing_ns}::")) {
                Some(rest) => rest.to_string(),
                None => q,
            }
        };

        let (mut headers, mut qual, mut class_types): (Vec<String>, String, Vec<(String, String, bool)>) = (Vec::new(), String::new(), Vec::new());
        if let Some(p) = owner.filter(|_| owner_is_class) {
            // The enclosing records, outermost first; each class template among them contributes a header and arguments.
            let records = self.record_chain(p);
            let mut segments: Vec<String> = Vec::new();
            for &r in &records {
                let class = db.symbol(r);
                let mut args = String::new();
                if class.flags.contains(SymbolFlags::TEMPLATE) {
                    let ctext = self.texts.text(db.file_path(r))?;
                    let ctoks = sig_tokens(ctext.as_str());
                    let first = ctoks.partition_point(|t| t.start < class.extent_start);
                    for h in template_headers(&ctoks, ctext.as_str(), first) {
                        let (hdr, a) = template_header(&ctoks, ctext.as_str(), h);
                        headers.push(hdr);
                        args = a;
                    }
                }
                segments.push(format!("{}{args}", db.name(r)));
            }
            if records.len() == 1 || headers.is_empty() {
                qual = format!("{}{}::", strip(self.full_record_qname(p)), segments.last().map_or("", |s| &s[db.name(p).len()..]));
            } else {
                let outer = self.full_record_qname(records[0]);
                let ns = strip(outer.rsplit_once("::").map_or(String::new(), |(ns, _)| ns.to_string()));
                qual = format!("{}{}::", if ns.is_empty() { String::new() } else { format!("{ns}::") }, segments.join("::"));
            }
            let mut prefixes: Vec<String> = Vec::new();
            for k in 0..records.len() {
                prefixes.push(if headers.is_empty() {
                    format!("{}::", strip(self.full_record_qname(records[k])))
                } else {
                    let ns = strip(self.full_record_qname(records[0]).rsplit_once("::").map_or(String::new(), |(ns, _)| ns.to_string()));
                    format!("{}{}::", if ns.is_empty() { String::new() } else { format!("{ns}::") }, segments[..=k].join("::"))
                });
            }
            for (k, &r) in records.iter().enumerate() {
                let dependent = records[..=k].iter().any(|&x| db.symbol(x).flags.contains(SymbolFlags::TEMPLATE));
                for &c in db.children(r).iter().filter(|&&c| db.symbol(c).kind.is_type()) {
                    class_types.push((db.name(c).to_string(), prefixes[k].clone(), dependent));
                }
            }
            // Innermost records shadow outer ones.
            class_types.reverse();
        } else if let Some(p) = owner {
            let q = strip(db.qualified_name(p));
            if !q.is_empty() {
                qual = format!("{q}::");
            }
        }
        let first = toks.partition_point(|t| t.start < s.extent_start);
        let last = toks.partition_point(|t| t.start < s.extent_end);
        let (name0, name1) = db.name_range(id);
        let name_tok = (first..last).find(|&i| toks[i].start == name0)?;
        let lparen = (name_tok..last).find(|&i| toks[i].kind == K::LParen && toks[i].start >= name1)?;
        let rparen = matching(&toks, lparen).filter(|&r| r < last)?;

        for h in template_headers(&toks, text, first) {
            headers.push(template_header(&toks, text, h).0);
        }
        let body = if moving { Some(body_bounds(&toks, text, rparen)?) } else { None };

        let mut e = Emitter::new(text);
        let mut i = first;
        while i < last {
            let t = &toks[i];
            if i < name_tok {
                if t.kind == K::LBracket && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
                    i = (i + 2..last).find(|&j| toks[j].kind == K::RBracket && toks.get(j + 1).is_some_and(|n| n.kind == K::RBracket)).map_or(last, |j| j + 2);
                    continue;
                }
                let word = t.text(text);
                if matches!(word, "virtual" | "static" | "explicit") {
                    i += 1;
                    continue;
                }
                let scoped = i > first && matches!(toks[i - 1].kind, K::ColonColon | K::Dot | K::Arrow);
                if t.kind == K::Ident && !scoped {
                    if let Some((_, prefix, dependent)) = class_types.iter().find(|c| c.0 == word) {
                        let elaborated = i > first && matches!(toks[i - 1].text(text), "struct" | "class" | "union" | "enum");
                        let typename = if *dependent && !elaborated { "typename " } else { "" };
                        e.glue(&format!("{typename}{prefix}"), t);
                    }
                }
                e.tok(t);
            } else if i == name_tok {
                if !qual.is_empty() {
                    e.glue(&qual, t);
                }
                e.tok(t);
            } else if i > lparen && i < rparen {
                if t.kind == K::Eq && depth_one(&toks, lparen, i) {
                    i = default_end(&toks, i, rparen, K::RParen);
                    e.rejoin(&toks[i]);
                    continue;
                }
                e.tok(t);
            } else if i > rparen {
                if body.is_some_and(|(tail, _)| i == tail) {
                    break;
                }
                if t.kind == K::Semi || (t.kind == K::Eq) {
                    break;
                }
                if matches!(t.text(text), "override" | "final") {
                    i += 1;
                    continue;
                }
                e.tok(t);
            } else {
                e.tok(t);
            }
            i += 1;
        }

        let mut out = String::new();
        for h in headers {
            out.push_str(&h);
            out.push('\n');
        }
        out.push_str(&e.out);
        if let Some((tail, end)) = body {
            let indent = &text[line_start(text, s.extent_start) as usize..s.extent_start as usize];
            out.push(' ');
            out.push_str(&reindent(&text[toks[tail].start as usize..toks[end].end() as usize], indent, ""));
            return Some(out);
        }
        out.push_str(if allman { "\n{\n}" } else { " {\n}" });
        Some(out)
    }
}

/// Like [`body_bounds`], also returning the closing `}` of the main body before any `catch` handlers.
pub(super) fn body_bounds_split(toks: &[Token], text: &str, rparen: usize) -> Option<(usize, usize, usize)> {
    let mut j = rparen + 1;
    let mut tail = None;
    while j < toks.len() {
        let t = &toks[j];
        match t.kind {
            K::LParen | K::LBracket => j = matching(toks, j)? + 1,
            K::LBrace => {
                let main_end = matching(toks, j)?;
                let (t0, full_end) = with_handlers(toks, text, tail.unwrap_or(j), main_end)?;
                return Some((t0, main_end, full_end));
            }
            K::Semi | K::Eq => return None,
            K::Ident if t.text(text) == "try" && tail.is_none() => {
                tail = Some(j);
                j += 1;
            }
            _ if t.keyword == Keyword::Requires => return None,
            K::Colon => {
                let mut k = j + 1;
                while k < toks.len() {
                    match toks[k].kind {
                        K::LParen | K::LBracket => k = matching(toks, k)? + 1,
                        K::LBrace if matches!(toks[k - 1].kind, K::Ident | K::Gt) => k = matching(toks, k)? + 1,
                        K::LBrace => {
                            let main_end = matching(toks, k)?;
                            let (t0, full_end) = with_handlers(toks, text, tail.unwrap_or(j), main_end)?;
                            return Some((t0, main_end, full_end));
                        }
                        K::Semi => return None,
                        _ => k += 1,
                    }
                }
                return None;
            }
            _ => j += 1,
        }
    }
    None
}

/// Token indices where the body after the parameter list closed at `toks[rparen]` starts (its `{`, or the `:` of a
/// constructor's initializer list) and of its closing `}`. `None` without a body.
pub(super) fn body_bounds(toks: &[Token], text: &str, rparen: usize) -> Option<(usize, usize)> {
    body_bounds_split(toks, text, rparen).map(|(tail, _, end)| (tail, end))
}

/// The body ending at `toks[end]`, extended over the `catch` handlers of a function-try-block.
fn with_handlers(toks: &[Token], text: &str, tail: usize, mut end: usize) -> Option<(usize, usize)> {
    while toks.get(end + 1).is_some_and(|t| t.text(text) == "catch") {
        let lparen = end + 2;
        if toks.get(lparen)?.kind != K::LParen {
            return None;
        }
        let rparen = matching(toks, lparen)?;
        if toks.get(rparen + 1)?.kind != K::LBrace {
            return None;
        }
        end = matching(toks, rparen + 1)?;
    }
    Some((tail, end))
}

/// `body` with every line after the first moved from indentation `from` to `to`.
pub(super) fn reindent(body: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    for (n, line) in body.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
            if !line.trim().is_empty() {
                out.push_str(to);
            }
        }
        out.push_str(if n > 0 { line.strip_prefix(from).unwrap_or(line.trim_start()) } else { line });
    }
    out
}

/// `toks[i]` sits directly inside the parentheses opened at `toks[open]`.
fn depth_one(toks: &[Token], open: usize, i: usize) -> bool {
    let mut depth = 0i32;
    for t in &toks[open..i] {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            _ => {}
        }
    }
    depth == 1
}
