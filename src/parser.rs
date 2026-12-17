//! Tolerant declaration scanner.
//!
//! Consumes the preprocessor's token stream and records high-level
//! declarations into a [`SymbolDb`]. It never tries to understand function
//! bodies, initializers or annotation macros (`UCLASS(...)`,
//! `GENERATED_BODY()`): those become [`OpaqueTokenBlock`]s (token index
//! ranges) that later phases can expand without touching this parser.
//!
//! Policy: speed and robustness over C++ correctness. Anything that does not
//! look like a declaration is skipped to the next `;` or balanced `}`, and
//! every loop iteration consumes at least one token, so malformed input can
//! neither hang nor panic.

use crate::base::ids::Idx;
use crate::lexer::{Keyword as Kw, TokenKind as K};
use crate::pp::{PpOutput, PpToken};
use crate::symbols::{Access, BaseEdge, FileId, NameId, Signature, Symbol, SymbolDb, SymbolFlags, SymbolId, SymbolKind};

/// Nesting deeper than this is skipped as opaque to bound recursion.
const MAX_DEPTH: u32 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpaqueKind {
    /// `{ ... }` of a function, including constructor initializer lists' body.
    Body,
    /// `UCLASS(...)`, `UPROPERTY(...)`, `GENERATED_BODY()`: attaches to the
    /// next declaration (`owner`).
    Annotation,
    /// A statement-like macro call (`DECLARE_LOG_CATEGORY_EXTERN(...);`).
    Macro,
    /// Nesting too deep to scan.
    Skipped,
}

/// A run of tokens the parser deliberately did not interpret: indices into
/// [`PpOutput::tokens`], half-open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpaqueTokenBlock {
    pub kind: OpaqueKind,
    pub start: u32,
    pub end: u32,
    pub owner: Option<SymbolId>,
}

#[derive(Default)]
pub struct ParseOutput {
    pub opaque: Vec<OpaqueTokenBlock>,
    /// Times the parser had to skip input it could not make sense of.
    pub recoveries: u32,
    /// Token indices of closing `}` of `class`/`struct`/`union`/`enum` definitions.
    pub type_def_closes: Vec<u32>,
}

impl ParseOutput {
    pub fn clear(&mut self) {
        self.opaque.clear();
        self.recoveries = 0;
        self.type_def_closes.clear();
    }
}

/// Parses the preprocessed main file `src` into `db` (symbols belong to `file`).
/// Qualified definitions (`void Foo::bar() {}`) are recorded in
/// [`SymbolDb::out_of_line`] for the hierarchy pass to resolve.
pub fn parse(out: &PpOutput, src: &str, db: &mut SymbolDb, file: FileId, res: &mut ParseOutput) {
    res.clear();
    let mut p = Parser {
        out,
        src,
        t: &out.tokens,
        i: 0,
        db,
        file,
        res,
        scopes: vec![Scope { sym: None, record: false, access: Access::Public, name: None }],
        pending: Vec::new(),
        tmpl: false,
        anon: 0,
        in_fn_body: 0,
        scratch: String::new(),
    };
    p.scope_body(0, true);
    p.add_macros();
}

impl Parser<'_> {
    /// Active `#define`s of the main file become file-scope macro symbols.
    fn add_macros(&mut self) {
        for d in &self.out.defines {
            if d.undef {
                continue;
            }
            let (a, b) = (d.name_loc as usize, (d.name_loc + d.name_len) as usize);
            let Some(name) = self.src.get(a..b) else { continue };
            let id = self.db.intern(name);
            let sym = Symbol::new(id, SymbolKind::Macro, self.file, d.name_loc).with_extent(d.name_loc, d.name_loc + d.name_len);
            self.db.add_symbol(sym);
        }
    }
}

struct Scope {
    sym: Option<SymbolId>,
    record: bool,
    access: Access,
    name: Option<NameId>,
}

struct Parser<'a> {
    out: &'a PpOutput,
    src: &'a str,
    t: &'a [PpToken],
    i: usize,
    db: &'a mut SymbolDb,
    file: FileId,
    res: &'a mut ParseOutput,
    scopes: Vec<Scope>,
    /// Indices into `res.opaque` of annotations waiting for their declaration.
    pending: Vec<u32>,
    tmpl: bool,
    /// Nesting depth of unnamed namespaces around the current position.
    anon: u32,
    /// Nesting depth of function bodies currently being scanned for local records.
    in_fn_body: u32,
    scratch: String,
}

fn is_all_caps(s: &str) -> bool {
    s.len() >= 2 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') && s.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_record_attr(s: &str) -> bool {
    matches!(s, "__declspec" | "__attribute__" | "alignas" | "_Alignas" | "__pragma")
}

impl<'a> Parser<'a> {
    #[inline]
    fn k(&self, i: usize) -> Option<K> {
        self.t.get(i).map(|t| t.kind)
    }

    #[inline]
    fn kw(&self, i: usize) -> Kw {
        self.t.get(i).map_or(Kw::None, |t| if t.kind == K::Keyword { t.keyword } else { Kw::None })
    }

