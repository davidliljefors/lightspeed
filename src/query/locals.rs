//! Parameters and local variables. They are not indexed symbols; instead the
//! enclosing function is re-scanned on demand and names are bound lexically
//! (innermost visible declaration wins), so hover, definition, references and
//! rename on them never leak into same-named symbols elsewhere.

use super::types::matching_fwd;
use super::{Query, ident_at, sig_tokens};
use crate::lexer::{Keyword, Token, TokenFlags, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LocalKind {
    Param,
    Variable,
    TemplateParam,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCompletion {
    pub name: String,
    pub kind: LocalKind,
    pub detail: String,
}

pub struct Local {
    pub kind: LocalKind,
    pub name: String,
    /// Declaration text on one line, e.g. `const std::string& name`.
    pub signature: String,
    /// The declared type is `auto`, so the type has to be inferred.
    pub auto: bool,
    /// The function the name is local to.
    pub function: SymbolId,
    /// Byte range of the declaring identifier.
    pub decl: (u32, u32),
    /// Every occurrence bound to this declaration (declaration included), in source order.
    pub uses: Vec<(u32, u32)>,
    /// Byte range of the identifier that was asked about.
    pub hovered: (u32, u32),
    /// Position of the declaration's type start, used to infer `auto`.
    pub decl_offset: u32,
}

struct Declared {
    name: usize,
    ty_start: usize,
    /// End of the type name (before `*`/`&`), and where this declarator begins.
    ty_end: usize,
    decl_start: usize,
    end: usize,
    param: bool,
    /// Element of a structured binding `auto& [a, b]`.
    binding: bool,
}

const NON_TYPE: &[&str] = &[
    "return", "delete", "new", "case", "else", "do", "goto", "throw", "co_return", "co_yield", "co_await", "sizeof", "using", "namespace", "typedef",
    "default", "break", "continue", "not", "and", "or", "if", "for", "while", "switch", "try", "catch", "this",
];
const BUILTIN: &[&str] = &["unsigned", "signed", "long", "short", "int", "char", "double", "float", "bool", "void", "wchar_t"];
const HEADER_KW: &[&str] = &["for", "if", "while", "switch", "catch"];

fn is_specifier(t: &Token, text: &str) -> bool {
    use Keyword as W;
    t.kind == K::Keyword
        && matches!(
            t.keyword,
            W::Const | W::Constexpr | W::Consteval | W::Constinit | W::Static | W::Inline | W::Volatile | W::Mutable | W::Typename | W::Struct | W::Class | W::Union | W::Enum | W::Extern
        )
        || t.kind == K::Ident && matches!(t.text(text), "thread_local" | "register")
}

/// Declarators of a `type name [= init], name2 ...` that starts at `toks[s]`.
/// `limit` bounds the tokens looked at; `close_ok` allows `)` to follow a name
/// (parameter lists, `catch`).
fn parse_decl(toks: &[Token], text: &str, s: usize, limit: usize, param: bool, close_ok: bool, out: &mut Vec<Declared>) -> Option<()> {
    let at = |i: usize| toks[..limit].get(i);
    let ty_start = s;
    let mut i = s;
    while at(i).is_some_and(|t| is_specifier(t, text)) {
        i += 1;
    }
    if at(i)?.kind == K::ColonColon {
        i += 1;
    }
    let first = at(i).filter(|t| t.kind == K::Ident)?.text(text);
    if NON_TYPE.contains(&first) {
        return None;
    }
    i += 1;
    if BUILTIN.contains(&first) {
        while at(i).is_some_and(|t| t.kind == K::Ident && BUILTIN.contains(&t.text(text))) {
            i += 1;
        }
    } else {
        loop {
            if at(i).is_some_and(|t| t.kind == K::Lt) {
                let c = matching_fwd(&toks[..limit], i)?;
                if toks[i..c].iter().any(|t| matches!(t.kind, K::Semi | K::LBrace | K::EqEq | K::NotEq | K::Le | K::Question)) {
                    return None;
                }
                i = c + 1;
            }
            if at(i).is_some_and(|t| t.kind == K::ColonColon) && at(i + 1).is_some_and(|t| t.kind == K::Ident) {
                i += 2;
            } else {
                break;
            }
        }
    }
    let ty_end = i;
    if first == "auto" {
        let mut j = i;
        while at(j).is_some_and(|t| matches!(t.kind, K::Star | K::Amp | K::AmpAmp) || t.is_keyword(Keyword::Const)) {
            j += 1;
        }
        if at(j).is_some_and(|t| t.kind == K::LBracket)
            && let Some(c) = matching_fwd(&toks[..limit], j)
        {
            for (n, t) in toks.iter().enumerate().take(c).skip(j + 1) {
                if t.kind == K::Ident {
                    out.push(Declared { name: n, ty_start, ty_end, decl_start: ty_end, end: c + 1, param, binding: true });
                }
            }
            return Some(());
        }
    }
    let mut first_declarator = true;
    loop {
        let decl_start = i;
        while at(i).is_some_and(|t| matches!(t.kind, K::Star | K::Amp | K::AmpAmp) || t.is_keyword(Keyword::Const) || t.is_keyword(Keyword::Volatile)) {
            i += 1;
        }
        let name = at(i).filter(|t| t.kind == K::Ident)?;
        if first_declarator {
            let ok = match at(i + 1).map(|t| t.kind) {
                Some(K::Semi | K::Eq | K::LBrace | K::Comma | K::LBracket | K::Colon) => true,
                // Direct-initialization `T x(args)` is only valid in statements/init-statements
                // (followed by `;` or `,`), not in `if (a && f(x))` conditions or expressions.
                Some(K::LParen) => matching_fwd(&toks[..limit], i + 1)
                    .and_then(|c| at(c + 1))
                    .is_some_and(|t| matches!(t.kind, K::Semi | K::Comma)),
                Some(K::RParen) => close_ok,
                None => param,
                _ => false,
            };
            if !ok || NON_TYPE.contains(&name.text(text)) {
                return None;
            }
            first_declarator = false;
        }
        let mut end = i + 1;
        if at(end).is_some_and(|t| t.kind == K::LBracket)
            && let Some(c) = matching_fwd(&toks[..limit], end)
        {
            end = c + 1;
        }
        // Walk the initializer to the next top-level comma.
        let mut j = i + 1;
        let mut default_at = None;
        while let Some(t) = at(j) {
            match t.kind {
                K::LParen | K::LBracket | K::LBrace => match matching_fwd(&toks[..limit], j) {
                    Some(c) => j = c,
                    None => break,
                },
                K::Eq if default_at.is_none() => default_at = Some(j),
                K::Comma | K::Semi | K::RParen | K::Colon => break,
                _ => {}
            }
            j += 1;
        }
        if param {
            end = default_at.unwrap_or(j.min(limit));
        }
        out.push(Declared { name: i, ty_start, ty_end, decl_start, end, param, binding: false });
        if param || at(j).is_none_or(|t| t.kind != K::Comma) {
            return Some(());
        }
        i = j + 1;
    }
}

/// `toks[colon]` is the `:` of a `?:` expression, not a `case`/label colon.
fn is_ternary_colon(toks: &[Token], colon: usize) -> bool {
    let mut depth = 0i32;
    for j in (0..colon).rev() {
        match toks[j].kind {
            K::RParen | K::RBracket => depth += 1,
            K::LParen | K::LBracket => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            K::Question if depth == 0 => return true,
            K::Semi | K::LBrace | K::RBrace if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

/// Declarations of one function and every identifier occurrence with the declaration it binds to.
type Bindings = (Vec<Declared>, Vec<(usize, Option<usize>)>);

#[derive(Clone, Copy, PartialEq)]
enum Group {
    Brace,
    Paren,
    Lambda,
    Bracket,
}

fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

impl Query<'_> {
    /// The parameter or local variable the identifier at `offset` is bound to,
    /// with all its occurrences, or `None` when it names something else.
    pub fn local_at(&self, path: &str, text: &str, offset: u32) -> Option<Local> {
        let toks = sig_tokens(text);
        let hit = ident_at(&toks, text, offset)?;
        self.local_in(&toks, path, text, hit)
    }

    /// Like [`Self::local_at`] for the identifier token `toks[hit]` of an already lexed file.
    pub(super) fn local_in(&self, toks: &[Token], path: &str, text: &str, hit: usize) -> Option<Local> {
        self.function_local_in(toks, path, text, hit).or_else(|| self.template_param_in(toks, path, text, hit))
    }

    /// Fast boolean check for whether `toks[hit]` in file `fi` binds to a parameter,
    /// local variable or template parameter; reuses `fn_cache` across hits in the same function.
    pub(super) fn is_local_in(&self, toks: &[Token], fi: usize, text: &str, hit: usize, fn_cache: &mut Option<(SymbolId, Vec<usize>)>) -> bool {
        if hit > 0 && matches!(toks[hit - 1].kind, K::Dot | K::Arrow | K::ColonColon) {
            return false;
        }
        let name = toks[hit].text(text);
        let offset = toks[hit].start;
        let db = &self.idx.db;
        let mut best: Option<(u32, SymbolId)> = None;
        for id in self.idx.file_symbols(fi) {
            let s = db.symbol(id);
            if s.kind.is_callable() && s.extent_start <= offset && offset <= s.extent_end {
                let len = s.extent_end - s.extent_start;
                if best.is_none_or(|(l, _)| len <= l) {
                    best = Some((len, id));
                }
            }
        }
        if let Some((_, function)) = best {
            if fn_cache.as_ref().is_none_or(|(f, _)| *f != function) {
                let bound = match self.bind_function(toks, text, function, Some(name), None) {
                    Some((_, occ)) => occ.into_iter().filter_map(|(tok, b)| b.map(|_| tok)).collect(),
                    None => Vec::new(),
                };
                *fn_cache = Some((function, bound));
            }
            if let Some((_, bound)) = fn_cache
                && bound.binary_search(&hit).is_ok()
            {
                return true;
            }
        }
        self.is_template_param_in(toks, fi, text, hit)
    }

    fn function_local_in(&self, toks: &[Token], path: &str, text: &str, hit: usize) -> Option<Local> {
        let name = toks[hit].text(text);
        let offset = toks[hit].start;
        if hit > 0 && matches!(toks[hit - 1].kind, K::Dot | K::Arrow | K::ColonColon) {
            return None;
        }
        let (db, fi) = (&self.idx.db, self.idx.file_index(path)?);
        let mut best: Option<(u32, SymbolId)> = None;
        for id in self.idx.file_symbols(fi) {
            let s = db.symbol(id);
            if s.kind.is_callable() && s.extent_start <= offset && offset <= s.extent_end {
                let len = s.extent_end - s.extent_start;
                if best.is_none_or(|(l, _)| len <= l) {
                    best = Some((len, id));
                }
            }
        }
        let function = best?.1;
        let (decls, occ) = self.bind_function(toks, text, function, Some(name), Some(hit))?;
        let hit_binding = occ.iter().find(|(tok, _)| *tok == hit)?.1?;
        let d = &decls[hit_binding];
        let uses: Vec<(u32, u32)> = occ.iter().filter(|(_, b)| *b == Some(hit_binding)).map(|&(tok, _)| (toks[tok].start, toks[tok].end())).collect();
        let span = |a: usize, b: usize| &text[toks[a].start as usize..toks[b - 1].end() as usize];
        let signature = if d.decl_start == d.ty_end {
            squash(span(d.ty_start, d.end))
        } else {
            format!("{} {}", squash(span(d.ty_start, d.ty_end)), squash(span(d.decl_start, d.end)))
        };
        Some(Local {
            kind: if d.param { LocalKind::Param } else { LocalKind::Variable },
            name: name.to_owned(),
            signature,
            auto: toks[d.ty_start..d.ty_end].iter().any(|t| t.text(text) == "auto"),
            function,
            decl: (toks[d.name].start, toks[d.name].end()),
            uses,
            hovered: (toks[hit].start, toks[hit].end()),
            decl_offset: if d.binding { toks[d.ty_start].start } else { toks[d.name].start },
        })
    }

    /// Kind of local each token of the file is bound to (`None` for everything else), whether
    /// the token is its declaration, and whether that declaration is unused in its function body,
    /// restricted to functions overlapping `[lo, hi)`. One pass per function.
    pub(super) fn local_kinds(&self, toks: &[Token], text: &str, path: &str, lo: u32, hi: u32) -> Vec<Option<(LocalKind, bool, bool)>> {
        let mut kinds = vec![None; toks.len()];
        self.template_kinds(toks, text, path, lo, hi, &mut kinds);
        let (db, Some(fi)) = (&self.idx.db, self.idx.file_index(path)) else { return kinds };
        let mut funcs: Vec<SymbolId> = self.idx.file_symbols(fi).filter(|&id| {
            let s = db.symbol(id);
            s.kind.is_callable() && s.extent_start < hi && s.extent_end >= lo
        }).collect();
        // Outer functions first, so a nested one (a local class's method) overrides them.
        funcs.sort_by_key(|&id| std::cmp::Reverse(db.symbol(id).extent_end - db.symbol(id).extent_start));
        for f in funcs {
            let has_body = db.symbol(f).flags.contains(SymbolFlags::DEFINITION);
            if let Some((decls, occ)) = self.bind_function(toks, text, f, None, None) {
                let mut used = vec![false; decls.len()];
                for &(tok, b) in &occ {
                    if let Some(b) = b && tok != decls[b].name {
                        used[b] = true;
                    }
                }
                for (tok, b) in occ {
                    if let Some(b) = b {
                        let kind = if decls[b].param { LocalKind::Param } else { LocalKind::Variable };
                        let is_decl = tok == decls[b].name;
                        let is_unused = has_body && is_decl && !used[b];
                        kinds[tok] = Some((kind, is_decl, is_unused));
                    }
                }
            }
        }
        kinds
    }

    /// Declarations and bound occurrences inside `function`. With `name` set only
    /// that name is tracked; `hit` (a token index) must lie inside the function.
    fn bind_function(&self, toks: &[Token], text: &str, function: SymbolId, name: Option<&str>, hit: Option<usize>) -> Option<Bindings> {
        let db = &self.idx.db;
        let name_tok = toks.binary_search_by_key(&db.symbol(function).name_offset, |t| t.start).ok()?;

        // Parameter list.
        let lparen = if toks[name_tok].is_keyword(Keyword::Operator) && toks.get(name_tok + 1).is_some_and(|t| t.kind == K::LParen) && toks.get(name_tok + 2).is_some_and(|t| t.kind == K::RParen) {
            name_tok + 3
        } else {
            (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen)?
        };
        let rparen = matching_fwd(toks, lparen)?;

        // Body: after an optional constructor-initializer list.
        let mut body = None;
        let (mut j, mut init) = (rparen + 1, false);
        while let Some(t) = toks.get(j) {
            match t.kind {
                K::Semi => break,
                K::Colon => init = true,
                K::LParen => j = matching_fwd(toks, j).unwrap_or(j),
                K::LBrace if init && j > 0 && matches!(toks[j - 1].kind, K::Ident | K::Gt) => j = matching_fwd(toks, j).unwrap_or(j),
                K::LBrace => {
                    body = matching_fwd(toks, j).map(|c| (j, c));
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        let (body_open, end) = body.unwrap_or((rparen + 1, rparen));
        if hit.is_some_and(|h| h < lparen || h > end) {
            return None;
        }

        let mut decls: Vec<Declared> = Vec::new();
        let mut scratch: Vec<Declared> = Vec::new();
        let mut occ: Vec<(usize, Option<usize>)> = Vec::new();
        let mut scopes: Vec<Vec<usize>> = vec![Vec::new()];
        let mut pending: Vec<(usize, usize)> = Vec::new();
        let mut groups: Vec<Group> = Vec::new();

        let register = |scratch: &mut Vec<Declared>,
                        decls: &mut Vec<Declared>,
                        occ: &mut Vec<(usize, Option<usize>)>,
                        scopes: &mut Vec<Vec<usize>>,
                        pending: &mut Vec<(usize, usize)>,
                        depth: usize,
                        in_header: bool| {
            for d in scratch.drain(..) {
                if name.is_some_and(|n| toks[d.name].text(text) != n) {
                    continue;
                }
                let di = decls.len();
                occ.push((d.name, Some(di)));
                if in_header {
                    pending.push((depth, di));
                } else {
                    scopes.last_mut().unwrap().push(di);
                }
                decls.push(d);
            }
        };

        // Parameters, split at top-level commas.
        let mut seg = lparen + 1;
        let mut k = seg;
        while k <= rparen {
            if k == rparen || toks[k].kind == K::Comma {
                if k > seg {
                    parse_decl(toks, text, seg, k, true, true, &mut scratch);
                    register(&mut scratch, &mut decls, &mut occ, &mut scopes, &mut pending, 0, false);
                }
                seg = k + 1;
            } else if matches!(toks[k].kind, K::LParen | K::LBracket | K::LBrace | K::Lt)
                && let Some(c) = matching_fwd(&toks[..rparen], k)
            {
                k = c;
            }
            k += 1;
        }

        let lookup = |decls: &[Declared], pending: &[(usize, usize)], scopes: &[Vec<usize>], ident: &str| -> Option<usize> {
            let same = |d: &usize| toks[decls[*d].name].text(text) == ident;
            pending.iter().rev().map(|&(_, d)| d).find(same).or_else(|| scopes.iter().rev().find_map(|s| s.iter().rev().copied().find(same)))
        };

        let mut i = rparen + 1;
        let mut prev_sig: Option<usize> = i.checked_sub(1);
        while body.is_some() && i <= end {
            let t = &toks[i];
            if t.kind == K::Hash && t.flags.contains(TokenFlags::BOL) {
                i += 1;
                while i <= end && !toks[i].flags.contains(TokenFlags::BOL) {
                    i += 1;
                }
                continue;
            }
            // Statement starts.
            let prev = prev_sig.map(|p| toks[p].kind);
            let top = groups.last().copied();
            let (starts, close_ok) = match prev {
                Some(K::Semi | K::LBrace | K::RBrace | K::RParen) if i > body_open => (true, false),
                Some(K::Colon) if i > body_open && !matches!(top, Some(Group::Paren | Group::Lambda)) && !is_ternary_colon(toks, prev_sig.unwrap()) => (true, false),
                Some(K::Ident) if i > body_open && matches!(toks[prev_sig.unwrap()].text(text), "else" | "do") => (true, false),
                Some(K::LParen) if i > body_open => {
                    let before = prev_sig.and_then(|p| p.checked_sub(1)).map(|b| &toks[b]);
                    let header = before.is_some_and(|b| b.kind == K::Ident && HEADER_KW.contains(&b.text(text)));
                    let lambda = before.is_some_and(|b| b.kind == K::RBracket);
                    (header || lambda, lambda || before.is_some_and(|b| b.text(text) == "catch"))
                }
                Some(K::Comma) if top == Some(Group::Lambda) => (true, true),
                _ => (false, false),
            };
            let bound_local = t.kind == K::Ident
                && !is_specifier(t, text)
                && lookup(&decls, &pending, &scopes, t.text(text)).is_some();
            if starts && t.kind != K::RBrace && !bound_local {
                parse_decl(toks, text, i, end + 1, false, close_ok, &mut scratch);
                let in_header = matches!(top, Some(Group::Paren | Group::Lambda));
                register(&mut scratch, &mut decls, &mut occ, &mut scopes, &mut pending, groups.len(), in_header);
            }

            match t.kind {
                K::LBrace => {
                    pending_into_scope(&mut pending, &mut scopes, groups.len());
                    groups.push(Group::Brace);
                }
                K::RBrace => {
                    groups.pop();
                    if scopes.len() > 1 {
                        scopes.pop();
                    }
                }
                K::LParen => {
                    let lambda = i > 0 && toks[i - 1].kind == K::RBracket;
                    groups.push(if lambda { Group::Lambda } else { Group::Paren });
                }
                K::LBracket => groups.push(Group::Bracket),
                K::RParen | K::RBracket => {
                    groups.pop();
                }
                K::Semi => {
                    let d = groups.len() + 1;
                    pending.retain(|&(pd, _)| pd != d);
                }
                K::Ident if name.is_none_or(|n| t.text(text) == n) => {
                    let skip = i > 0 && matches!(toks[i - 1].kind, K::Dot | K::Arrow | K::ColonColon);
                    let member_init = i < body_open && matches!(toks[i - 1].kind, K::Colon | K::Comma) && toks.get(i + 1).is_some_and(|n| matches!(n.kind, K::LParen | K::LBrace));
                    if !skip && !member_init && !decls.iter().any(|d| d.name == i) {
                        occ.push((i, lookup(&decls, &pending, &scopes, t.text(text))));
                    }
                }
                _ => {}
            }
            prev_sig = Some(i);
            i += 1;
        }

        Some((decls, occ))
    }

    /// Parameters, local variables, structured bindings and enclosing template
    /// parameters visible at `offset` whose names start with `prefix`, ordered
    /// innermost-first with shadowed names deduplicated.
    pub fn locals_in_scope(&self, path: &str, text: &str, offset: u32, prefix: &str) -> Vec<LocalCompletion> {
        let b = text.as_bytes();
        let off = (offset as usize).min(b.len());
        let mut ps = off;
        while ps > 0 && super::is_ident_byte(b[ps - 1]) {
            ps -= 1;
        }
        let mut k = ps;
        while k > 0 && b[k - 1].is_ascii_whitespace() {
            k -= 1;
        }
        if (k >= 2 && (&b[k - 2..k] == b"::" || &b[k - 2..k] == b"->")) || (k >= 1 && b[k - 1] == b'.') {
            return Vec::new();
        }
        let prefix_start = ps as u32;
        let Some(fi) = self.idx.file_index(path) else { return Vec::new() };
        let toks = sig_tokens(text);
        let stop_tok = toks.partition_point(|t| t.start < prefix_start);
        let last_tok_end = toks.last().map_or(0, |t| t.end());
        let db = &self.idx.db;

        let mut out = Vec::new();
        let mut seen: hashbrown::HashSet<String> = hashbrown::HashSet::new();

        // 1. Enclosing function's parameters, locals, structured bindings, and lambda params.
        let mut best: Option<(u32, SymbolId)> = None;
        for id in self.idx.file_symbols(fi) {
            let s = db.symbol(id);
            if !s.kind.is_callable() || s.extent_start > offset {
                continue;
            }
            let covers = offset <= s.extent_end
                || (s.extent_end == last_tok_end && s.flags.contains(crate::symbols::SymbolFlags::DEFINITION));
            if covers {
                let len = s.extent_end - s.extent_start;
                if best.is_none_or(|(l, _)| len <= l) {
                    best = Some((len, id));
                }
            }
        }
        if let Some((_, function)) = best {
            self.collect_function_locals(path, &toks, text, function, stop_tok, prefix, &mut seen, &mut out);
        }

        // 2. Enclosing template parameters, innermost first.
        let mut templates: Vec<(u32, super::templates::Header)> = self
            .idx
            .file_symbols(fi)
            .filter_map(|id| {
                let s = db.symbol(id);
                if !s.flags.contains(crate::symbols::SymbolFlags::TEMPLATE) || s.extent_start.saturating_sub(4000) > offset {
                    return None;
                }
                let covers = offset < s.extent_end || is_unclosed_template(&toks, s.extent_start, s.extent_end, stop_tok);
                if !covers {
                    return None;
                }
                let h = super::templates::template_header(text, s.extent_start as usize)?;
                (offset >= h.open).then_some((s.extent_end.saturating_sub(h.open), h))
            })
            .collect();
        templates.sort_by_key(|(span, _)| *span);
        for (_, h) in templates {
            for p in h.params {
                if p.name.is_empty() || p.name_at.0 >= prefix_start || !p.name.starts_with(prefix) {
                    continue;
                }
                if seen.insert(p.name.clone()) {
                    let detail = text.get(p.decl.0 as usize..p.decl.1 as usize).map(squash).unwrap_or_default();
                    out.push(LocalCompletion { name: p.name, kind: LocalKind::TemplateParam, detail });
                }
            }
        }

        out
    }

    fn collect_function_locals(
        &self,
        path: &str,
        toks: &[Token],
        text: &str,
        function: SymbolId,
        stop_tok: usize,
        prefix: &str,
        seen: &mut hashbrown::HashSet<String>,
        out: &mut Vec<LocalCompletion>,
    ) {
        let db = &self.idx.db;
        let Ok(name_tok) = toks.binary_search_by_key(&db.symbol(function).name_offset, |t| t.start) else { return };
        let lparen = if toks[name_tok].is_keyword(Keyword::Operator)
            && toks.get(name_tok + 1).is_some_and(|t| t.kind == K::LParen)
            && toks.get(name_tok + 2).is_some_and(|t| t.kind == K::RParen)
        {
            name_tok + 3
        } else {
            let Some(i) = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen) else { return };
            i
        };
        if stop_tok <= lparen {
            return;
        }
        let rparen = matching_fwd(toks, lparen).unwrap_or(stop_tok);

        let mut decls: Vec<Declared> = Vec::new();
        let mut scratch: Vec<Declared> = Vec::new();
        let mut scopes: Vec<Vec<usize>> = vec![Vec::new()];
        let mut pending: Vec<(usize, usize)> = Vec::new();
        let mut groups: Vec<Group> = Vec::new();

        let register = |scratch: &mut Vec<Declared>,
                        decls: &mut Vec<Declared>,
                        scopes: &mut Vec<Vec<usize>>,
                        pending: &mut Vec<(usize, usize)>,
                        depth: usize,
                        in_header: bool| {
            for d in scratch.drain(..) {
                if d.name >= stop_tok {
                    continue;
                }
                let di = decls.len();
                if in_header {
                    pending.push((depth, di));
                } else {
                    scopes.last_mut().unwrap().push(di);
                }
                decls.push(d);
            }
        };

        // Parameters, bounded by `stop_tok` so incomplete params after cursor are never included.
        let param_end = rparen.min(stop_tok);
        let mut seg = lparen + 1;
        let mut k = seg;
        while k <= param_end {
            if k == param_end || toks[k].kind == K::Comma {
                if k > seg {
                    parse_decl(toks, text, seg, k, true, true, &mut scratch);
                    register(&mut scratch, &mut decls, &mut scopes, &mut pending, 0, false);
                }
                seg = k + 1;
            } else if matches!(toks[k].kind, K::LParen | K::LBracket | K::LBrace | K::Lt)
                && let Some(c) = matching_fwd(&toks[..param_end], k)
            {
                k = c;
            }
            k += 1;
        }

        // Locate body `{` without requiring a matching `}` (supports unclosed mid-edit bodies).
        let mut body_open = None;
        let mut saw_semi = false;
        if rparen < stop_tok {
            let (mut j, mut init) = (rparen + 1, false);
            while j < stop_tok {
                match toks[j].kind {
                    K::Semi => {
                        saw_semi = true;
                        break;
                    }
                    K::Colon => init = true,
                    K::LParen => j = matching_fwd(toks, j).unwrap_or(stop_tok),
                    K::LBrace if init && j > 0 && matches!(toks[j - 1].kind, K::Ident | K::Gt) => {
                        j = matching_fwd(toks, j).unwrap_or(stop_tok);
                    }
                    K::LBrace => {
                        body_open = Some(j);
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        if saw_semi {
            return;
        }

        if let Some(bo) = body_open {
            let mut i = bo;
            let mut prev_sig: Option<usize> = i.checked_sub(1);
            while i < stop_tok {
                let t = &toks[i];
                if t.kind == K::Hash && t.flags.contains(TokenFlags::BOL) {
                    i += 1;
                    while i < stop_tok && !toks[i].flags.contains(TokenFlags::BOL) {
                        i += 1;
                    }
                    continue;
                }
                let prev = prev_sig.map(|p| toks[p].kind);
                let top = groups.last().copied();
                let (starts, close_ok) = match prev {
                    Some(K::Semi | K::LBrace | K::RBrace | K::RParen) if i > bo => (true, false),
                    Some(K::Colon) if i > bo && !matches!(top, Some(Group::Paren | Group::Lambda)) && !is_ternary_colon(toks, prev_sig.unwrap()) => (true, false),
                    Some(K::Ident) if i > bo && matches!(toks[prev_sig.unwrap()].text(text), "else" | "do") => (true, false),
                    Some(K::LParen) if i > bo => {
                        let before = prev_sig.and_then(|p| p.checked_sub(1)).map(|b| &toks[b]);
                        let header = before.is_some_and(|b| b.kind == K::Ident && HEADER_KW.contains(&b.text(text)));
                        let lambda = before.is_some_and(|b| b.kind == K::RBracket);
                        (header || lambda, lambda || before.is_some_and(|b| b.text(text) == "catch"))
                    }
                    Some(K::Comma) if top == Some(Group::Lambda) => (true, true),
                    _ => (false, false),
                };
                if starts && t.kind != K::RBrace {
                    let is_lambda_param = top == Some(Group::Lambda);
                    parse_decl(toks, text, i, stop_tok, is_lambda_param, close_ok, &mut scratch);
                    let in_header = matches!(top, Some(Group::Paren | Group::Lambda));
                    register(&mut scratch, &mut decls, &mut scopes, &mut pending, groups.len(), in_header);
                }

                match t.kind {
                    K::LBrace => {
                        pending_into_scope(&mut pending, &mut scopes, groups.len());
                        groups.push(Group::Brace);
                    }
                    K::RBrace => {
                        groups.pop();
                        if scopes.len() > 1 {
                            scopes.pop();
                        }
                        if groups.is_empty() {
                            return;
                        }
                    }
                    K::LParen => {
                        let lambda = i > 0 && toks[i - 1].kind == K::RBracket;
                        groups.push(if lambda { Group::Lambda } else { Group::Paren });
                    }
                    K::LBracket => groups.push(Group::Bracket),
                    K::RParen | K::RBracket => {
                        groups.pop();
                    }
                    K::Semi => {
                        let d = groups.len() + 1;
                        pending.retain(|&(pd, _)| pd != d);
                    }
                    _ => {}
                }
                prev_sig = Some(i);
                i += 1;
            }
        }

        let span = |a: usize, b: usize| text.get(toks[a].start as usize..toks[b - 1].end() as usize).unwrap_or("");
        let visible = pending.iter().rev().map(|&(_, d)| d).chain(scopes.iter().rev().flat_map(|s| s.iter().rev().copied()));
        for di in visible {
            let d = &decls[di];
            let name = toks[d.name].text(text);
            if !name.starts_with(prefix) || !seen.insert(name.to_owned()) {
                continue;
            }
            let is_auto = toks[d.ty_start..d.ty_end].iter().any(|t| t.text(text) == "auto");
            let mut detail = if d.decl_start == d.ty_end {
                squash(span(d.ty_start, d.end))
            } else {
                format!("{} {}", squash(span(d.ty_start, d.ty_end)), squash(span(d.decl_start, d.end)))
            };
            if is_auto {
                let decl_off = if d.binding { toks[d.ty_start].start } else { toks[d.name].start };
                if let Some((base, ptr)) = self.local_type_with_ptr(path, text, name, decl_off) {
                    if d.binding {
                        detail = if ptr > 0 { format!("{base}{}", "*".repeat(ptr as usize)) } else { base };
                    } else {
                        let explicit_stars = toks[d.ty_start..d.name].iter().filter(|t| t.kind == K::Star).count();
                        let extra_stars = (ptr as usize).saturating_sub(explicit_stars);
                        let rep = if extra_stars > 0 { format!("{base}{}", "*".repeat(extra_stars)) } else { base };
                        detail = replace_auto_word(&detail, &rep);
                    }
                }
            }
            out.push(LocalCompletion {
                name: name.to_owned(),
                kind: if d.param { LocalKind::Param } else { LocalKind::Variable },
                detail,
            });
        }
    }
}

fn replace_auto_word(s: &str, replacement: &str) -> String {
    let b = s.as_bytes();
    let mut i = 0;
    while i + 4 <= b.len() {
        if &b[i..i + 4] == b"auto"
            && (i == 0 || !super::is_ident_byte(b[i - 1]))
            && (i + 4 == b.len() || !super::is_ident_byte(b[i + 4]))
        {
            let mut out = String::with_capacity(s.len() - 4 + replacement.len());
            out.push_str(&s[..i]);
            out.push_str(replacement);
            out.push_str(&s[i + 4..]);
            return out;
        }
        i += 1;
    }
    replacement.to_owned()
}

/// Whether a template declaration/definition starting at `start` (indexed through `end`)
/// is still genuinely unclosed at `stop_tok` (never true after a closing `}` or `;`).
fn is_unclosed_template(toks: &[Token], start: u32, end: u32, stop_tok: usize) -> bool {
    let a = toks.partition_point(|t| t.start < start);
    let b = toks.partition_point(|t| t.end() <= end);
    if a >= b {
        return false;
    }
    let mut depth = 0i32;
    let mut opened = false;
    for t in &toks[a..stop_tok.min(toks.len())] {
        match t.kind {
            K::LBrace => {
                depth += 1;
                opened = true;
            }
            K::RBrace => {
                depth -= 1;
                if opened && depth <= 0 {
                    return false;
                }
            }
            K::Semi if !opened && depth == 0 => return false,
            _ => {}
        }
    }
    if opened {
        return depth > 0;
    }
    end == toks.last().map_or(0, |t| t.end()) && !matches!(toks[b - 1].kind, K::RBrace | K::Semi)
}

/// Moves declarations waiting on a `for`/`if`/lambda header into the block
/// that header opens: `depth` is the group depth just outside the new `{`.
fn pending_into_scope(pending: &mut Vec<(usize, usize)>, scopes: &mut Vec<Vec<usize>>, depth: usize) {
    let mut fresh = Vec::new();
    pending.retain(|&(pd, d)| {
        if pd == depth + 1 {
            fresh.push(d);
            false
        } else {
            true
        }
    });
    scopes.push(fresh);
}
