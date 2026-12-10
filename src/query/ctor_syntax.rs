//! Syntactic classification of C++ constructor and explicit destructor call sites.
//!
//! Operates purely on lexed [`Token`]s (no [`SymbolDb`](crate::symbols::SymbolDb) access)
//! in $O(1)$ amortized time per candidate identifier once [`EnclosingBrackets`] has been
//! built in a single $O(N)$ pass over the token stream.

use crate::lexer::{Keyword as Kw, Token, TokenKind as K};

/// A syntactic construction site associated with a type identifier token `toks[i]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CtorSite {
    /// Direct, default, brace-list, functional-cast, `new`, or member-init construction.
    /// `parens` is `None` for 0-arg forms (`Widget w;`, `Widget arr[4];`, `new Widget`).
    Direct {
        targs: Option<(usize, usize)>,
        parens: Option<(usize, usize)>,
        braced: bool,
        allow_explicit: bool,
    },
    /// Copy-initialization `Widget w = expr;` where `expr` is not `{...}`.
    CopyInit {
        targs: Option<(usize, usize)>,
        expr_start: usize,
        expr_end: usize,
    },
    /// Forwarding template call `callee<..., Widget, ...>(args)`.
    Forwarding {
        site_targs: Option<(usize, usize)>,
        callee_tok: usize,
        targs: (usize, usize),
        call_parens: (usize, usize),
        type_arg_index: u8,
    },
}

/// Zero-heap-in-common-case list of [`CtorSite`]s for a single type token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum CtorSites {
    #[default]
    Empty,
    One(CtorSite),
    Many(Vec<CtorSite>),
}

impl CtorSites {
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub(crate) fn push(&mut self, site: CtorSite) {
        match std::mem::take(self) {
            Self::Empty => *self = Self::One(site),
            Self::One(first) => *self = Self::Many(vec![first, site]),
            Self::Many(mut v) => {
                v.push(site);
                *self = Self::Many(v);
            }
        }
    }

    pub(crate) fn as_slice(&self) -> &[CtorSite] {
        match self {
            Self::Empty => &[],
            Self::One(s) => std::slice::from_ref(s),
            Self::Many(v) => v.as_slice(),
        }
    }
}

/// Precomputed innermost enclosing `(`, `[`, or `{` for every token in a file.
///
/// Each entry packs `(open_idx & INDEX_MASK) | (kind << KIND_SHIFT)`, or `NONE`.
pub(crate) struct EnclosingBrackets {
    entries: Vec<u32>,
}

const NONE_ENTRY: u32 = u32::MAX;
const KIND_SHIFT: u32 = 29;
const INDEX_MASK: u32 = (1 << KIND_SHIFT) - 1;

const KIND_OTHER_PAREN: u32 = 0;
const KIND_CONTROL_PAREN: u32 = 1;
const KIND_RECORD_BRACE: u32 = 2;
const KIND_OTHER: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EncInfo {
    open: Option<usize>,
    kind: u32,
}

/// Either a precomputed whole-file [`EnclosingBrackets`] table or single-site lookup.
#[derive(Clone, Copy)]
pub(crate) enum BracketCtx<'a> {
    File(&'a EnclosingBrackets),
    Single,
}

impl EnclosingBrackets {
    pub(crate) fn build(toks: &[Token], text: &str) -> Self {
        let mut entries = Vec::with_capacity(toks.len());
        let mut stack: Vec<u32> = Vec::new();
        for (idx, tok) in toks.iter().enumerate() {
            let top = stack.last().copied().unwrap_or(NONE_ENTRY);
            entries.push(top);
            match tok.kind {
                K::LParen => {
                    let kind = if is_control_paren(toks, text, idx) {
                        KIND_CONTROL_PAREN
                    } else {
                        KIND_OTHER_PAREN
                    };
                    stack.push((idx as u32 & INDEX_MASK) | (kind << KIND_SHIFT));
                }
                K::LBrace => {
                    let kind = if is_record_brace(toks, text, idx) {
                        KIND_RECORD_BRACE
                    } else {
                        KIND_OTHER
                    };
                    stack.push((idx as u32 & INDEX_MASK) | (kind << KIND_SHIFT));
                }
                K::LBracket => {
                    stack.push((idx as u32 & INDEX_MASK) | (KIND_OTHER << KIND_SHIFT));
                }
                K::RParen | K::RBrace | K::RBracket => {
                    if let Some(&last) = stack.last() {
                        let open = (last & INDEX_MASK) as usize;
                        let matches_pair = matches!(
                            (toks[open].kind, tok.kind),
                            (K::LParen, K::RParen) | (K::LBrace, K::RBrace) | (K::LBracket, K::RBracket)
                        );
                        if matches_pair {
                            stack.pop();
                        }
                    }
                }
                _ => {}
            }
        }
        Self { entries }
    }

    #[inline]
    fn get(&self, i: usize) -> EncInfo {
        match self.entries.get(i).copied().unwrap_or(NONE_ENTRY) {
            NONE_ENTRY => EncInfo { open: None, kind: KIND_OTHER },
            raw => EncInfo {
                open: Some((raw & INDEX_MASK) as usize),
                kind: raw >> KIND_SHIFT,
            },
        }
    }
}

fn enc_info(toks: &[Token], text: &str, i: usize, ctx: BracketCtx<'_>) -> EncInfo {
    match ctx {
        BracketCtx::File(eb) => eb.get(i),
        BracketCtx::Single => enclosing_single(toks, text, i),
    }
}

fn enclosing_single(toks: &[Token], text: &str, pos: usize) -> EncInfo {
    let mut dp = 0i32;
    let mut db = 0i32;
    let mut dc = 0i32;
    let mut k = pos;
    while k > 0 {
        k -= 1;
        match toks[k].kind {
            K::RParen => dp += 1,
            K::LParen => {
                if dp == 0 {
                    let kind = if is_control_paren(toks, text, k) {
                        KIND_CONTROL_PAREN
                    } else {
                        KIND_OTHER_PAREN
                    };
                    return EncInfo { open: Some(k), kind };
                }
                dp -= 1;
            }
            K::RBracket => db += 1,
            K::LBracket => {
                if db == 0 {
                    return EncInfo { open: Some(k), kind: KIND_OTHER };
                }
                db -= 1;
            }
            K::RBrace => dc += 1,
            K::LBrace => {
                if dc == 0 {
                    let kind = if is_record_brace(toks, text, k) {
                        KIND_RECORD_BRACE
                    } else {
                        KIND_OTHER
                    };
                    return EncInfo { open: Some(k), kind };
                }
                dc -= 1;
            }
            _ => {}
        }
    }
    EncInfo { open: None, kind: KIND_OTHER }
}