    #[inline]
    fn txt(&self, i: usize) -> &'a str {
        self.out.text(&self.t[i], self.src)
    }

    /// `i` is an opener; returns the index just past its match (or the end).
    fn skip_balanced(&self, i: usize) -> usize {
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            match self.t[j].kind {
                K::LParen | K::LBracket | K::LBrace => depth += 1,
                K::RParen | K::RBracket | K::RBrace => {
                    depth -= 1;
                    if depth <= 0 {
                        return j + 1;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        j
    }

    /// `i` is a `<`; returns just past the matching `>`. Gives up at `;` or an
    /// unmatched `}` (a comparison, not a template list).
    fn skip_angles(&self, i: usize) -> usize {
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            match self.t[j].kind {
                K::Lt => depth += 1,
                K::Gt => {
                    depth -= 1;
                    if depth == 0 {
                        return j + 1;
                    }
                }
                K::LParen | K::LBracket | K::LBrace => {
                    j = self.skip_balanced(j);
                    continue;
                }
                K::Semi | K::RBrace => return j,
                _ => {}
            }
            j += 1;
        }
        j
    }

    /// `open` is a `(`: true when it starts `(Class::*name)`, a pointer-to-member declarator.
    fn member_ptr_declarator(&self, open: usize) -> bool {
        let mut k = open + 1;
        while k < self.t.len() {
            match self.t[k].kind {
                K::Ident | K::ColonColon => k += 1,
                K::Lt => k = self.skip_angles(k),
                _ => break,
            }
        }
        k > open + 1 && self.k(k - 1) == Some(K::ColonColon) && matches!(self.k(k), Some(K::Star | K::Amp | K::AmpAmp))
    }

    /// From `i`, the index of the next top-level `;` (not consumed), `,` or `}`.
    /// Template argument lists (`is_same_v<A, B>`) are skipped whole so their
    /// commas don't look like more declarators.
    fn skip_initializer(&self, mut j: usize) -> usize {
        while j < self.t.len() {
            match self.t[j].kind {
                K::Semi | K::Comma | K::RBrace => return j,
                K::LParen | K::LBracket | K::LBrace => j = self.skip_balanced(j),
                K::Lt if j > 0 && self.t[j - 1].kind == K::Ident => {
                    let e = self.skip_angles(j);
                    // Unclosed means a comparison, not a template list.
                    j = if e > j + 1 && self.t[e - 1].kind == K::Gt { e } else { j + 1 };
                }
                _ => j += 1,
            }
        }
        j
    }

    /// Skips a malformed declaration: through the next `;`, or a balanced block.
    fn recover(&mut self, mut j: usize) -> usize {
        self.res.recoveries += 1;
        while j < self.t.len() {
            match self.t[j].kind {
                K::Semi => return j + 1,
                K::RBrace => return j,
                K::LBrace => return self.skip_balanced(j),
                K::LParen | K::LBracket => j = self.skip_balanced(j),
                _ => j += 1,
            }
        }
        j
    }

    fn opaque(&mut self, kind: OpaqueKind, start: usize, end: usize, owner: Option<SymbolId>) -> u32 {
        self.res.opaque.push(OpaqueTokenBlock { kind, start: start as u32, end: end as u32, owner });
        self.res.opaque.len() as u32 - 1
    }

    fn extent(&self, start: usize, end: usize) -> (u32, u32) {
        let s = self.t[start.min(self.t.len() - 1)].loc;
        let last = &self.t[end.clamp(1, self.t.len()) - 1];
        (s, (last.loc + last.len).max(s))
    }

    fn add(&mut self, kind: SymbolKind, name: NameId, name_tok: usize, start: usize, end: usize, mut flags: SymbolFlags) -> SymbolId {
        let scope = self.scopes.last().expect("scope stack is never empty");
        let (parent, access) = (scope.sym, scope.access);
        if std::mem::take(&mut self.tmpl) {
            flags.insert(SymbolFlags::TEMPLATE);
        }
        if self.anon > 0 {
            flags.insert(SymbolFlags::INTERNAL);
        }
        let (a, b) = self.extent(start, end);
        let sym = Symbol::new(name, kind, self.file, self.t[name_tok].loc)
            .with_parent(parent)
            .with_access(access)
            .with_flags(flags)
            .with_extent(a, b);
        let id = self.db.add_symbol(sym);
        let macro_name = self.t[name_tok].from_macro()
            || (kind == SymbolKind::Destructor && self.t.get(name_tok + 1).is_some_and(|t| t.from_macro()));
        if macro_name {
            self.db.mark_macro_name(id);
        }
        for idx in self.pending.drain(..) {
            self.res.opaque[idx as usize].owner = Some(id);
        }
        id
    }

    fn set_extent_end(&mut self, id: SymbolId, end_tok: usize) {
        let (_, e) = self.extent(end_tok, end_tok + 1);
        let s = self.db.symbol_mut(id);
        s.extent_end = e.max(s.extent_start);
    }

    // ---------------------------------------------------------------- scopes

    /// Parses declarations until the scope's closing `}` (not consumed) or EOF.
    fn scope_body(&mut self, depth: u32, top: bool) {
        while self.i < self.t.len() {
            if self.t[self.i].kind == K::RBrace {
                if top {
                    self.i += 1;
                    self.res.recoveries += 1;
                    continue;
                }
                break;
            }
            let before = self.i;
            self.decl(depth);
            if self.i <= before {
                self.i = before + 1;
                self.res.recoveries += 1;
            }
        }
        self.pending.clear();
    }

    /// Runs `scope_body` for a `{`-delimited body at `self.i` (the `{`).
    fn braced_scope(&mut self, depth: u32, scope: Scope) -> Option<usize> {
        if depth >= MAX_DEPTH {
            let end = self.skip_balanced(self.i);
            self.opaque(OpaqueKind::Skipped, self.i, end, None);
            let close = (end > self.i && self.k(end - 1) == Some(K::RBrace)).then_some(end - 1);
            self.i = end;
            return close;
        }
        self.i += 1;
        self.scopes.push(scope);
        self.scope_body(depth + 1, false);
        self.scopes.pop();
        if self.k(self.i) == Some(K::RBrace) {
            let close = self.i;
            self.i += 1;
            Some(close)
        } else {
            None
        }
    }

    fn decl(&mut self, depth: u32) {
        let i = self.i;
        match self.k(i) {
            Some(K::Semi) => {
                self.i += 1;
                self.tmpl = false;
            }
            Some(K::Keyword) => match self.t[i].keyword {
                Kw::Namespace => self.namespace(depth),
                Kw::Inline if self.kw(i + 1) == Kw::Namespace => {
                    self.i += 1;
                    self.namespace(depth);
                }
                Kw::Extern if self.k(i + 1) == Some(K::String) => {
                    if self.k(i + 2) == Some(K::LBrace) {
                        self.i += 2;
                        self.braced_scope(depth, Scope { sym: self.cur_sym(), record: false, access: Access::Public, name: None });
                    } else {
                        self.i += 2;
                    }
                }
                Kw::Template => {
                    if self.k(i + 1) == Some(K::Lt) {
                        self.i = self.skip_angles(i + 1);
                        self.tmpl = true;
                    } else {
                        // Explicit instantiation: `template class X<int>;`
                        self.i = self.recover(i);
                        self.res.recoveries -= 1;
                    }
                }
                Kw::Using => self.using_decl(),
                Kw::Typedef => self.typedef_decl(depth),
                Kw::Public | Kw::Private | Kw::Protected if self.k(i + 1) == Some(K::Colon) => {
                    let a = match self.t[i].keyword {
                        Kw::Public => Access::Public,
                        Kw::Protected => Access::Protected,
                        _ => Access::Private,
                    };
                    if let Some(s) = self.scopes.last_mut().filter(|s| s.record) {
                        s.access = a;
                    }
                    self.i += 2;
                }
                Kw::Friend => self.i = self.recover(i + 1),
                Kw::Class | Kw::Struct | Kw::Union => {
                    if !self.record(depth, false, false) {
                        self.generic(depth);
                    }
                }
                Kw::Enum => {
                    if !self.enum_decl(false) {
                        self.generic(depth);
                    }
                }
                _ => self.generic(depth),
            },
            Some(K::Ident) if self.txt(i) == "static_assert" => {
                let end = if self.k(i + 1) == Some(K::LParen) { self.skip_balanced(i + 1) } else { i + 1 };
                self.i = if self.k(end) == Some(K::Semi) { end + 1 } else { end };
            }
            Some(K::LBracket | K::Ident) if !(self.k(i) == Some(K::Ident) && self.k(i + 1) == Some(K::LParen) && is_all_caps(self.txt(i))) => {
                let mut j = i;
                loop {
                    match self.k(j) {
                        Some(K::LBracket) => j = self.skip_balanced(j),
                        Some(K::Ident) if self.k(j + 1) == Some(K::LParen) => j = self.skip_balanced(j + 1),
                        Some(K::Ident) => j += 1,
                        _ => break,
                    }
                }
                if j > i {
                    match self.kw(j) {
                        Kw::Class | Kw::Struct | Kw::Union => {
                            self.i = j;
                            if self.record(depth, false, false) {
                                return;
                            }
                            self.i = i;
                        }
                        Kw::Enum => {
                            self.i = j;
                            if self.enum_decl(false) {
                                return;
                            }
                            self.i = i;
                        }
                        _ => {}
                    }
                }
                self.generic(depth);
            }
            Some(K::Hash | K::HashHash) => self.i += 1,
            _ => self.generic(depth),
        }
    }

    fn cur_sym(&self) -> Option<SymbolId> {
        self.scopes.last().and_then(|s| s.sym)
    }

    fn namespace(&mut self, depth: u32) {
        let start = self.i;
        let mut j = start + 1;
        let mut names: Vec<usize> = Vec::new();
        loop {
            match self.k(j) {
                Some(K::LBracket) => j = self.skip_balanced(j),
                Some(K::Ident) if self.k(j + 1) == Some(K::LParen) => j = self.skip_balanced(j + 1),
                Some(K::Ident) => {
                    names.push(j);
                    j += 1;
                }
                Some(K::ColonColon) => j += 1,
                Some(K::Keyword) if self.kw(j) == Kw::Inline => j += 1,
                _ => break,
            }
        }
        if self.k(j) != Some(K::LBrace) {
            // `namespace A = B;` or garbage.
            self.i = self.recover(j);
            return;
        }
        let mut pushed = 0;
        let mut last = None;
        for &n in &names {
            let name = self.db.intern(self.txt(n));
            let id = self.add(SymbolKind::Namespace, name, n, start, j + 1, SymbolFlags::DEFINITION);
            self.scopes.push(Scope { sym: Some(id), record: false, access: Access::Public, name: Some(name) });
            pushed += 1;
            last = Some(id);
        }
        self.i = j;
        // Names were pushed as scopes already; the body scope is transparent.
        let sym = self.cur_sym();
        if depth >= MAX_DEPTH {
            let end = self.skip_balanced(self.i);
            self.opaque(OpaqueKind::Skipped, self.i, end, None);
            self.i = end;
        } else {
            self.i += 1;
            self.scopes.push(Scope { sym, record: false, access: Access::Public, name: None });
            let unnamed = names.is_empty();
            self.anon += unnamed as u32;
            self.scope_body(depth + 1, false);
            self.anon -= unnamed as u32;
            self.scopes.pop();
            let close = self.i;
            if self.k(close) == Some(K::RBrace) {
                self.i += 1;
                if let Some(id) = last {
                    self.set_extent_end(id, close);
                }
            }
        }
        for _ in 0..pushed {
            self.scopes.pop();
        }
        if let Some(id) = last {
            // Outer segments of `namespace a::b` end where the inner one does.
            let end = self.db.symbol(id).extent_end;
            for k in (0..names.len().saturating_sub(1)).rev() {
                let sid = SymbolId::from_usize(id.index() - (names.len() - 1 - k));
                let s = self.db.symbol_mut(sid);
                s.extent_end = end.max(s.extent_start);
            }
        }
    }

    fn using_decl(&mut self) {
        let start = self.i;
        if self.k(start + 1) == Some(K::Ident) && self.k(start + 2) == Some(K::Eq) {
            let end = self.recover_to_semi(start + 3);
            let name = self.db.intern(self.txt(start + 1));
            self.add(SymbolKind::TypeAlias, name, start + 1, start, end, SymbolFlags::EMPTY);
            self.i = end;
        } else {
            self.tmpl = false;
            self.i = self.recover_to_semi(start + 1);
        }
    }

    /// Index just past the next top-level `;` (or the end of the scope).
    fn recover_to_semi(&self, mut j: usize) -> usize {
        while j < self.t.len() {
            match self.t[j].kind {
                K::Semi => return j + 1,
                K::RBrace => return j,
                K::LParen | K::LBracket | K::LBrace => j = self.skip_balanced(j),
                _ => j += 1,
            }
        }
        j
    }

    fn typedef_decl(&mut self, depth: u32) {
        let start = self.i;
        self.i = start + 1;
        if matches!(self.kw(start + 1), Kw::Class | Kw::Struct | Kw::Union) {
            if self.record(depth, true, false) {
                return;
            }
        } else if self.kw(start + 1) == Kw::Enum && self.enum_decl(true) {
            return;
        }
        self.i = start;
        let mut name = None;
        let mut found_paren_decl = false;
        let mut j = start + 1;
        while j < self.t.len() {
            match self.t[j].kind {
                K::Semi | K::RBrace => break,
                K::LParen => {
                    let close = self.skip_balanced(j);
                    if matches!(self.k(close), Some(K::LParen | K::LBracket))
                        && let Some(star) = (j + 1..close).rposition(|x| matches!(self.t[x].kind, K::Star | K::Amp))
                    {
                        let star_i = j + 1 + star;
                        if let Some(n) = (star_i + 1..close).find(|&x| self.t[x].kind == K::Ident) {
                            name = Some(n);
                            found_paren_decl = true;
                        }
                        j = close;
                        if self.k(j) == Some(K::LParen) {
                            j = self.skip_balanced(j);
                        }
                    } else {
                        j = close;
                    }
                }
                K::LBrace | K::LBracket => j = self.skip_balanced(j),
                K::Lt => j = self.skip_angles(j).max(j + 1),
                K::Ident => {
                    if !found_paren_decl {
                        name = Some(j);
                    }
                    j += 1;
                }
                _ => j += 1,
            }
        }
        let end = if self.k(j) == Some(K::Semi) { j + 1 } else { j };
        if let Some(n) = name.filter(|&n| n > start + 1) {
            let id = self.db.intern(self.txt(n));
            self.add(SymbolKind::TypeAlias, id, n, start, end, SymbolFlags::EMPTY);
        }
        self.tmpl = false;
        self.i = end.max(start + 1);
    }

    // --------------------------------------------------------------- records

    /// `class`/`struct`/`union` at `self.i`. Returns false (consuming nothing)
    /// when it is an elaborated type in some other declaration.
    fn record(&mut self, depth: u32, typedef: bool, in_body: bool) -> bool {
        let kw_i = self.i;
        let kind = match self.t[kw_i].keyword {
            Kw::Class => SymbolKind::Class,
            Kw::Struct => SymbolKind::Struct,
            _ => SymbolKind::Union,
        };
        let mut j = kw_i + 1;
        let mut cand: Option<usize> = None;
        let mut qual_start: usize = j;
        let mut spec = SymbolFlags::EMPTY;
        let mut spec_angles: Option<(usize, usize)> = None;
        let mut ambiguous_pair = false;
        let mut saw_final = false;
        loop {
            match self.k(j) {
                Some(K::LBracket) => j = self.skip_balanced(j),
                Some(K::Ident) if self.k(j + 1) == Some(K::LParen) => {
                    if cand.is_some() && !is_record_attr(self.txt(j)) && !is_all_caps(self.txt(j)) {
                        return false;
                    }
                    j = self.skip_balanced(j + 1);
                }
                Some(K::Ident) => {
                    if self.k(j - 1) != Some(K::ColonColon) {
                        if let Some(prev) = cand
                            && !is_all_caps(self.txt(prev))
                        {
                            ambiguous_pair = true;
                        }
                        qual_start = j;
                    }
                    cand = Some(j);
                    j += 1;
                }
                Some(K::ColonColon) => j += 1,
                Some(K::Lt) if cand.is_some() => {
                    spec = SymbolFlags::SPECIALIZATION;
                    let end_angle = self.skip_angles(j);
                    if end_angle > j + 2 && self.k(end_angle - 1) == Some(K::Gt) {
                        spec_angles = Some((j + 1, end_angle - 1));
                    }
                    j = end_angle.max(j + 1)
                }
                Some(K::Keyword) if self.kw(j) == Kw::Final && cand.is_some() => {
                    saw_final = true;
                    j += 1;
                }
                _ => break,
            }
        }
        let default_access = if kind == SymbolKind::Class { Access::Private } else { Access::Public };
        match self.k(j) {
            Some(K::Semi) => {
                if in_body || (ambiguous_pair && !saw_final) {
                    return false;
                }
                let Some(c) = cand else { return false };
                let name = self.db.intern(self.txt(c));
                let id = self.add(kind, name, c, kw_i, j + 1, spec);
                if let Some((a, b)) = spec_angles
                    && (self.t[c].from_macro() || self.t[a].from_macro())
                {
                    self.note_macro_spec_args(id, a, b);
                }
                self.i = j + 1;
                true
            }
            Some(K::LBrace | K::Colon) => {
                if in_body {
                    if cand.is_none() || (ambiguous_pair && !saw_final) {
                        return false;
                    }
                    if self.k(j) == Some(K::Colon) {
                        // Ensure the base-specifier list actually reaches a `{` before `;` or `}`.
                        let mut k = j + 1;
                        while let Some(tk) = self.k(k) {
                            match tk {
                                K::LBrace => break,
                                K::Semi | K::RBrace => return false,
                                K::LParen | K::LBracket => k = self.skip_balanced(k),
                                K::Lt => k = self.skip_angles(k).max(k + 1),
                                _ => k += 1,
                            }
                        }
                        if self.k(k) != Some(K::LBrace) {
                            return false;
                        }
                    }
                }
                // `struct [Name] { ... } member;` also declares a member (or variable) of that type.
                let anon = if !typedef && !in_body && self.k(j) == Some(K::LBrace) { self.anon_declarator(j) } else { None };
                let sym = cand
                    .map(|c| {
                        let name = self.db.intern(self.txt(c));
                        let mut flags = spec;
                        flags.insert(SymbolFlags::DEFINITION);
                        let id = self.add(kind, name, c, kw_i, j, flags);
                        if qual_start < c {
                            self.note_qualifier(id, qual_start, c);
                        }
                        if let Some((a, b)) = spec_angles
                            && (self.t[c].from_macro() || self.t[a].from_macro())
                        {
                            self.note_macro_spec_args(id, a, b);
                        }
                        (id, name)
                    })
                    .or_else(|| {
                        let d = anon?;
                        let name = self.db.intern(&format!("<anon {}>", self.txt(d)));
                        Some((self.add(kind, name, kw_i, kw_i, j, SymbolFlags::DEFINITION), name))
                    });
                if let Some((id, _)) = sym {
                    if self.k(j) == Some(K::Colon) {
                        j = self.bases(id, j, default_access);
                    }
                } else if self.k(j) == Some(K::Colon) {
                    // Anonymous with bases: skip them.
                    while j < self.t.len() && self.t[j].kind != K::LBrace {
                        j += 1;
                    }
                }
                if self.k(j) != Some(K::LBrace) {
                    if let Some((id, _)) = sym {
                        self.db.mark_incomplete_record(id);
                    }
                    self.i = self.recover(j);
                    return true;
                }
                let body_open = j;
                let opaque_before = self.res.opaque.len();
                let recoveries_before = self.res.recoveries;
                self.i = j;
                let scope = match sym {
                    Some((id, name)) => Scope { sym: Some(id), record: true, access: default_access, name: Some(name) },
                    None => Scope { sym: self.cur_sym(), record: true, access: Access::Public, name: None },
                };
                if let Some(close) = self.braced_scope(depth, scope) {
                    if let Some((id, _)) = sym {
                        self.set_extent_end(id, close);
                        if self.record_is_incomplete(id, body_open, close, opaque_before, recoveries_before) {
                            self.db.mark_incomplete_record(id);
                        }
                    }
                    self.res.type_def_closes.push(close as u32);
                } else if let Some((id, _)) = sym {
                    self.db.mark_incomplete_record(id);
                }
                if !in_body {
                    self.declarators_after_body(typedef, kw_i, anon);
                }
                true
            }
            _ => false,
        }
    }

    fn record_is_incomplete(&self, id: SymbolId, body_open: usize, body_close: usize, opaque_before: usize, recoveries_before: u32) -> bool {
        let s = self.db.symbol(id);
        if s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::SPECIALIZATION) {
            return true;
        }
        if self.res.recoveries > recoveries_before {
            return true;
        }
        if self.res.opaque[opaque_before..].iter().any(|b| matches!(b.kind, OpaqueKind::Skipped | OpaqueKind::Macro)) {
            return true;
        }
        let ext_start = s.extent_start;
        let ext_end = s.extent_end;
        let cond_idx = self.out.cond_locs.partition_point(|&loc| loc < ext_start);
        if self.out.cond_locs.get(cond_idx).is_some_and(|&loc| loc < ext_end) {
            return true;
        }
        let inc_idx = self.out.include_locs.partition_point(|&loc| loc < ext_start);
        if self.out.include_locs.get(inc_idx).is_some_and(|&loc| loc < ext_end) {
            return true;
        }
        // Check for `__declspec(property...)` or `decltype(...)` inside the record body.
        let end = body_close.min(self.t.len());
        let mut k = body_open;
        while k < end {
            if self.t[k].kind == K::Ident {
                let txt = self.txt(k);
                if txt == "decltype" && k + 1 < end && self.t[k + 1].kind == K::LParen {
                    return true;
                }
                if txt == "__declspec"
                    && k + 2 < end
                    && self.t[k + 1].kind == K::LParen
                    && self.t[k + 2].kind == K::Ident
                    && self.txt(k + 2) == "property"
                {
                    return true;
                }
                if txt.ends_with("GENERATED_BODY")
                    || txt.ends_with("GENERATED_USTRUCT_BODY")
                    || txt.ends_with("GENERATED_UCLASS_BODY")
                    || txt.ends_with("GENERATED_IINTERFACE_BODY")
                {
                    return true;
                }
            }
            k += 1;
        }
        false
    }

    /// The declarator name after the `}` that closes the body opening at `open`, if the
    /// body is followed by `name;`, `name,`, `name[`, or `name =`.
    fn anon_declarator(&self, open: usize) -> Option<usize> {
        let d = self.skip_balanced(open);
        (self.k(d) == Some(K::Ident) && matches!(self.k(d + 1), Some(K::Semi | K::Comma | K::LBracket | K::Eq))).then_some(d)
    }

    /// After `}` of a type definition: `... name1, *name2;` (typedef names
    /// become aliases; for an unnamed type `anon` is its one declarator, a member).
    fn declarators_after_body(&mut self, typedef: bool, start: usize, anon: Option<usize>) {
        let end = self.recover_to_semi(self.i);
        if let Some(d) = anon.filter(|&d| d >= self.i) {
            self.emit_var(d, d, start, end, SymbolFlags::EMPTY);
        }
        if typedef {
            for n in self.i..end {
                if !(self.t[n].kind == K::Ident && self.k(n + 1).is_none_or(|k| matches!(k, K::Semi | K::Comma | K::LBracket))) {
                    continue;
                }
                let id = self.db.intern(self.txt(n));
                self.add(SymbolKind::TypeAlias, id, n, start, end, SymbolFlags::EMPTY);
            }
        }
        self.i = end;
    }

    /// Parses `: public A, virtual B<T>` starting at the `:`; returns the index
    /// of the `{` (or wherever it stopped).
    fn bases(&mut self, derived: SymbolId, colon: usize, default_access: Access) -> usize {
        let mut j = colon + 1;
        let (mut access, mut virt, mut last) = (default_access, false, None::<usize>);
        // First identifier of the current qualified name, and a leading `::`.
        let mut q = (0usize, false);
        loop {
            match self.k(j) {
                None | Some(K::LBrace | K::Semi | K::RBrace) => break,
                Some(K::Comma) => {
                    self.flush_base(derived, &mut last, q, access, virt);
                    q = (0, false);
                    access = default_access;
                    virt = false;
                    j += 1;
                }
                Some(K::ColonColon) => {
                    if last.is_none() && q.0 == 0 {
                        q.1 = true;
                    }
                    j += 1;
                }
                Some(K::Keyword) => {
                    match self.t[j].keyword {
                        Kw::Public => access = Access::Public,
                        Kw::Protected => access = Access::Protected,
                        Kw::Private => access = Access::Private,
                        Kw::Virtual => virt = true,
                        _ => {}
                    }
                    j += 1;
                }
                Some(K::Ident) if self.k(j + 1) == Some(K::LParen) => j = self.skip_balanced(j + 1),
                Some(K::Ident) => {
                    if q.0 == 0 || self.t[j - 1].kind != K::ColonColon {
                        q.0 = j;
                    }
                    last = Some(j);
                    j += 1;
                }
                Some(K::Lt) => j = self.skip_angles(j).max(j + 1),
                _ => j += 1,
            }
        }
        self.flush_base(derived, &mut last, q, access, virt);
        j
    }

    /// `q` is the first identifier of the qualified base name and whether it
    /// starts with `::`. The qualifier (`A::B` for `A::B::Base`, empty for
    /// `::Base`) is recorded so resolution can honour it.
    fn flush_base(&mut self, derived: SymbolId, last: &mut Option<usize>, q: (usize, bool), access: Access, is_virtual: bool) {
        if let Some(l) = last.take() {
            let base_name = self.db.intern(self.txt(l));
            let qual = if q.0 < l {
                let mut s = String::new();
                let mut depth = 0u32;
                for k in q.0..l {
                    match self.t[k].kind {
                        K::Lt => depth += 1,
                        K::Gt => depth = depth.saturating_sub(1),
                        K::Ident if depth == 0 => {
                            if !s.is_empty() {
                                s.push_str("::");
                            }
                            s.push_str(self.txt(k));
                        }
                        _ => {}
                    }
                }
                Some(self.db.intern(&s))
            } else if q.1 {
                Some(self.db.intern(""))
            } else {
                None
            };
            self.db.add_base(BaseEdge { derived, base_name, qual, base: None, access, is_virtual });
        }
    }

    // ----------------------------------------------------------------- enums

    fn enum_decl(&mut self, typedef: bool) -> bool {
        let start = self.i;
        let mut j = start + 1;
        let scoped = matches!(self.kw(j), Kw::Class | Kw::Struct);
        if scoped {
            j += 1;
        }
        let mut cand = None;
        let mut ambiguous_pair = false;
        loop {
            match self.k(j) {
                Some(K::LBracket) => j = self.skip_balanced(j),
                Some(K::Ident) if self.k(j + 1) == Some(K::LParen) => {
                    if cand.is_some() && !is_record_attr(self.txt(j)) && !is_all_caps(self.txt(j)) {
                        return false;
                    }
                    j = self.skip_balanced(j + 1);
                }
                Some(K::Ident) => {
                    if let Some(prev) = cand
                        && self.k(j - 1) != Some(K::ColonColon)
                        && !is_all_caps(self.txt(prev))
                    {
                        ambiguous_pair = true;
                    }
                    cand = Some(j);
                    j += 1;
                }
                Some(K::ColonColon) => j += 1,
                _ => break,
            }
        }
        // Underlying type: `: uint8_t`
        let has_colon = self.k(j) == Some(K::Colon);
        let mut k = j;
        if has_colon {
            while !matches!(self.k(k), None | Some(K::LBrace | K::Semi | K::RBrace)) {
                k += 1;
            }
        }
        match self.k(k) {
            Some(K::Semi) => {
                if ambiguous_pair && !has_colon {
                    return false;
                }
                let Some(c) = cand else { return false };
                let name = self.db.intern(self.txt(c));
                self.add(SymbolKind::Enum, name, c, start, k + 1, SymbolFlags::EMPTY);
                self.i = k + 1;
                true
            }
            Some(K::LBrace) => {
                let sym = cand.map(|c| {
                    let name = self.db.intern(self.txt(c));
                    let flags = if scoped { SymbolFlags::DEFINITION | SymbolFlags::SCOPED } else { SymbolFlags::DEFINITION };
                    self.add(SymbolKind::Enum, name, c, start, k, flags)
                });
                let close = self.enum_body(k, sym);
                if self.k(close) == Some(K::RBrace) {
                    if let Some(id) = sym {
                        self.set_extent_end(id, close);
                    }
                    self.res.type_def_closes.push(close as u32);
                }
                self.i = if self.k(close) == Some(K::RBrace) { close + 1 } else { close };
                self.declarators_after_body(typedef, start, None);
                true
            }
            _ => false,
        }
    }

    /// Parses enumerators; `open` is the `{`. Returns the index of the `}`.
    fn enum_body(&mut self, open: usize, owner: Option<SymbolId>) -> usize {
        let parent = owner.or_else(|| self.cur_sym());
        let access = self.scopes.last().map_or(Access::Public, |s| s.access);
        let mut j = open + 1;
        loop {
            match self.k(j) {
                None | Some(K::RBrace) => return j,
                Some(K::Ident) => {
                    let name = self.db.intern(self.txt(j));
                    let (a, b) = self.extent(j, j + 1);
                    let sym = Symbol::new(name, SymbolKind::EnumConstant, self.file, self.t[j].loc)
                        .with_parent(parent)
                        .with_access(access)
                        .with_flags(if self.anon > 0 { SymbolFlags::INTERNAL } else { SymbolFlags::EMPTY })
                        .with_extent(a, b);
                    let id = self.db.add_symbol(sym);
                    if self.t[j].from_macro() {
                        self.db.mark_macro_name(id);
                    }
                    j += 1;
                    // `= expr`, `UMETA(...)`: skip to the separator.
                    let ann_start = j;
                    while !matches!(self.k(j), None | Some(K::Comma | K::RBrace)) {
                        j = if matches!(self.k(j), Some(K::LParen | K::LBracket | K::LBrace)) { self.skip_balanced(j) } else { j + 1 };
                    }
                    if self.k(ann_start) == Some(K::Ident) && self.k(ann_start + 1) == Some(K::LParen) {
                        self.opaque(OpaqueKind::Annotation, ann_start, self.skip_balanced(ann_start + 1), Some(id));
                    }
                }
                Some(K::Comma) => j += 1,
                _ => {
                    // Unexpected token inside the enum: skip it.
                    self.res.recoveries += 1;
                    j = if matches!(self.k(j), Some(K::LParen | K::LBracket | K::LBrace)) { self.skip_balanced(j) } else { j + 1 };
                }
            }
        }
    }

    // ------------------------------------------------- functions and variables

    fn emit_var(&mut self, nm: usize, chain: usize, start: usize, end: usize, flags: SymbolFlags) {
        let in_record = self.scopes.last().is_some_and(|s| s.record);
        let kind = if in_record && !flags.contains(SymbolFlags::STATIC) { SymbolKind::Field } else { SymbolKind::Variable };
        let name = self.db.intern(self.txt(nm));
        let id = self.add(kind, name, nm, start, end, flags);
        self.note_qualifier(id, chain, nm);
        if self.t[nm].from_macro() && start < chain {
            self.note_macro_return_type(id, start, chain);
        }
    }

    fn join_toks(&self, a: usize, b: usize, out: &mut String) {
        out.clear();
        let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        for k in a..b.min(self.t.len()) {
            let t = self.txt(k);
            if t.is_empty() {
                continue;
            }
            if (out.as_bytes().last().is_some_and(|&c| is_word(c)) && t.as_bytes().first().is_some_and(|&c| is_word(c)))
                || (out.ends_with('>') && t.starts_with('>'))
            {
                out.push(' ');
            }
            out.push_str(t);
        }
    }

    fn note_macro_spec_args(&mut self, id: SymbolId, a: usize, b: usize) {
        let mut buf = std::mem::take(&mut self.scratch);
        self.join_toks(a, b, &mut buf);
        if !buf.is_empty() {
            let interned = self.db.intern(&buf);
            self.db.add_macro_spec_args(id, interned);
        }
        self.scratch = buf;
    }

    fn note_macro_return_type(&mut self, id: SymbolId, a: usize, b: usize) {
        let mut buf = std::mem::take(&mut self.scratch);
        self.join_toks(a, b, &mut buf);
        if !buf.is_empty() {
            let interned = self.db.intern(&buf);
            self.db.add_macro_return_type(id, interned);
        }
        self.scratch = buf;
    }

    /// Records `A::B` from tokens `chain..nm` when the declarator is qualified.
    fn note_qualifier(&mut self, id: SymbolId, chain: usize, nm: usize) {
        if chain >= nm {
            return;
        }
        let mut q = std::mem::take(&mut self.scratch);
        q.clear();
        let mut angle = 0i32;
        for k in chain..nm {
            match self.t[k].kind {
                K::Lt => angle += 1,
                K::Gt => angle = (angle - 1).max(0),
                K::Ident if angle == 0 => {
                    if !q.is_empty() {
                        q.push_str("::");
                    }
                    q.push_str(self.txt(k));
                }
                _ => {}
            }
        }
        if !q.is_empty() {
            let qualifier = self.db.intern(&q);
            self.db.add_out_of_line(id, qualifier);
        }
        self.scratch = q;
    }

    fn generic(&mut self, depth: u32) {
        let n = self.t.len();
        let start = self.i;
        let mut j = start;
        let mut angle = 0u32;
        let mut name: Option<usize> = None;
        let mut chain = start;
        let mut op_end = 0usize;
        let mut flags = SymbolFlags::EMPTY;
        let mut n_idents = 0u32;
        let mut prev_cc = false;

        macro_rules! var {
            ($end:expr) => {
                if let Some(nm) = name.take()
                    && n_idents >= 2
                {
                    self.emit_var(nm, chain, start, $end, flags);
                }
            };
        }

        while j < n {
            let tk = self.t[j];
            let was_cc = std::mem::take(&mut prev_cc);
            match tk.kind {
                K::Semi => {
                    var!(j + 1);
                    j += 1;
                    self.tmpl = false;
                    self.i = j;
                    return;
                }
                K::RBrace => break,
                K::ColonColon | K::Tilde => {
                    prev_cc = was_cc || tk.kind == K::ColonColon;
                    j += 1;
                }
                K::LBrace => {
                    var!(j);
                    j = self.skip_balanced(j);
                }
                K::LBracket => j = self.skip_balanced(j),
                K::Lt => {
                    angle += 1;
                    j += 1;
                }
                K::Gt => {
                    angle = angle.saturating_sub(1);
                    j += 1;
                }
                K::LParen if angle > 0 => j = self.skip_balanced(j),
                K::LParen => {
                    let close = self.skip_balanced(j);
                    let prev = j.checked_sub(1).filter(|&p| p >= start);
                    let prev_text = prev.filter(|&p| self.t[p].kind == K::Ident).map_or("", |p| self.txt(p));
                    if matches!(prev_text, "decltype" | "__declspec" | "alignas" | "__attribute__" | "typeof" | "__typeof__" | "sizeof" | "alignof" | "_Alignas" | "__pragma") {
                        if name == prev {
                            name = None;
                            // `decltype(...)` / `typeof(...)` act as type specifiers, so keep `n_idents`
                            // so a following declarator name (`decltype(&fn) member = nullptr;`) is emitted.
                            if !matches!(prev_text, "decltype" | "typeof" | "__typeof__") {
                                n_idents = n_idents.saturating_sub(1);
                            }
                        }
                        j = close;
                        continue;
                    }
                    if matches!(self.k(j + 1), Some(K::Star | K::Amp | K::AmpAmp)) || self.member_ptr_declarator(j) {
                        // `void (*callback)(int)`, `uint64_t (Class::*member)() const`
                        if let Some(nm) = (j + 1..close).rev().find(|&x| self.t[x].kind == K::Ident) {
                            name = Some(nm);
                            chain = nm;
                            n_idents += 1;
                        }
                        j = close;
                        if self.k(j) == Some(K::LParen) {
                            j = self.skip_balanced(j);
                        }
                        continue;
                    }
                    let named = name.is_some_and(|nm| if self.t[nm].keyword == Kw::Operator && self.t[nm].kind == K::Keyword { op_end == j } else { nm + 1 == j });
                    let Some(nm) = name.filter(|_| named) else {
                        j = close;
                        continue;
                    };
                    let is_op = self.t[nm].kind == K::Keyword;
                    let nm_txt = if is_op { "" } else { self.txt(nm) };
                    let tilde = nm > start && self.t[nm - 1].kind == K::Tilde;
                    if !is_op && !tilde && is_all_caps(nm_txt) {
                        let nxt = self.k(close);
                        let continues = matches!(nxt, Some(K::Eq | K::Colon | K::LBrace | K::Arrow | K::Amp | K::AmpAmp))
                            || matches!(self.kw(close), Kw::Const | Kw::Noexcept | Kw::Override | Kw::Final | Kw::Volatile | Kw::Requires);
                        if n_idents == 1 && flags == SymbolFlags::EMPTY {
                            if nxt == Some(K::Semi) {
                                self.opaque(OpaqueKind::Macro, start, close + 1, None);
                                self.i = close + 1;
                                self.tmpl = false;
                                return;
                            }
                            if !continues {
                                let idx = self.opaque(OpaqueKind::Annotation, start, close, None);
                                self.pending.push(idx);
                                self.i = close;
                                return;
                            }
                        } else if !continues && nxt != Some(K::Semi) {
                            // Mid-declaration annotation such as `UE_DEPRECATED(...)`.
                            name = None;
                            n_idents = n_idents.saturating_sub(1);
                            j = close;
                            continue;
                        }
                    }
                    self.function(depth, start, nm, chain, op_end, close, flags);
                    return;
                }
                K::Eq if angle == 0 => {
                    var!(j);
                    j = self.skip_initializer(j + 1);
                }
                K::Colon if angle == 0 => {
                    var!(j);
                    j = self.skip_initializer(j + 1);
                }
                K::Comma if angle == 0 => {
                    var!(j);
                    j += 1;
                }
                K::Ident => {
                    if angle == 0 {
                        if !was_cc {
                            n_idents += 1;
                            chain = j;
                        }
                        name = Some(j);
                    }
                    j += 1;
                }
                K::Keyword => match tk.keyword {
                    Kw::Virtual => {
                        flags.insert(SymbolFlags::VIRTUAL);
                        j += 1;
                    }
                    Kw::Static => {
                        flags.insert(SymbolFlags::STATIC);
                        j += 1;
                    }
                    Kw::Inline | Kw::Constexpr | Kw::Consteval => {
                        flags.insert(SymbolFlags::INLINE);
                        j += 1;
                    }
                    Kw::Explicit => {
                        flags.insert(SymbolFlags::EXPLICIT);
                        j += 1;
                    }
                    Kw::Public | Kw::Private | Kw::Protected if self.k(j + 1) == Some(K::Colon) => {
                        // `Q_OBJECT` followed by an access label: nothing to declare.
                        self.i = j;
                        return;
                    }
                    Kw::Operator if angle == 0 => {
                        let mut k = j + 1;
                        if self.k(k) == Some(K::LParen) && self.k(k + 1) == Some(K::RParen) && self.k(k + 2) == Some(K::LParen) {
                            k += 2;
                        } else {
                            while !matches!(self.k(k), None | Some(K::LParen | K::Semi | K::LBrace | K::RBrace)) {
                                k += 1;
                            }
                        }
                        if !was_cc {
                            n_idents += 1;
                            chain = j;
                        }
                        name = Some(j);
                        op_end = k;
                        j = k;
                    }
                    _ => j += 1,
                },
                _ => j += 1,
            }
        }
        var!(j);
        self.tmpl = false;
        self.i = j.max(start + 1).min(n);
        if self.i == start {
            self.i = start + 1;
        }
    }

    /// Arity and type hash of the parameter list `(` at `open` .. `)` before `close`.
    /// Parameter names and default values are dropped so a declaration and its
    /// out-of-line definition agree.
    fn param_signature(&self, open: usize, close: usize, is_const: bool) -> (u16, u32) {
        use std::hash::Hasher;
        let end = close.saturating_sub(1).min(self.t.len());
        let mut h = rustc_hash::FxHasher::default();
        let (mut arity, mut angle, mut depth) = (0u32, 0i32, 0i32);
        let mut seg = open + 1;
        let mut j = open + 1;
        // Hashes tokens `from..to` of one parameter.
        let flush = |this: &Self, from: usize, to: usize, h: &mut rustc_hash::FxHasher| {
            let mut to = to;
            if let Some(e) = (from..to).find(|&k| this.t[k].kind == K::Eq) {
                to = e;
            }
            if to <= from {
                return false;
            }
            let last = to - 1;
            // `Foo x` / `Foo& x`: drop the trailing name, but keep a lone type.
            if this.t[last].kind == K::Ident
                && this.t[last].keyword == Kw::None
                && last > from
                && matches!(this.t[last - 1].kind, K::Ident | K::Amp | K::AmpAmp | K::Star | K::Gt | K::RBracket)
            {
                to = last;
            }
            if to - from == 1 && this.txt(from) == "void" {
                return false;
            }
            for k in from..to {
                h.write(this.txt(k).as_bytes());
                h.write_u8(0);
            }
            h.write_u8(1);
            true
        };
        while j <= end {
            let k = if j < end { self.t[j].kind } else { K::Comma };
            match k {
                K::LParen | K::LBracket | K::LBrace => depth += 1,
                K::RParen | K::RBracket | K::RBrace => depth -= 1,
                K::Lt if depth == 0 => angle += 1,
                K::Gt if depth == 0 => angle = (angle - 1).max(0),
                K::Comma if depth <= 0 && angle == 0 => {
                    if flush(self, seg, j, &mut h) {
                        arity += 1;
                    }
                    seg = j + 1;
                }
                _ => {}
            }
            j += 1;
        }
        h.write_u8(is_const as u8);
        let v = h.finish();
        (arity.min(u16::MAX as u32) as u16, (v ^ (v >> 32)) as u32)
    }

    /// A declarator followed by a parameter list; `close` is just past `)`.
    fn function(&mut self, depth: u32, start: usize, nm: usize, chain: usize, op_end: usize, close: usize, mut flags: SymbolFlags) {
        let n = self.t.len();
        let mut p = close;
        loop {
            match self.k(p) {
                Some(K::Keyword) => match self.t[p].keyword {
                    Kw::Const => {
                        flags.insert(SymbolFlags::CONST);
                        p += 1;
                    }
                    Kw::Volatile => p += 1,
                    Kw::Noexcept => {
                        p += 1;
                        if self.k(p) == Some(K::LParen) {
                            p = self.skip_balanced(p);
                        }
                    }
                    Kw::Override => {
                        flags.insert(SymbolFlags::OVERRIDE);
                        p += 1;
                    }
                    Kw::Final => {
                        flags.insert(SymbolFlags::FINAL);
                        p += 1;
                    }
                    Kw::Requires => {
                        p += 1;
                        while !matches!(self.k(p), None | Some(K::LBrace | K::Semi | K::Eq)) {
                            p = if self.k(p) == Some(K::LParen) { self.skip_balanced(p) } else { p + 1 };
                        }
                    }
                    _ => break,
                },
                Some(K::Amp | K::AmpAmp) => p += 1,
                Some(K::Arrow) => {
                    p += 1;
                    while !matches!(self.k(p), None | Some(K::LBrace | K::Semi | K::Eq | K::RBrace)) {
                        p = if matches!(self.k(p), Some(K::LParen | K::LBracket)) { self.skip_balanced(p) } else { p + 1 };
                    }
                }
                Some(K::LBracket) => p = self.skip_balanced(p),
                Some(K::Ident) => {
                    // `throw()`, `__attribute__((...))`, trailing macros like `PURE_VIRTUAL(...)`.
                    p = if self.k(p + 1) == Some(K::LParen) { self.skip_balanced(p + 1) } else { p + 1 };
                }
                Some(K::Eq) => {
                    match (self.k(p + 1), self.kw(p + 1)) {
                        (Some(K::Number), _) if self.txt(p + 1) == "0" => {
                            flags.insert(SymbolFlags::PURE | SymbolFlags::VIRTUAL);
                        }
                        (_, Kw::Default) => flags.insert(SymbolFlags::DEFAULTED),
                        (_, Kw::Delete) => flags.insert(SymbolFlags::DELETED),
                        _ => {}
                    }
                    p += 2;
                }
                Some(K::Colon) => {
                    // Constructor initializer list: runs to the body's `{`.
                    p += 1;
                    loop {
                        match self.k(p) {
                            None | Some(K::Semi | K::RBrace) => break,
                            Some(K::LParen | K::LBracket) => p = self.skip_balanced(p),
                            Some(K::LBrace) => {
                                if matches!(self.k(p - 1), Some(K::RParen | K::RBrace)) {
                                    break;
                                }
                                p = self.skip_balanced(p);
                            }
                            _ => p += 1,
                        }
                    }
                }
                _ => break,
            }
        }

        let (end, body) = match self.k(p) {
            Some(K::LBrace) => {
                let e = self.skip_balanced(p);
                flags.insert(SymbolFlags::DEFINITION);
                (e, Some((p, e)))
            }
            Some(K::Semi) => (p + 1, None),
            _ => {
                let e = self.recover(p);
                if e <= start {
                    self.i = start + 1;
                    return;
                }
                (e, None)
            }
        };

        let tilde = nm > start && self.t[nm - 1].kind == K::Tilde;
        let is_op = self.t[nm].kind == K::Keyword;
        let mut text = std::mem::take(&mut self.scratch);
        text.clear();
        if tilde {
            text.push('~');
        }
        if is_op {
            text.push_str("operator");
            for k in nm + 1..op_end.min(n) {
                let t = self.txt(k);
                if text.as_bytes().last().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') && t.as_bytes().first().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
                    text.push(' ');
                }
                text.push_str(t);
            }
        } else {
            text.push_str(self.txt(nm));
        }
        let name = self.db.intern(&text);
        self.scratch = text;

        let scope = self.scopes.last().expect("scope stack is never empty");
        let (in_record, scope_name) = (scope.record, scope.name);
        let qualified = chain < nm;
        let base_name = if tilde { self.db.intern(self.txt(nm)) } else { name };
        let kind = if tilde {
            SymbolKind::Destructor
        } else if in_record {
            if Some(base_name) == scope_name { SymbolKind::Constructor } else { SymbolKind::Method }
        } else if qualified {
            // `Foo::Foo()` is a constructor; otherwise assume a class member.
            let last_qual = (chain..nm).rev().find(|&k| self.t[k].kind == K::Ident);
            let ctor = last_qual.is_some_and(|q| self.txt(q) == self.txt(nm));
            if ctor { SymbolKind::Constructor } else { SymbolKind::Method }
        } else {
            SymbolKind::Function
        };
        let name_tok = if tilde { nm - 1 } else { nm };
        let id = self.add(kind, name, name_tok, start, end, flags);
        let open = if is_op { op_end } else { nm + 1 };
        let (arity, hash) = self.param_signature(open, close, flags.contains(SymbolFlags::CONST));
        self.db.add_signature(Signature { symbol: id, arity, hash });
        self.note_qualifier(id, chain, if tilde { nm - 1 } else { nm });
        if self.t[name_tok].from_macro()
            && !matches!(kind, SymbolKind::Constructor | SymbolKind::Destructor)
            && start < chain
        {
            self.note_macro_return_type(id, start, chain);
        }
        if let Some((a, b)) = body {
            if depth < MAX_DEPTH && b > a + 2 {
                let saved_i = self.i;
                let saved_tmpl = std::mem::replace(&mut self.tmpl, false);
                let saved_pending = std::mem::take(&mut self.pending);
                self.scopes.push(Scope { sym: Some(id), record: false, access: Access::Public, name: None });
                self.in_fn_body += 1;
                self.scan_body_records(a + 1, b - 1, depth + 1);
                self.in_fn_body -= 1;
                self.scopes.pop();
                self.pending = saved_pending;
                self.tmpl = saved_tmpl;
                self.i = saved_i;
            }
            if self.in_fn_body == 0 {
                self.opaque(OpaqueKind::Body, a, b, Some(id));
            }
        }
        self.i = end;
    }

    /// Scans a function body's interior token range `start..end` for named local
    /// `struct`/`class`/`union` definitions, descending into nested blocks/lambdas.
    fn scan_body_records(&mut self, start: usize, end: usize, depth: u32) {
        if depth >= MAX_DEPTH {
            return;
        }
        let mut j = start;
        while j < end {
            if self.t[j].kind == K::Keyword && matches!(self.t[j].keyword, Kw::Struct | Kw::Class | Kw::Union) {
                let disallowed_prev = j > 0 && {
                    let prev = self.t[j - 1];
                    matches!(prev.kind, K::Lt | K::Comma)
                        || (prev.kind == K::Keyword && matches!(prev.keyword, Kw::Enum | Kw::Typename | Kw::Friend | Kw::Template))
                };
                if !disallowed_prev {
                    self.i = j;
                    self.tmpl = false;
                    self.pending.clear();
                    if self.record(depth, false, true) {
                        j = self.i.min(end);
                        continue;
                    }
                }
            }
            j += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pp::vfs::MemFs;
    use crate::pp::{PpConfig, Preprocessor};
    use crate::workspace::compile_commands::FlagSet;

    fn parse_src(src: &str) -> SymbolDb {
        let fs = MemFs::new();
        let mut pp = Preprocessor::new(&fs, PpConfig::default());
        pp.set_flags(&FlagSet::default());
        let mut out = PpOutput::default();
        pp.run("/t/main.cpp", src, &mut out);
        let mut db = SymbolDb::new();
        let file = db.files.intern("/t/main.cpp");
        let mut res = ParseOutput::default();
        parse(&out, src, &mut db, file, &mut res);
        db
    }

    fn dump(db: &SymbolDb) -> Vec<String> {
        db.symbols()
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{:?} {}", s.kind, db.qualified_name(SymbolId::from_usize(i))))
            .collect()
    }

    #[test]
    fn leading_macro_prefixes_before_records_and_enums() {
        let db = parse_src(
            "PROLOG_MACRO class Foo : public Bar { int x; void f(); };\n\
             MyLib_API struct S { int a; };\n\
             PROLOG_MACRO union U { int i; float f; };\n\
             PROLOG_MACRO enum Color { Red, Blue };\n\
             MyLib_API enum class Kind : int { One, Two };",
        );
        assert_eq!(
            dump(&db),
            [
                "Class Foo",
                "Field Foo::x",
                "Method Foo::f",
                "Struct S",
                "Field S::a",
                "Union U",
                "Field U::i",
                "Field U::f",
                "Enum Color",
                "EnumConstant Color::Red",
                "EnumConstant Color::Blue",
                "Enum Kind",
                "EnumConstant Kind::One",
                "EnumConstant Kind::Two",
            ]
        );
        assert_eq!(db.bases().len(), 1);
        assert_eq!(db.name(db.bases()[0].derived), "Foo");
        assert_eq!(db.names.get(db.bases()[0].base_name), "Bar");
    }

    #[test]
    fn leading_attributes_and_alignment_before_records_and_enums() {
        let db = parse_src(
            "[[nodiscard]] class A { int v; };\n\
             [[deprecated(\"old\")]] struct B { int v; };\n\
             alignas(16) struct C { int v; };\n\
             __declspec(align(16)) class D { int v; };\n\
             __attribute__((aligned(16))) enum E { X };",
        );
        assert_eq!(
            dump(&db),
            [
                "Class A",
                "Field A::v",
                "Struct B",
                "Field B::v",
                "Struct C",
                "Field C::v",
                "Class D",
                "Field D::v",
                "Enum E",
                "EnumConstant E::X",
            ]
        );
    }

    #[test]
    fn combined_leading_prefixes_and_inner_export_macro() {
        let db = parse_src("MY_PROLOG [[nodiscard]] alignas(16) class MY_API Foo : public Bar { void m(); };");
        assert_eq!(dump(&db), ["Class Foo", "Method Foo::m"]);
        assert_eq!(db.bases().len(), 1);
        assert_eq!(db.names.get(db.bases()[0].base_name), "Bar");
    }

    #[test]
    fn macro_expanded_prolog_before_class() {
        let db = parse_src(
            "#define ANNOT(...) EXPAND_PROLOG\n\
             ANNOT(A, B) class Foo : public Bar { void m(); };",
        );
        assert_eq!(dump(&db), ["Class Foo", "Method Foo::m", "Macro ANNOT"]);
        assert_eq!(db.bases().len(), 1);
        assert_eq!(db.names.get(db.bases()[0].base_name), "Bar");
    }

    #[test]
    fn mixed_case_inner_export_macro_in_record_and_enum() {
        let db = parse_src(
            "class MyLib_API Foo : public Bar { void f(); };\n\
             class _ExportTag Baz { int x; };\n\
             enum class MyLib_API MyEnum : int { A };",
        );
        assert_eq!(
            dump(&db),
            [
                "Class Foo",
                "Method Foo::f",
                "Class Baz",
                "Field Baz::x",
                "Enum MyEnum",
                "EnumConstant MyEnum::A",
            ]
        );
        assert_eq!(db.bases().len(), 1);
        assert_eq!(db.name(db.bases()[0].derived), "Foo");
        assert_eq!(db.names.get(db.bases()[0].base_name), "Bar");
    }

    #[test]
    fn elaborated_type_decls_are_not_misparsed_as_records_or_enums() {
        let db = parse_src(
            "struct Foo make();\n\
             struct Foo make_def() {}\n\
             struct Foo var;\n\
             MY_API struct Foo api_make();\n\
             [[nodiscard]] class Bar get();\n\
             MY_MACRO enum E e;\n\
             enum E enum_fn();\n\
             MY_MACRO static int x;",
        );
        assert_eq!(
            dump(&db),
            [
                "Function make",
                "Function make_def",
                "Variable var",
                "Function api_make",
                "Function get",
                "Variable e",
                "Function enum_fn",
                "Variable x",
            ]
        );
    }
}