fn is_control_paren(toks: &[Token], text: &str, open: usize) -> bool {
    if open == 0 || toks[open].kind != K::LParen {
        return false;
    }
    let mut p = open - 1;
    if toks[p].is_keyword(Kw::Constexpr) {
        if p == 0 {
            return false;
        }
        p -= 1;
    }
    toks[p].kind == K::Ident && matches!(toks[p].text(text), "if" | "while" | "for" | "switch")
}

fn is_record_brace(toks: &[Token], text: &str, open: usize) -> bool {
    if toks[open].kind != K::LBrace {
        return false;
    }
    let mut k = open;
    let mut angle = 0i32;
    while k > 0 {
        k -= 1;
        match toks[k].kind {
            K::Gt => angle += 1,
            K::Lt if angle > 0 => angle -= 1,
            _ if angle > 0 => {}
            K::RBracket => {
                let Some(lb) = matching_back(toks, k, K::LBracket, K::RBracket) else { return false };
                k = lb;
            }
            K::RParen => {
                let Some(lp) = matching_back(toks, k, K::LParen, K::RParen) else { return false };
                let attr_like = lp > 0
                    && matches!(toks[lp - 1].text(text), "alignas" | "__declspec" | "__attribute__");
                if !attr_like {
                    return false;
                }
                k = lp;
            }
            K::Semi | K::LBrace | K::RBrace | K::Eq => return false,
            K::Keyword => match toks[k].keyword {
                Kw::Enum | Kw::Namespace => return false,
                Kw::Class | Kw::Struct | Kw::Union => {
                    if k > 0 && toks[k - 1].is_keyword(Kw::Enum) {
                        return false;
                    }
                    return true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    false
}

pub(crate) fn matching_fwd(toks: &[Token], open: usize) -> Option<usize> {
    let (l, r) = match toks.get(open)?.kind {
        K::LParen => (K::LParen, K::RParen),
        K::LBrace => (K::LBrace, K::RBrace),
        K::LBracket => (K::LBracket, K::RBracket),
        _ => return None,
    };
    let mut depth = 1i32;
    for (idx, tok) in toks.iter().enumerate().skip(open + 1) {
        if tok.kind == l {
            depth += 1;
        } else if tok.kind == r {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn matching_back(toks: &[Token], close: usize, l: K, r: K) -> Option<usize> {
    let mut depth = 1i32;
    let mut k = close;
    while k > 0 {
        k -= 1;
        if toks[k].kind == r {
            depth += 1;
        } else if toks[k].kind == l {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
        }
    }
    None
}

/// Skip balanced `<...>` starting at `lt` (`toks[lt].kind == K::Lt`).
/// Returns `Some(gt_idx)` only when a matching `>` is found before statement terminators.
pub(crate) fn skip_targs_fwd(toks: &[Token], lt: usize) -> Option<usize> {
    if toks.get(lt)?.kind != K::Lt {
        return None;
    }
    let mut angle = 1i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let limit = toks.len().min(lt + 128);
    for (idx, tok) in toks.iter().enumerate().take(limit).skip(lt + 1) {
        match tok.kind {
            K::LParen => paren += 1,
            K::RParen => {
                if paren == 0 {
                    return None;
                }
                paren -= 1;
            }
            K::LBracket => bracket += 1,
            K::RBracket => {
                if bracket == 0 {
                    return None;
                }
                bracket -= 1;
            }
            _ if paren > 0 || bracket > 0 => {}
            K::Lt => angle += 1,
            K::Gt => {
                angle -= 1;
                if angle == 0 {
                    return Some(idx);
                }
            }
            K::Semi | K::LBrace | K::RBrace => return None,
            _ => {}
        }
    }
    None
}

fn skip_targs_back(toks: &[Token], gt: usize) -> Option<usize> {
    if toks.get(gt)?.kind != K::Gt {
        return None;
    }
    let mut angle = 1i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let floor = gt.saturating_sub(128);
    let mut k = gt;
    while k > floor {
        k -= 1;
        match toks[k].kind {
            K::RParen => paren += 1,
            K::LParen => {
                if paren == 0 {
                    return None;
                }
                paren -= 1;
            }
            K::RBracket => bracket += 1,
            K::LBracket => {
                if bracket == 0 {
                    return None;
                }
                bracket -= 1;
            }
            _ if paren > 0 || bracket > 0 => {}
            K::Gt => angle += 1,
            K::Lt => {
                angle -= 1;
                if angle == 0 {
                    return Some(k);
                }
            }
            K::Semi | K::LBrace | K::RBrace => return None,
            _ => {}
        }
    }
    None
}

/// Walk left across `ns::Outer<T>::` (and optional leading `::`) before `i`.
fn qual_start(toks: &[Token], i: usize) -> usize {
    let mut q = i;
    while q > 0 && toks[q - 1].kind == K::ColonColon {
        q -= 1; // now on `::`
        if q == 0 {
            break;
        }
        let mut p = q - 1;
        if toks[p].kind == K::Gt {
            let Some(lt) = skip_targs_back(toks, p) else { break };
            if lt == 0 {
                break;
            }
            p = lt - 1;
        }
        if toks[p].kind == K::Ident && toks[p].keyword == Kw::None {
            q = p;
            if q > 0 && toks[q - 1].is_keyword(Kw::Template) {
                q -= 1;
            }
        } else {
            break;
        }
    }
    q
}

fn preceded_by_new(toks: &[Token], text: &str, q: usize) -> bool {
    let mut k = q;
    while k > 0 && matches!(toks[k - 1].keyword, Kw::Const | Kw::Volatile) {
        k -= 1;
    }
    if k > 0 && toks[k - 1].kind == K::RParen {
        let Some(lp) = matching_back(toks, k - 1, K::LParen, K::RParen) else { return false };
        k = lp;
    }
    k > 0 && toks[k - 1].kind == K::Ident && toks[k - 1].text(text) == "new"
}

/// If `q` sits at depth 0 inside a valid `<...>` template argument list, return `(lt, gt, arg_index)`.
fn enclosing_template_args(toks: &[Token], q: usize, end_tok: usize) -> Option<(usize, usize, u8)> {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut commas = 0u8;
    let floor = q.saturating_sub(96);
    let mut k = q;
    let mut found_lt = None;
    while k > floor {
        k -= 1;
        match toks[k].kind {
            K::RParen => paren += 1,
            K::LParen => {
                if paren == 0 {
                    return None;
                }
                paren -= 1;
            }
            K::RBracket => bracket += 1,
            K::LBracket => {
                if bracket == 0 {
                    return None;
                }
                bracket -= 1;
            }
            _ if paren > 0 || bracket > 0 => {}
            K::Gt => angle += 1,
            K::Comma if angle == 0 => commas = commas.saturating_add(1),
            K::Lt => {
                if angle == 0 {
                    found_lt = Some(k);
                    break;
                }
                angle -= 1;
            }
            K::Semi | K::LBrace | K::RBrace | K::Eq => return None,
            _ => {}
        }
    }
    let lt = found_lt?;
    let gt = skip_targs_fwd(toks, lt)?;
    (gt > end_tok).then_some((lt, gt, commas))
}

fn is_non_forwarding_callee(name: &str) -> bool {
    name.ends_with("_cast")
        || matches!(
            name,
            "cast"
                | "dyn_cast"
                | "dyn_cast_or_null"
                | "dyn_cast_if_present"
                | "isa"
                | "isa_and_nonnull"
                | "isa_and_present"
                | "get"
                | "get_if"
                | "holds_alternative"
                | "sizeof"
                | "alignof"
                | "decltype"
                | "typeid"
                | "forward"
                | "move"
                | "declval"
                | "addressof"
        )
}

fn classify_forwarding(
    toks: &[Token],
    text: &str,
    q: usize,
    end_tok: usize,
    site_targs: Option<(usize, usize)>,
    lt: usize,
    gt: usize,
    type_arg_index: u8,
) -> Option<CtorSite> {
    if q == 0 || !matches!(toks[q - 1].kind, K::Lt | K::Comma) {
        return None;
    }
    if !matches!(toks.get(end_tok + 1).map(|t| t.kind), Some(K::Gt | K::Comma)) {
        return None;
    }
    if lt == 0 {
        return None;
    }
    let callee_tok = lt - 1;
    if toks[callee_tok].kind != K::Ident || toks[callee_tok].keyword != Kw::None {
        return None;
    }
    let callee_name = toks[callee_tok].text(text);
    if is_non_forwarding_callee(callee_name) {
        return None;
    }
    let open = gt + 1;
    if toks.get(open).map(|t| t.kind) != Some(K::LParen) {
        return None;
    }
    let close = matching_fwd(toks, open)?;
    // Reject explicit function template specialization definitions/declarations:
    // `template<> void foo<Widget>(int) {}`
    if matches!(toks.get(close + 1).map(|t| t.kind), Some(K::LBrace)) {
        return None;
    }
    let callee_q = qual_start(toks, callee_tok);
    if callee_q > 0 && toks[callee_q - 1].kind == K::Gt {
        if let Some(t_lt) = skip_targs_back(toks, callee_q - 1)
            && t_lt > 0
            && toks[t_lt - 1].is_keyword(Kw::Template)
        {
            return None;
        }
    }
    Some(CtorSite::Forwarding {
        site_targs,
        callee_tok,
        targs: (lt, gt),
        call_parens: (open, close),
        type_arg_index,
    })
}

/// Reject `struct Sub : public Widget {}` and `enum E : Int {}` (vs `Sub() : Widget{} {}`).
fn in_base_or_enum_header(toks: &[Token], q: usize) -> bool {
    let mut k = q;
    let mut angle = 0i32;
    while k > 0 {
        k -= 1;
        match toks[k].kind {
            K::Gt => angle += 1,
            K::Lt if angle > 0 => angle -= 1,
            _ if angle > 0 => {}
            K::Semi | K::LBrace | K::RBrace | K::LParen | K::RParen | K::Eq => return false,
            K::Colon => {
                // Ctor init-list `Sub() : Base{}` has `)` (or `noexcept`) before `:`.
                let mut b = k;
                while b > 0 && toks[b - 1].is_keyword(Kw::Noexcept) {
                    b -= 1;
                }
                if b > 0 && toks[b - 1].kind == K::RParen {
                    return false;
                }
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Reject `Widget (*fp)()` / `Widget (&rf)()` / `Widget (C::*mp)()`.
fn is_declarator_parens(toks: &[Token], open: usize) -> bool {
    if toks.get(open).map(|t| t.kind) != Some(K::LParen) {
        return false;
    }
    let mut k = open + 1;
    while k < toks.len() && (toks[k].kind == K::ColonColon || (toks[k].kind == K::Ident && toks[k].keyword == Kw::None)) {
        k += 1;
    }
    if !matches!(toks.get(k).map(|t| t.kind), Some(K::Star | K::Amp | K::AmpAmp)) {
        return false;
    }
    let Some(close) = matching_fwd(toks, open) else { return false };
    matches!(toks.get(close + 1).map(|t| t.kind), Some(K::LParen | K::LBracket))
}

/// Reject `struct Widget { Widget(int); };` and `Widget::Widget(int) {}`.
fn is_ctor_decl_or_def(toks: &[Token], text: &str, i: usize, q: usize, open: usize, enc: EncInfo) -> bool {
    if toks.get(open).map(|t| t.kind) != Some(K::LParen) {
        return false;
    }
    // In-class constructor declaration or inline definition: `Widget(int);` / `Widget() {}`
    if enc.kind == KIND_RECORD_BRACE {
        let at_member_start = match q.checked_sub(1) {
            None => true,
            Some(p) => match toks[p].kind {
                K::LBrace | K::Semi | K::RBrace | K::RBracket | K::Keyword => true,
                K::Colon => {
                    p > 0 && matches!(toks[p - 1].keyword, Kw::Public | Kw::Protected | Kw::Private)
                }
                _ => false,
            },
        };
        if at_member_start {
            return true;
        }
    }
    // Out-of-line constructor declaration/definition: `Widget::Widget(...)` / `ns::Widget<T>::Widget(...)`
    if i >= 2 && toks[i - 1].kind == K::ColonColon {
        let mut p = i - 2;
        if toks[p].kind == K::Gt {
            if let Some(lt) = skip_targs_back(toks, p) && lt > 0 {
                p = lt - 1;
            }
        }
        if toks[p].kind == K::Ident && toks[p].text(text) == toks[i].text(text) {
            let Some(close) = matching_fwd(toks, open) else { return true };
            if matches!(
                toks.get(close + 1).map(|t| t.kind),
                Some(K::LBrace | K::Colon | K::Semi | K::Eq | K::Keyword)
            ) {
                return true;
            }
        }
    }
    false
}

fn is_builtin_type_word(w: &str) -> bool {
    matches!(
        w,
        "void"
            | "bool"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "wchar_t"
            | "short"
            | "int"
            | "long"
            | "signed"
            | "unsigned"
            | "float"
            | "double"
            | "auto"
    )
}

/// True when `(open..close)` in `Widget name(open..close);` is syntactically
/// guaranteed to be a function parameter list (`()`, `(void)`, `(int x)`, `(const T& x)`, `(T x)`).
/// Ambiguous single-ident forms like `Widget x(o);` vs `Widget fn(Other);` or `Widget vex(Other());`
/// return `false` here so Stage 2 (`resolve_ctor_call`) can disambiguate using `SymbolDb` & locals.
fn is_definitely_param_clause(toks: &[Token], text: &str, open: usize, close: usize) -> bool {
    let inner = &toks[open + 1..close];
    if inner.is_empty() {
        return true; // `Widget f();` — most vexing parse
    }
    if inner.len() == 1 && inner[0].kind == K::Ident && inner[0].text(text) == "void" {
        return true; // `Widget f(void);`
    }
    // Check every comma-separated item at depth 0; if ANY item cannot be a parameter declaration,
    // the whole construct is a variable direct-initialization.
    let mut start = 0usize;
    let mut dp = 0i32;
    let mut db = 0i32;
    let mut dc = 0i32;
    let mut da = 0i32;
    let mut all_definitely_params = true;
    for idx in 0..=inner.len() {
        let at_end = idx == inner.len();
        if !at_end {
            match inner[idx].kind {
                K::LParen => dp += 1,
                K::RParen => dp -= 1,
                K::LBracket => db += 1,
                K::RBracket => db -= 1,
                K::LBrace => dc += 1,
                K::RBrace => dc -= 1,
                K::Lt if dp == 0 && db == 0 && dc == 0 => da += 1,
                K::Gt if dp == 0 && db == 0 && dc == 0 && da > 0 => da -= 1,
                _ => {}
            }
        }
        if at_end || (inner[idx].kind == K::Comma && dp == 0 && db == 0 && dc == 0 && da == 0) {
            let seg = &inner[start..idx];
            match classify_seg_as_param(seg, text) {
                ParamSeg::DefinitelyExpr => return false,
                ParamSeg::Ambiguous => all_definitely_params = false,
                ParamSeg::DefinitelyParam => {}
            }
            start = idx + 1;
        }
    }
    all_definitely_params
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamSeg {
    DefinitelyParam,
    DefinitelyExpr,
    Ambiguous,
}

fn classify_seg_as_param(seg: &[Token], text: &str) -> ParamSeg {
    if seg.is_empty() {
        return ParamSeg::DefinitelyExpr;
    }
    if seg.len() == 1 && seg[0].kind == K::Ellipsis {
        return ParamSeg::DefinitelyParam;
    }
    let first = &seg[0];
    // Leading literal, unary operator, or grouping paren `(Other())` -> expression.
    if matches!(first.kind, K::Number | K::String | K::Char | K::LBrace | K::LParen | K::Plus | K::Minus | K::Bang | K::Tilde | K::Star | K::Amp) {
        return ParamSeg::DefinitelyExpr;
    }
    if first.kind == K::Ident && matches!(first.text(text), "true" | "false" | "nullptr" | "this" | "new" | "sizeof") {
        return ParamSeg::DefinitelyExpr;
    }
    // Leading cv/elaborated type keyword or built-in type word -> definitely parameter declaration!
    if matches!(first.keyword, Kw::Const | Kw::Volatile | Kw::Struct | Kw::Class | Kw::Enum | Kw::Typename) {
        return ParamSeg::DefinitelyParam;
    }
    if first.kind == K::Ident && is_builtin_type_word(first.text(text)) {
        return ParamSeg::DefinitelyParam;
    }
    // Walk qualified identifier `ns::Type<T>` at start of `seg`.
    let mut k = 0usize;
    while k < seg.len() {
        if seg[k].kind == K::ColonColon {
            k += 1;
            continue;
        }
        if seg[k].kind == K::Ident && seg[k].keyword == Kw::None {
            k += 1;
            if k < seg.len() && seg[k].kind == K::Lt {
                if let Some(gt) = skip_targs_fwd(seg, k) {
                    k = gt + 1;
                } else {
                    return ParamSeg::DefinitelyExpr; // `<` comparison operator!
                }
            }
            if k < seg.len() && seg[k].kind == K::ColonColon {
                continue;
            }
            break;
        }
        break;
    }
    if k == 0 {
        return ParamSeg::DefinitelyExpr;
    }
    if k == seg.len() {
        // Bare `Ident` (`Widget x(o)` vs `Widget fn(Other)`): Stage 2 disambiguates!
        return ParamSeg::Ambiguous;
    }
    // Skip cv/ptr/ref qualifiers on a parameter type: `Other*`, `Other&`, `Other* p`, `Other const& r`
    let mut m = k;
    let mut had_type_suffix = false;
    let mut had_cv_or_rref = false;
    while m < seg.len()
        && (matches!(seg[m].kind, K::Star | K::Amp | K::AmpAmp)
            || matches!(seg[m].keyword, Kw::Const | Kw::Volatile))
    {
        had_type_suffix = true;
        if matches!(seg[m].keyword, Kw::Const | Kw::Volatile) || seg[m].kind == K::AmpAmp {
            had_cv_or_rref = true;
        }
        m += 1;
    }
    if m < seg.len() && seg[m].kind == K::Ident && seg[m].keyword == Kw::None {
        let after = m + 1;
        if after == seg.len() || matches!(seg[after].kind, K::Eq | K::LBracket) {
            // `a * b` / `a & b` could be binary exprs if `a` is a value; Stage 2 disambiguates.
            if m > k && !had_cv_or_rref && after == seg.len() {
                return ParamSeg::Ambiguous;
            }
            return ParamSeg::DefinitelyParam;
        }
    }
    if had_type_suffix && (m == seg.len() || seg[m].kind == K::Eq) {
        return ParamSeg::DefinitelyParam;
    }
    // `size_t = 0`: unnamed parameter with default argument vs assignment expr `x = 0`; Stage 2 disambiguates!
    if m == k && seg[k].kind == K::Eq {
        return ParamSeg::Ambiguous;
    }
    // `Other()` (empty parens after `Ident`): vexing parse if `Other` is a type, expression if `Other` is a function!
    if m == k && seg[k].kind == K::LParen && k + 2 == seg.len() && seg[k + 1].kind == K::RParen {
        return ParamSeg::Ambiguous;
    }
    ParamSeg::DefinitelyExpr
}

fn at_decl_statement_start(toks: &[Token], text: &str, q: usize, enc: EncInfo) -> bool {
    let mut k = q;
    while k > 0 {
        let prev = &toks[k - 1];
        if matches!(
            prev.keyword,
            Kw::Const
                | Kw::Volatile
                | Kw::Constexpr
                | Kw::Constinit
                | Kw::Static
                | Kw::Mutable
                | Kw::Inline
        ) || (prev.kind == K::Ident && matches!(prev.text(text), "thread_local" | "register"))
        {
            k -= 1;
            continue;
        }
        if prev.kind == K::RBracket
            && let Some(lb) = matching_back(toks, k - 1, K::LBracket, K::RBracket)
        {
            k = lb;
            continue;
        }
        if matches!(
            prev.keyword,
            Kw::Typedef | Kw::Extern | Kw::Using | Kw::Friend | Kw::Typename
        ) {
            return false;
        }
        return match prev.kind {
            K::Semi | K::LBrace | K::RBrace | K::Colon => true,
            K::LParen => enc.kind == KIND_CONTROL_PAREN,
            K::Ident => matches!(prev.text(text), "else" | "do"),
            _ => false,
        };
    }
    true
}

fn decl_init_end(toks: &[Token], start: usize) -> usize {
    let mut dp = 0i32;
    let mut db = 0i32;
    let mut dc = 0i32;
    let mut idx = start;
    while idx < toks.len() {
        let tok = &toks[idx];
        match tok.kind {
            K::Lt if dp == 0 && db == 0 && dc == 0 => {
                if let Some(gt) = skip_targs_fwd(toks, idx) {
                    idx = gt + 1;
                    continue;
                }
            }
            K::LParen => dp += 1,
            K::RParen => {
                if dp == 0 {
                    return idx;
                }
                dp -= 1;
            }
            K::LBracket => db += 1,
            K::RBracket => {
                if db == 0 {
                    return idx;
                }
                db -= 1;
            }
            K::LBrace => dc += 1,
            K::RBrace => {
                if dc == 0 {
                    return idx;
                }
                dc -= 1;
            }
            K::Comma | K::Semi if dp == 0 && db == 0 && dc == 0 => return idx,
            _ => {}
        }
        idx += 1;
    }
    toks.len()
}

fn rhs_starts_with_same_ctor(toks: &[Token], text: &str, expr_start: usize, expr_end: usize, class_name: &str) -> bool {
    if expr_start >= expr_end {
        return false;
    }
    let mut k = expr_start;
    while k < expr_end {
        if toks[k].kind == K::ColonColon {
            k += 1;
            continue;
        }
        if toks[k].kind == K::Ident && toks[k].keyword == Kw::None {
            let name = toks[k].text(text);
            let mut next = k + 1;
            if next < expr_end && toks[next].kind == K::Lt {
                if let Some(gt) = skip_targs_fwd(toks, next) {
                    next = gt + 1;
                }
            }
            if next < expr_end && toks[next].kind == K::ColonColon {
                k = next + 1;
                continue;
            }
            return name == class_name
                && next < expr_end
                && matches!(toks[next].kind, K::LParen | K::LBrace);
        }
        break;
    }
    false
}

/// Classify all construction sites whose type name is `toks[i]`.
pub(crate) fn classify_ctor_site(
    toks: &[Token],
    text: &str,
    i: usize,
    ctx: BracketCtx<'_>,
) -> CtorSites {
    if i >= toks.len() || toks[i].kind != K::Ident || toks[i].keyword != Kw::None {
        return CtorSites::Empty;
    }
    let q = qual_start(toks, i);
    if let Some(prev) = q.checked_sub(1).map(|p| &toks[p]) {
        if matches!(prev.kind, K::Tilde | K::Dot | K::Arrow) {
            return CtorSites::Empty;
        }
        if matches!(
            prev.keyword,
            Kw::Class
                | Kw::Struct
                | Kw::Union
                | Kw::Enum
                | Kw::Namespace
                | Kw::Using
                | Kw::Typedef
                | Kw::Friend
                | Kw::Typename
                | Kw::Explicit
                | Kw::Virtual
        ) {
            return CtorSites::Empty;
        }
    }

    let site_targs = if toks.get(i + 1).map(|t| t.kind) == Some(K::Lt) {
        skip_targs_fwd(toks, i + 1).map(|gt| (i + 1, gt))
    } else {
        None
    };
    let end_tok = site_targs.map_or(i, |(_, gt)| gt);

    // 1. `new` / placement `new`: `new Widget`, `new Widget(1)`, `new (buf) Widget{2}`
    if preceded_by_new(toks, text, q) {
        let mut after = end_tok + 1;
        while after < toks.len() && matches!(toks[after].keyword, Kw::Const | Kw::Volatile) {
            after += 1;
        }
        if toks.get(after).map(|t| t.kind) == Some(K::Star) {
            return CtorSites::Empty; // `new Widget*` allocates a pointer, not a Widget
        }
        return match toks.get(after).map(|t| t.kind) {
            Some(K::LParen) => match matching_fwd(toks, after) {
                Some(close) => CtorSites::One(CtorSite::Direct {
                    targs: site_targs,
                    parens: Some((after, close)),
                    braced: false,
                    allow_explicit: true,
                }),
                None => CtorSites::Empty,
            },
            Some(K::LBrace) => match matching_fwd(toks, after) {
                Some(close) => CtorSites::One(CtorSite::Direct {
                    targs: site_targs,
                    parens: Some((after, close)),
                    braced: true,
                    allow_explicit: true,
                }),
                None => CtorSites::Empty,
            },
            _ => CtorSites::One(CtorSite::Direct {
                targs: site_targs,
                parens: None,
                braced: false,
                allow_explicit: true,
            }),
        };
    }

    // 2. Inside `<...>` template argument list: value `static_cast<T>(expr)` or forwarding calls.
    if let Some((lt, gt, arg_idx)) = enclosing_template_args(toks, q, end_tok) {
        if arg_idx == 0
            && end_tok + 1 == gt
            && lt >= 1
            && toks[lt - 1].kind == K::Ident
            && toks[lt - 1].text(text) == "static_cast"
            && toks[lt + 1..q].iter().all(|t| matches!(t.keyword, Kw::Const | Kw::Volatile))
            && toks.get(gt + 1).map(|t| t.kind) == Some(K::LParen)
            && let Some(close) = matching_fwd(toks, gt + 1)
        {
            return CtorSites::One(CtorSite::Direct {
                targs: site_targs,
                parens: Some((gt + 1, close)),
                braced: false,
                allow_explicit: true,
            });
        }
        return match classify_forwarding(toks, text, q, end_tok, site_targs, lt, gt, arg_idx) {
            Some(fwd) => CtorSites::One(fwd),
            None => CtorSites::Empty,
        };
    }

    let enc = enc_info(toks, text, i, ctx);

    // 3. Direct functional-cast / temporary / member-initializer: `Widget(1)`, `Widget{1}`, `: Base(1)`
    if let Some(next_kind @ (K::LParen | K::LBrace)) = toks.get(end_tok + 1).map(|t| t.kind) {
        if in_base_or_enum_header(toks, q)
            || is_declarator_parens(toks, end_tok + 1)
            || is_ctor_decl_or_def(toks, text, i, q, end_tok + 1, enc)
        {
            return CtorSites::Empty;
        }
        if let Some(close) = matching_fwd(toks, end_tok + 1) {
            return CtorSites::One(CtorSite::Direct {
                targs: site_targs,
                parens: Some((end_tok + 1, close)),
                braced: next_kind == K::LBrace,
                allow_explicit: true,
            });
        }
        return CtorSites::Empty;
    }

    // 4. Variable / declarator-list construction: `Widget w;`, `Widget const w(1);`, `Widget a, b(1), *p;`
    if enc.kind == KIND_OTHER_PAREN {
        return CtorSites::Empty; // Function/lambda/catch parameter list
    }

    let mut d = end_tok + 1;
    while d < toks.len() && matches!(toks[d].keyword, Kw::Const | Kw::Volatile) {
        d += 1;
    }
    if d >= toks.len() {
        return CtorSites::Empty;
    }
    // Fast exit for single pointer/reference mentions like `const Widget& r = x;` when there is no `,`
    if !matches!(toks[d].kind, K::Ident | K::Star | K::Amp | K::AmpAmp) {
        return CtorSites::Empty;
    }
    if !at_decl_statement_start(toks, text, q, enc) {
        return CtorSites::Empty;
    }

    let class_name = toks[i].text(text);
    let in_control = enc.kind == KIND_CONTROL_PAREN;
    let in_record = enc.kind == KIND_RECORD_BRACE;
    let mut out = CtorSites::Empty;

    loop {
        let mut ptr_or_ref = false;
        while d < toks.len()
            && (matches!(toks[d].kind, K::Star | K::Amp | K::AmpAmp)
                || matches!(toks[d].keyword, Kw::Const | Kw::Volatile))
        {
            if matches!(toks[d].kind, K::Star | K::Amp | K::AmpAmp) {
                ptr_or_ref = true;
            }
            d += 1;
        }
        if d >= toks.len() || toks[d].kind != K::Ident || toks[d].keyword != Kw::None {
            break;
        }
        let name_idx = d;
        let after = name_idx + 1;
        let Some(after_tok) = toks.get(after) else { break };

        let next_pos = if ptr_or_ref {
            // Skip pointer/reference declarator initializer without emitting a CtorSite.
            match after_tok.kind {
                K::Comma | K::Semi => after,
                K::Eq => decl_init_end(toks, after + 1),
                K::LParen | K::LBrace | K::LBracket => {
                    match matching_fwd(toks, after) {
                        Some(c) => c + 1,
                        None => break,
                    }
                }
                _ => break,
            }
        } else {
            match after_tok.kind {
                K::Semi | K::Comma => {
                    if !in_record {
                        out.push(CtorSite::Direct {
                            targs: site_targs,
                            parens: None,
                            braced: false,
                            allow_explicit: true,
                        });
                    }
                    after
                }
                K::RParen if in_control => {
                    out.push(CtorSite::Direct {
                        targs: site_targs,
                        parens: None,
                        braced: false,
                        allow_explicit: true,
                    });
                    break;
                }
                K::LBracket => {
                    let Some(rb) = matching_fwd(toks, after) else { break };
                    let empty_unsized = rb == after + 1;
                    let mut pos = rb + 1;
                    if toks.get(pos).map(|t| t.kind) == Some(K::Eq) {
                        pos = decl_init_end(toks, pos + 1);
                        out.push(CtorSite::Direct {
                            targs: site_targs,
                            parens: None,
                            braced: false,
                            allow_explicit: true,
                        });
                    } else if !in_record && !empty_unsized {
                        out.push(CtorSite::Direct {
                            targs: site_targs,
                            parens: None,
                            braced: false,
                            allow_explicit: true,
                        });
                    }
                    pos
                }
                K::LBrace => {
                    let Some(close) = matching_fwd(toks, after) else { break };
                    out.push(CtorSite::Direct {
                        targs: site_targs,
                        parens: Some((after, close)),
                        braced: true,
                        allow_explicit: true,
                    });
                    close + 1
                }
                K::LParen => {
                    let Some(close) = matching_fwd(toks, after) else { break };
                    let post = toks.get(close + 1).map(|t| t.kind);
                    let valid_end = matches!(post, Some(K::Semi | K::Comma))
                        || (in_control && post == Some(K::RParen));
                    // C++ forbids parenthesized default member initializers in class bodies (`[class.mem]`).
                    if !in_record && valid_end && !is_definitely_param_clause(toks, text, after, close) {
                        out.push(CtorSite::Direct {
                            targs: site_targs,
                            parens: Some((after, close)),
                            braced: false,
                            allow_explicit: true,
                        });
                    }
                    close + 1
                }
                K::Eq => {
                    if toks.get(after + 1).map(|t| t.kind) == Some(K::LBrace) {
                        let Some(close) = matching_fwd(toks, after + 1) else { break };
                        out.push(CtorSite::Direct {
                            targs: site_targs,
                            parens: Some((after + 1, close)),
                            braced: true,
                            allow_explicit: false,
                        });
                        close + 1
                    } else {
                        let end = decl_init_end(toks, after + 1);
                        if !rhs_starts_with_same_ctor(toks, text, after + 1, end, class_name) {
                            out.push(CtorSite::CopyInit {
                                targs: site_targs,
                                expr_start: after + 1,
                                expr_end: end,
                            });
                        }
                        end
                    }
                }
                _ => break, // e.g. `:` in range-for `for (Widget w : rng)` or bitfield
            }
        };

        if toks.get(next_pos).map(|t| t.kind) == Some(K::Comma) {
            d = next_pos + 1;
        } else {
            break;
        }
    }

    out
}

/// Whether `toks[i]` (an identifier preceded by `~`) is an explicit destructor call
/// (`p->~Widget()`, `w.~Widget()`, `p->ns::Widget::~Widget()`, `p->~Widget<int>()`),
/// as opposed to a destructor declaration/definition or unary bitwise complement.
pub(crate) fn is_destructor_call(
    toks: &[Token],
    text: &str,
    i: usize,
    ctx: BracketCtx<'_>,
) -> bool {
    if i == 0 || i >= toks.len() || toks[i - 1].kind != K::Tilde {
        return false;
    }
    if toks[i].kind != K::Ident || toks[i].keyword != Kw::None {
        return false;
    }
    let end_tok = if toks.get(i + 1).map(|t| t.kind) == Some(K::Lt) {
        match skip_targs_fwd(toks, i + 1) {
            Some(gt) => gt,
            None => return false,
        }
    } else {
        i
    };
    let open = end_tok + 1;
    if toks.get(open).map(|t| t.kind) != Some(K::LParen) {
        return false;
    }
    let Some(close) = matching_fwd(toks, open) else { return false };
    let empty_or_void = close == open + 1
        || (close == open + 2 && toks[open + 1].kind == K::Ident && toks[open + 1].text(text) == "void");
    if !empty_or_void {
        return false;
    }

    let tilde = i - 1;
    if tilde == 0 {
        return false;
    }
    match toks[tilde - 1].kind {
        K::Dot | K::Arrow => true,
        K::ColonColon => {
            // Walk back across `ns::Widget::` before `~Widget()`
            let mut q = tilde;
            while q > 0 && toks[q - 1].kind == K::ColonColon {
                q -= 1;
                if q == 0 {
                    break;
                }
                let mut p = q - 1;
                if toks[p].kind == K::Gt {
                    let Some(lt) = skip_targs_back(toks, p) else { break };
                    if lt == 0 {
                        break;
                    }
                    p = lt - 1;
                }
                if toks[p].kind == K::Ident && toks[p].keyword == Kw::None {
                    q = p;
                } else {
                    break;
                }
            }
            if q > 0 && matches!(toks[q - 1].kind, K::Dot | K::Arrow) {
                return true;
            }
            // `Base::~Base();` inside a function/method body (not an out-of-line definition `{` / `= default`)
            let enc = enc_info(toks, text, i, ctx);
            enc.open.is_some()
                && enc.kind != KIND_RECORD_BRACE
                && toks.get(close + 1).map(|t| t.kind) == Some(K::Semi)
        }
        _ => false,
    }
}

/// If `offset` lands on `'~'` immediately before a destructor identifier (`~Widget`),
/// return the index of `"Widget"` — rejecting unary bitwise `~` expressions like `return ~flags(1);`.
pub(crate) fn dtor_ident_at(toks: &[Token], text: &str, offset: u32) -> Option<usize> {
    let idx = toks.partition_point(|t| t.end() <= offset);
    for k in [idx, idx.wrapping_sub(1)] {
        let Some(t) = toks.get(k) else { continue };
        if t.kind == K::Tilde && t.start <= offset && offset <= t.end() {
            let ident_idx = k + 1;
            let ident = toks.get(ident_idx)?;
            if ident.kind != K::Ident || ident.keyword != Kw::None {
                return None;
            }
            let end_tok = if toks.get(ident_idx + 1).map(|x| x.kind) == Some(K::Lt) {
                skip_targs_fwd(toks, ident_idx + 1)?
            } else {
                ident_idx
            };
            let open = end_tok + 1;
            if toks.get(open).map(|x| x.kind) != Some(K::LParen) {
                return None;
            }
            let close = matching_fwd(toks, open)?;
            let empty_or_void = close == open + 1
                || (close == open + 2 && toks[open + 1].kind == K::Ident && toks[open + 1].text(text) == "void");
            if !empty_or_void {
                return None;
            }
            if is_destructor_call(toks, text, ident_idx, BracketCtx::Single) {
                return Some(ident_idx);
            }
            let is_decl_ctx = k == 0 || {
                let prev = &toks[k - 1];
                matches!(prev.kind, K::LBrace | K::Semi | K::RBrace | K::RBracket | K::Colon | K::ColonColon)
                    || matches!(prev.keyword, Kw::Virtual | Kw::Inline | Kw::Constexpr | Kw::Friend)
            };
            if is_decl_ctx {
                return Some(ident_idx);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::sig_tokens;

    fn sites_at(src: &str, needle: &str, nth: usize) -> Vec<CtorSite> {
        let toks = sig_tokens(src);
        let eb = EnclosingBrackets::build(&toks, src);
        let idx = find_ident_tok(&toks, src, needle, nth);
        let file_res = classify_ctor_site(&toks, src, idx, BracketCtx::File(&eb));
        let single_res = classify_ctor_site(&toks, src, idx, BracketCtx::Single);
        assert_eq!(file_res, single_res, "File vs Single mismatch on `{needle}` in `{src}`");
        file_res.as_slice().to_vec()
    }

    fn find_ident_tok(toks: &[Token], src: &str, needle: &str, nth: usize) -> usize {
        let mut start = 0usize;
        for step in 0..=nth {
            let rel = src[start..].find(needle).unwrap_or_else(|| panic!("missing `{needle}` in `{src}`"));
            let byte = (start + rel) as u32;
            if let Some(i) = toks.iter().position(|t| t.kind == K::Ident && t.start == byte) {
                start = start + rel + 1;
                if step == nth {
                    return i;
                }
            } else {
                panic!("needle `{needle}` at {byte} does not start on an Ident token in `{src}`");
            }
        }
        unreachable!()
    }

    #[test]
    fn variable_default_direct_brace_and_copy_init() {
        let src = r#"
            void f() {
                Widget a;
                Widget arr[4];
                Widget b(1, 2);
                Widget c{1, 2};
                Widget d{};
                Widget e = {1, 2};
                Widget g = 42;
                ns::Widget const h(9);
            }
        "#;
        assert_eq!(sites_at(src, "Widget a", 0), [CtorSite::Direct { targs: None, parens: None, braced: false, allow_explicit: true }]);
        assert_eq!(sites_at(src, "Widget arr", 0), [CtorSite::Direct { targs: None, parens: None, braced: false, allow_explicit: true }]);
        assert!(matches!(sites_at(src, "Widget b", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Widget c", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: true, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Widget d", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: true, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Widget e", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: true, allow_explicit: false, .. }]));
        assert!(matches!(sites_at(src, "Widget g", 0).as_slice(), [CtorSite::CopyInit { targs: None, .. }]));
        assert!(matches!(sites_at(src, "Widget const h", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
    }

    #[test]
    fn declarator_lists_extract_only_value_declarators() {
        let src = "void f() { Widget a, b(1), *p, &r = a, c{2}; }";
        let got = sites_at(src, "Widget", 0);
        assert_eq!(got.len(), 3, "expected a, b(1), c{{2}}: {got:?}");
        assert!(matches!(got[0], CtorSite::Direct { parens: None, braced: false, .. }));
        assert!(matches!(got[1], CtorSite::Direct { parens: Some(_), braced: false, .. }));
        assert!(matches!(got[2], CtorSite::Direct { parens: Some(_), braced: true, .. }));
    }

    #[test]
    fn functional_cast_new_placement_new_and_member_init() {
        let src = r#"
            struct Derived : Base {
                Derived() : Base(1) {}
                Derived(int) : Derived() {}
            };
            void f(void* buf) {
                auto x = Widget(1);
                auto y = Widget{1, 2};
                auto p1 = new Widget;
                auto p2 = new Widget(1);
                auto p3 = new (buf) ns::Widget{2};
                auto p4 = new Box<int>(3);
                auto bad = new Widget*(nullptr);
            }
        "#;
        assert!(matches!(sites_at(src, "Base(1)", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Derived() {}", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Widget(1);", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
        assert!(matches!(sites_at(src, "Widget{1, 2}", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: true, allow_explicit: true, .. }]));
        assert_eq!(sites_at(src, "Widget;", 0), [CtorSite::Direct { targs: None, parens: None, braced: false, allow_explicit: true }]);
        assert!(matches!(sites_at(src, "Widget(1);\n                auto p3", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, .. }]));
        assert!(matches!(sites_at(src, "Widget{2}", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: true, .. }]));
        assert!(matches!(sites_at(src, "Box<int>(3)", 0).as_slice(), [CtorSite::Direct { targs: Some(_), parens: Some(_), .. }]));
        assert!(sites_at(src, "Widget*(nullptr)", 0).is_empty());
    }

    #[test]
    fn control_heads_vs_parameter_lists_and_vexing_parse() {
        let src = r#"
            Widget global_fn();
            Widget global_fn2(int x);
            struct Holder {
                Widget field;
                Widget();
                Widget(int a);
            };
            Widget::Widget() {}
            void f(Widget param, Widget arr[]) {
                Widget vex1();
                Widget vex_void(void);
                for (Widget w1(1); ; ) {}
                if (Widget w2{1}; true) {}
                while (Widget w3(1)) {}
                for (Widget w4 : items) {}
            }
        "#;
        assert!(sites_at(src, "Widget global_fn()", 0).is_empty());
        assert!(sites_at(src, "Widget global_fn2", 0).is_empty());
        assert!(sites_at(src, "Widget field", 0).is_empty());
        assert!(sites_at(src, "Widget();", 0).is_empty());
        assert!(sites_at(src, "Widget(int a);", 0).is_empty());
        assert!(sites_at(src, "Widget::Widget", 0).is_empty());
        assert!(sites_at(src, "Widget() {}", 0).is_empty());
        assert!(sites_at(src, "Widget param", 0).is_empty());
        assert!(sites_at(src, "Widget arr[]", 0).is_empty());
        assert!(sites_at(src, "Widget vex1()", 0).is_empty());
        assert!(sites_at(src, "Widget vex_void", 0).is_empty());
        assert_eq!(sites_at(src, "Widget w1(1)", 0).len(), 1);
        assert_eq!(sites_at(src, "Widget w2{1}", 0).len(), 1);
        assert_eq!(sites_at(src, "Widget w3(1)", 0).len(), 1);
        assert!(sites_at(src, "Widget w4", 0).is_empty());
    }

    #[test]
    fn rejects_pure_type_syntax_and_casts_accepts_forwarding() {
        let src = r#"
            struct Sub : public Widget {};
            using Alias = Widget;
            typedef Widget W2;
            void f(Widget* p, const Widget& r) {
                fn<Widget()> g;
                Widget (*fp)();
                auto c1 = static_cast<Widget>(*r);
                auto c1_ptr = static_cast<Widget*>(p);
                auto c2 = dyn_cast<Widget>(p);
                auto m1 = std::make_unique<Widget>(1, 2);
                auto m2 = std::allocate_shared<Box<int>>(alloc, 3);
            }
        "#;
        assert!(sites_at(src, "Widget {}", 0).is_empty());
        assert!(sites_at(src, "Widget;", 0).is_empty());
        assert!(sites_at(src, "Widget W2", 0).is_empty());
        assert!(sites_at(src, "Widget* p", 0).is_empty());
        assert!(sites_at(src, "Widget& r", 0).is_empty());
        assert!(sites_at(src, "Widget()>", 0).is_empty());
        assert!(sites_at(src, "Widget (*fp)", 0).is_empty());
        assert!(matches!(sites_at(src, "Widget>(*r)", 0).as_slice(), [CtorSite::Direct { parens: Some(_), braced: false, allow_explicit: true, .. }]));
        assert!(sites_at(src, "Widget*>(p)", 0).is_empty());
        assert!(sites_at(src, "Widget>(p)", 0).is_empty());
        assert!(matches!(sites_at(src, "Widget>(1, 2)", 0).as_slice(), [CtorSite::Forwarding { type_arg_index: 0, site_targs: None, .. }]));
        assert!(matches!(sites_at(src, "Box<int>>(alloc, 3)", 0).as_slice(), [CtorSite::Forwarding { type_arg_index: 0, site_targs: Some(_), .. }]));
    }

    #[test]
    fn explicit_destructor_calls_and_tilde_cursor() {
        let src = r#"
            struct Widget { ~Widget(); };
            Widget::~Widget() {}
            void f(Widget* p, Widget& r, int mask) {
                p->~Widget();
                r.~Widget();
                p->ns::Widget::~Widget();
                p->~Box<int>();
                int x = ~mask;
                auto y = ~Widget();
            }
        "#;
        let toks = sig_tokens(src);
        let eb = EnclosingBrackets::build(&toks, src);
        let check = |needle: &str, nth: usize| {
            let i = find_ident_tok(&toks, src, needle, nth);
            let a = is_destructor_call(&toks, src, i, BracketCtx::File(&eb));
            let b = is_destructor_call(&toks, src, i, BracketCtx::Single);
            assert_eq!(a, b);
            a
        };
        assert!(!check("Widget(); }", 0), "in-class ~Widget() decl");
        assert!(!check("Widget() {}", 0), "out-of-line ~Widget() def");
        assert!(check("Widget();\n                r", 0), "p->~Widget()");
        assert!(check("Widget();\n                p->ns", 0), "r.~Widget()");
        assert!(check("Widget();\n                p->~Box", 0), "p->ns::Widget::~Widget()");
        assert!(check("Box<int>()", 0), "p->~Box<int>()");
        assert!(!check("mask;", 0), "~mask");
        assert!(!check("Widget();\n            }", 0), "unary ~Widget() expr");

        let tilde_byte = src.find("~Widget(); }").unwrap() as u32;
        let stepped = dtor_ident_at(&toks, src, tilde_byte).expect("stepped past ~");
        assert_eq!(toks[stepped].text(src), "Widget");

        let unary_tilde = src.find("~Widget();\n            }").unwrap() as u32;
        assert_eq!(dtor_ident_at(&toks, src, unary_tilde), None, "unary ~Widget() must not step");
    }
}
