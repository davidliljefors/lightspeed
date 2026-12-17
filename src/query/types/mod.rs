//! Lightweight, on-demand type resolution for member access (`expr.member`).
//!
//! The index stores no type text, so types are recovered by re-lexing the
//! declaration that introduced a name: a parameter or local earlier in the
//! open buffer, or a field/function of a class. The receiver expression is
//! parsed backwards from the cursor and evaluated forwards:
//!
//! * names (`x`), `this`, `new T`, `T(...)`, `make_unique<T>(...)`;
//! * calls to functions/methods (their written return type);
//! * member chains (`a.b().c`, `p->q`), `[]` on `Foo<T>` yields `T`;
//! * template arguments flow into members: for `vector<Foo> v`, `v.front()`
//!   is `Foo`; for `unordered_map<K, V>`, `m[k]` is `V` and iterating yields
//!   `pair<K, V>`. Parameters are read from the `template<...>` header, and
//!   member aliases (`value_type`, `iterator`...) are expanded;
//! * `auto x = <expr>;` by evaluating the initializer (depth-limited);
//! * smart pointers: `->` on `unique_ptr<T>` and friends yields `T`.
//!
//! Aliases are chased through their written target. Everything is best
//! effort and returns "unknown" (an empty list) rather than guessing; callers
//! then fall back to name-based matching.
//!
//! This is the one place to extend type inference.

use super::templates::template_header;
use super::{Query, sig_tokens};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::base::ids::Idx;
use crate::symbols::{SymbolId, SymbolKind};

pub(super) mod signature;
mod nav;
mod ops;

thread_local! {
    static GUESSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UNCERTAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the current lookup as having used a heuristic or ambiguous resolution.
fn note_uncertain() {
    UNCERTAIN.set(true);
}

/// Marks the current lookup as having picked among same-named strangers.
fn note_guess() {
    GUESSED.set(true);
    UNCERTAIN.set(true);
}

/// Whether a type lookup since the last call had to guess; clears the mark.
pub(super) fn take_guess() -> bool {
    GUESSED.replace(false)
}

/// Clears proof-mode certainty flags before starting a new resolution.
pub(crate) fn clear_certainty() {
    GUESSED.set(false);
    UNCERTAIN.set(false);
}

/// Whether any step since [`clear_certainty`] used a heuristic, guess, or ambiguous choice.
pub(crate) fn take_uncertain() -> bool {
    let g = GUESSED.replace(false);
    let u = UNCERTAIN.replace(false);
    g || u
}

const MAX_DEPTH: u8 = 4;
const SMART_PTRS: &[&str] = &["unique_ptr", "shared_ptr", "weak_ptr", "intrusive_ptr", "scoped_ptr", "linked_ptr", "optional"];
const MAKE_SMART: &[&str] = &["make_unique", "make_shared", "make_intrusive", "allocate_shared", "make_optional"];
/// Calls whose result has the type of their first argument.
const PASS_THROUGH: &[&str] = &["move", "forward", "as_const", "addressof", "ref", "cref"];
/// Built-in scalar type names, for telling `int` apart from a class when ranking overloads.
const PRIMS: &[&str] = &[
    "int", "unsigned", "long", "short", "char", "bool", "float", "double", "size_t", "ssize_t", "int8_t", "int16_t", "int32_t", "int64_t", "uint8_t", "uint16_t",
    "uint32_t", "uint64_t", "wchar_t", "char8_t", "char16_t", "char32_t", "intptr_t", "uintptr_t", "ptrdiff_t",
];

/// Coarse class of a built-in type: arguments convert freely within one.
fn prim_family(name: &str) -> u8 {
    match name {
        "bool" => 0,
        "char" | "wchar_t" | "char8_t" | "char16_t" | "char32_t" => 1,
        "float" | "double" => 2,
        _ => 3,
    }
}

/// Parameter types with a has-default flag, whether the function is variadic,
/// and whether its last parameter is a C++ parameter pack (`T...`) rather than C-style `...`.
type Params = (Vec<(Option<Ty>, bool)>, bool, bool);

/// Parsed parameter lists by symbol; they depend only on the declaration's text.
#[derive(Default)]
pub(crate) struct ParamCache(std::sync::RwLock<std::collections::HashMap<u32, Option<std::sync::Arc<Params>>>>);

impl ParamCache {
    pub(crate) fn clear(&mut self) {
        self.0.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn remove_range(&mut self, range: std::ops::Range<usize>) {
        let map = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        for i in range {
            map.remove(&(i as u32));
        }
    }
}

/// A written type reduced to what member lookup needs: its leading name and,
/// for templates, its arguments, each as normalized type text (`Foo`,
/// `vector<Foo>`; `const` and `&` dropped, `*` counted in `ptr`) so they can be parsed again
/// with [`parse_ty`] when substituted into a member's type.
///
/// `qual` is the scope the name lives in, so `a::Foo` and `b::Foo` stay apart:
/// either as written (`a`, matched against the end of a qualified name) or,
/// with a leading `::`, a full path (`::a::b`, `::` for the global scope) that
/// [`Query::qualify`] filled in for a name written unqualified.
#[derive(Clone, Default)]
struct Ty {
    head: String,
    args: Vec<String>,
    qual: String,
    /// Levels of `*` (or of `&` taken on a value): `Foo**` is 2. References are not tracked.
    ptr: u8,
    /// One more than the index of the file whose includes decide which of several same-named
    /// types is meant; 0 when unknown.
    vis: u32,
    /// Byte offset in file `vis - 1` where this type was written, used to gate function-local visibility.
    vis_offset: Option<u32>,
}

impl Ty {
    fn text(&self) -> String {
        let name = match self.qual.as_str() {
            "" => self.head.clone(),
            "::" => format!("::{}", self.head),
            q => format!("{q}::{}", self.head),
        };
        if self.args.is_empty() { name } else { format!("{name}<{}>", self.args.join(", ")) }
    }

    /// The type reached through `->` or `*` on a smart pointer.
    fn smart_inner(&self) -> Option<Self> {
        if SMART_PTRS.contains(&self.head.as_str()) {
            let inner = self.args.first().and_then(|a| parse_ty(a))?;
            note_uncertain();
            Some(inner)
        } else {
            None
        }
    }
}

/// Type names an STL-style container class exposes that are rarely written
/// out in the headers we can see: what they stand for given its arguments.
fn container_alias(name: &str, recv: &Ty) -> Option<Ty> {
    let arg = |i: usize| recv.args.get(i).and_then(|a| parse_ty(a));
    let is_map = recv.head.contains("map");
    let res = match name {
        "key_type" => arg(0),
        "mapped_type" => arg(1),
        "value_type" | "reference" | "const_reference" | "pointer" | "const_pointer" | "iterator" | "const_iterator" | "reverse_iterator"
        | "const_reverse_iterator" | "local_iterator" | "const_local_iterator"
            if is_map && recv.args.len() >= 2 =>
        {
            Some(Ty { head: "pair".to_owned(), args: recv.args[..2].to_vec(), ..Ty::default() })
        }
        "value_type" | "reference" | "const_reference" | "pointer" | "const_pointer" | "iterator" | "const_iterator" | "reverse_iterator"
        | "const_reverse_iterator" | "local_iterator" | "const_local_iterator" => arg(0),
        _ => None,
    };
    if res.is_some() {
        note_uncertain();
    }
    res
}

struct Cx<'a> {
    path: &'a str,
    text: &'a str,
    scopes: &'a [SymbolId],
    offset: u32,
}

impl Cx<'_> {
    fn text_of(&self, t: &Token) -> &str {
        t.text(self.text)
    }
}

/// What the nearest earlier declaration of a name says.
enum Decl {
    Ty(Ty),
    /// `auto name = <init>`: the declaration's token index, where its
    /// initializer starts and where it ends.
    Auto { decl: usize, start: usize, end: usize },
    /// `auto name : <range>` in a range-for.
    Range { decl: usize, start: usize, end: usize },
    /// The `n`th name of a structured binding `auto [a, b] = <init>` / `: <range>`.
    Bind(usize, Box<Decl>),
}

impl Query<'_> {
    /// Symbols the type `ty` may name: those called `ty.head` that sit in the
    /// scope it was written with. An unmatched qualifier (namespace alias,
    /// inline namespace) is ignored rather than trusted.
    fn lookup_ty(&self, ty: &Ty) -> Vec<SymbolId> {
        const MAX_SCAN: usize = 4096;
        let db = &self.idx.db;
        let all = db.lookup(&ty.head);
        if all.len() > MAX_SCAN {
            note_uncertain();
            return all.to_vec();
        }
        let vis_fi = (ty.vis != 0).then(|| ty.vis as usize - 1);
        let visible_local = |c: SymbolId| match ty.vis_offset {
            Some(off) => self.function_local_visible(c, vis_fi, off),
            None => !db.is_function_local(c),
        };
        let mut hits: Vec<SymbolId> = all.iter().copied().filter(|&c| visible_local(c)).collect();
        if hits.len() <= 1 {
            return hits;
        }
        if !ty.qual.is_empty() {
            let (rooted, path) = ty.qual.strip_prefix("::").map_or((false, ty.qual.as_str()), |p| (true, p));
            let want = if path.is_empty() { ty.head.clone() } else { format!("{path}::{}", ty.head) };
            let tail = format!("::{want}");
            let scoped: Vec<SymbolId> = hits
                .iter()
                .copied()
                .filter(|&c| {
                    let q = db.qualified_name(c);
                    q == want || (!rooted && q.ends_with(&tail))
                })
                .collect();
            if !scoped.is_empty() {
                hits = scoped;
            } else {
                note_uncertain();
            }
        }
        // Drop forward declarations when a full definition with the same qualified name exists,
        // otherwise header visibility (`ty.vis`) can keep only the header's forward declaration.
        super::drop_forward_declarations(db, &mut hits);
        // Of several same-named types, only those reachable through the includes can be meant.
        if ty.vis != 0 && hits.len() > 1 {
            let seen = self.idx.reachable_files(ty.vis as usize - 1);
            let visible: Vec<SymbolId> = hits.iter().copied().filter(|&c| self.idx.file_index(db.files.path(db.symbol(c).file)).is_some_and(|f| seen.contains(&(f as u32)))).collect();
            if !visible.is_empty() {
                hits = visible;
            }
        }
        if hits.len() > 1 {
            note_uncertain();
        }
        hits
    }

    /// Pins an unqualified type name that several scopes declare to the one
    /// visible from `scope` (innermost enclosing scope first, as C++ looks
    /// names up), including inside its template arguments. Names declared in
    /// one place only are left alone: nothing to tell apart.
    fn qualify(&self, mut ty: Ty, scope: &dyn Fn() -> String, file: Option<usize>, offset: Option<u32>) -> Ty {
        const MAX_CANDS: usize = 256;
        let db = &self.idx.db;
        let parent_of = |q: &str| q.rfind("::").map_or(String::new(), |i| q[..i].to_owned());
        let all = db.lookup(&ty.head);
        ty.vis = file.map_or(0, |f| f as u32 + 1);
        ty.vis_offset = offset;
        if ty.qual.is_empty() && all.len() > 1 {
            let visible_local = |c: SymbolId| match offset {
                Some(off) => self.function_local_visible(c, file, off),
                None => !db.is_function_local(c),
            };
            if all.len() <= MAX_CANDS {
                let homes: Vec<String> = all
                    .iter()
                    .copied()
                    .filter(|&c| visible_local(c) && (db.symbol(c).kind.is_record() || db.symbol(c).kind == SymbolKind::TypeAlias))
                    .map(|c| parent_of(&db.qualified_name(c)))
                    .collect();
                if !homes.is_empty() && homes.iter().any(|h| *h != homes[0]) {
                    let mut s = scope();
                    loop {
                        if homes.contains(&s) {
                            ty.qual = format!("::{s}");
                            break;
                        }
                        if s.is_empty() {
                            break;
                        }
                        s = parent_of(&s);
                    }
                }
            } else if let Some(head_id) = db.names.lookup(&ty.head) {
                let mut s = scope();
                let mut buf = String::new();
                while !s.is_empty() {
                    let seg = s.rsplit("::").next().unwrap_or(&s);
                    let found = db.lookup(seg).iter().copied().any(|sc| {
                        if !db.symbol(sc).kind.is_scope() {
                            return false;
                        }
                        buf.clear();
                        db.write_qualified_name(sc, &mut buf);
                        buf == s
                            && db.children(sc).iter().copied().any(|c| {
                                let cs = db.symbol(c);
                                cs.name == head_id
                                    && visible_local(c)
                                    && (cs.kind.is_record() || cs.kind == SymbolKind::TypeAlias)
                            })
                    });
                    if found {
                        ty.qual = format!("::{s}");
                        break;
                    }
                    s = parent_of(&s);
                }
            }
        }
        for a in &mut ty.args {
            let stars = a.len() - a.trim_end_matches('*').len();
            if let Some(t) = parse_ty(&a[..a.len() - stars]) {
                *a = self.qualify(t, scope, file, offset).text() + &"*".repeat(stars);
            }
        }
        ty
    }

    /// [`Self::qualify`] for a type written in the declaration of `id`.
    fn qualify_in(&self, ty: Ty, id: SymbolId) -> Ty {
        let sym = self.idx.db.symbol(id);
        self.qualify(
            ty,
            &|| {
                let q = self.idx.db.qualified_name(id);
                q.rfind("::").map_or(String::new(), |i| q[..i].to_owned())
            },
            self.idx.file_index(self.idx.db.files.path(sym.file)),
            Some(sym.name_offset),
        )
    }

    /// [`Self::qualify`] for a type written at the use site described by `cx`.
    fn qualify_at(&self, cx: &Cx, ty: Ty) -> Ty {
        if ty.qual.is_empty() && self.is_enclosing_tparam(cx, &ty.head) {
            note_uncertain();
        }
        let fi = self.idx.file_index(cx.path);
        let db = &self.idx.db;
        self.qualify(
            ty,
            &|| {
                let scope_q = cx.scopes.iter().map(|&s| db.qualified_name(s)).max_by_key(String::len).unwrap_or_default();
                if let Some(enc) = self.enclosing_callable(fi, cx.offset) {
                    let enc_q = db.qualified_name(enc);
                    if !cx.scopes.iter().any(|&s| db.is_function_local(s)) && !enc_q.is_empty() {
                        return enc_q;
                    }
                }
                scope_q
            },
            fi,
            Some(cx.offset),
        )
    }

    /// Records `ids` may denote, following type aliases (`typedef struct _X X`,
    /// `using X = Y`) through their written target. Depth-limited, and each alias
    /// is expanded at most once with a small global budget: alias targets are
    /// looked up by bare name, so a name like `type` or `T` fans out to thousands
    /// of aliases and would otherwise explode (and read every file they live in).
    pub(super) fn resolve_records(&self, ids: impl IntoIterator<Item = SymbolId>) -> Vec<SymbolId> {
        self.resolve_kinds(ids, |k| k.is_record())
    }

    /// [`Self::resolve_records`] that also stops at enums, which can be written before `::`.
    pub(super) fn resolve_qualifiers(&self, ids: impl IntoIterator<Item = SymbolId>) -> Vec<SymbolId> {
        self.resolve_kinds(ids, |k| k.is_record() || k == SymbolKind::Enum)
    }

    fn resolve_kinds(&self, ids: impl IntoIterator<Item = SymbolId>, terminal: fn(SymbolKind) -> bool) -> Vec<SymbolId> {
        const MAX_ALIAS_EXPANSIONS: usize = 24;
        const MAX_FANOUT: usize = 32;
        let db = &self.idx.db;
        let mut out = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut expansions = 0;
        let mut work: Vec<(SymbolId, u8)> = ids.into_iter().map(|i| (self.idx.hier.canonical(i), 0)).collect();
        while let Some((id, depth)) = work.pop() {
            if !seen.insert(id) {
                continue;
            }
            match db.symbol(id).kind {
                k if terminal(k) => out.push(id),
                SymbolKind::TypeAlias if depth < 6 && expansions < MAX_ALIAS_EXPANSIONS => {
                    expansions += 1;
                    if let Some(t) = self.alias_target(id) {
                        let cands = self.scoped_candidates(id, &t);
                        // Records first: they end the chain, so aliases are only followed when none exist.
                        let records: Vec<_> = cands.iter().copied().filter(|&c| terminal(db.symbol(c).kind)).collect();
                        if !records.is_empty() {
                            work.extend(records.into_iter().take(MAX_FANOUT).map(|c| (c, depth + 1)));
                        } else if cands.len() <= MAX_FANOUT {
                            work.extend(cands.iter().filter(|&&c| c != id).map(|&c| (c, depth + 1)));
                        }
                    }
                }
                _ => {}
            }
        }
        out.sort_unstable();
        out.dedup();
        if out.len() > 1 || expansions >= MAX_ALIAS_EXPANSIONS {
            note_uncertain();
        }
        out
    }

    /// What `target`, written inside the declaration of `from`, can refer to: the
    /// symbols named `target` in the innermost enclosing scope that has any
    /// (`n::Foo::name`, then `n::name`, then `name`). Falls back to every symbol
    /// of that name when no enclosing scope declares it (using-directives, ADL).
    fn scoped_candidates(&self, from: SymbolId, target: &str) -> Vec<SymbolId> {
        const MAX_SCAN: usize = 4096;
        let db = &self.idx.db;
        let name = target.rsplit("::").next().unwrap_or(target);
        let all = db.lookup(name);
        if all.len() <= 1 || all.len() > MAX_SCAN {
            return all.to_vec();
        }
        let parents: Vec<(SymbolId, String)> = all.iter().filter(|&&c| c != from).map(|&c| (c, db.qualified_name(c))).collect();
        if target.contains("::") {
            let tail = format!("::{target}");
            let hits: Vec<SymbolId> = parents.iter().filter(|(_, q)| q == target || q.ends_with(&tail)).map(|&(c, _)| c).collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        let qualified = db.qualified_name(from);
        let mut scope = qualified.rfind("::").map_or("", |i| &qualified[..i]);
        loop {
            let hits: Vec<SymbolId> = parents
                .iter()
                .filter(|(_, q)| q.rfind("::").map_or("", |i| &q[..i]) == scope)
                .map(|&(c, _)| c)
                .collect();
            if !hits.is_empty() {
                return hits;
            }
            if scope.is_empty() {
                // No enclosing scope declares it, so every same-named symbol is a stranger until proven otherwise.
                note_guess();
                return all.to_vec();
            }
            scope = scope.rfind("::").map_or("", |i| &scope[..i]);
        }
    }

    /// The type name an alias is written in terms of, read from its declaration.
    /// The name `#define NAME Target` stands for, when the body is one (possibly qualified) identifier.
    pub(super) fn object_macro_target(&self, id: SymbolId) -> Option<String> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        let text = self.texts.text(db.files.path(s.file))?;
        let line = text.as_str().get(s.name_offset as usize..)?.lines().next()?;
        let body = line.strip_prefix(db.name(id))?;
        if !body.starts_with([' ', '\t']) {
            return None;
        }
        let body = body.split("//").next()?.trim();
        let ok = !body.is_empty() && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':') && !body.as_bytes()[0].is_ascii_digit();
        ok.then(|| body.trim_start_matches("::").to_owned())
    }

    fn alias_target(&self, id: SymbolId) -> Option<String> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        let text = self.texts.text(db.files.path(s.file))?;
        let src = text.as_str().get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(src);
        let mut i = 0;
        if toks.first().is_some_and(|t| t.is_keyword(Keyword::Using)) {
            i = toks.iter().position(|t| t.kind == K::Eq)? + 1;
        }
        while i < toks.len() {
            match toks[i].kind {
                K::Keyword => {
                    let elaborated = matches!(toks[i].keyword, Keyword::Struct | Keyword::Class | Keyword::Union | Keyword::Enum);
                    if elaborated && toks.get(i + 1).is_some_and(|t| t.kind == K::LBrace) {
                        return None;
                    }
                    i += 1;
                }
                K::ColonColon => i += 1,
                K::Ident => {
                    let mut j = i;
                    let mut path = toks[i].text(src).to_owned();
                    while toks.get(j + 1).is_some_and(|t| t.kind == K::ColonColon) && toks.get(j + 2).is_some_and(|t| t.kind == K::Ident) {
                        j += 2;
                        path.push_str("::");
                        path.push_str(toks[j].text(src));
                    }
                    return (toks[j].text(src) != db.name(id) || j > i).then_some(path);
                }
                _ => return None,
            }
        }
        None
    }

    /// Classes the expression ending at `end` (the position of the `.` or
    /// `->` that follows it) may denote.
    pub(super) fn receiver_types(&self, path: &str, text: &str, end: u32, scopes: &[SymbolId]) -> Vec<SymbolId> {
        let end = (end as usize).min(text.len());
        self.receiver_types_in(path, text, &sig_tokens(&text[..end]), end, scopes)
    }

    /// [`Self::receiver_types`] given the tokens of `text` before `end`.
    pub(super) fn receiver_types_in(&self, path: &str, text: &str, toks: &[Token], end: usize, scopes: &[SymbolId]) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let start = expr_start(toks);
        let expr = &toks[start..];
        if expr.is_empty() {
            return Vec::new();
        }
        if expr.len() == 1 && expr[0].text(text) == "this" {
            return scopes.iter().copied().filter(|&c| db.symbol(c).kind.is_record()).take(1).collect();
        }
        let cx = Cx { path, text, scopes, offset: end as u32 };
        let Some(mut ty) = self.expr_ty(&cx, &toks[..start], expr, 0) else { return Vec::new() };
        if text[end..].starts_with("->") {
            ty = self.arrow_ty(&cx, ty);
        }
        let ty = self.expand_alias(&cx, ty);
        let mut owners = self.resolve_records(self.lookup_ty(&ty));
        self.choose_specialization(&mut owners, (!ty.args.is_empty()).then_some(&ty.args[..]));
        owners
    }

    /// Enum declarations the expression `toks[expr_start..expr_end]` resolves to.
    pub(super) fn expr_enums_in(&self, path: &str, text: &str, toks: &[Token], expr_start: usize, expr_end: usize, scopes: &[SymbolId]) -> Vec<SymbolId> {
        if expr_start >= expr_end || expr_end > toks.len() {
            return Vec::new();
        }
        let cx = Cx { path, text, scopes, offset: toks[expr_start].start };
        let Some(ty) = self.expr_ty(&cx, &toks[..expr_start], &toks[expr_start..expr_end], 0) else {
            return Vec::new();
        };
        self.resolve_kinds(self.lookup_ty(&ty), |k| k == SymbolKind::Enum)
    }

    /// Type of the expression `expr`; `prefix` are the tokens before it, in
    /// which variables are looked up.
    fn expr_ty(&self, cx: &Cx, prefix: &[Token], expr: &[Token], depth: u8) -> Option<Ty> {
        if depth > MAX_DEPTH {
            return None;
        }
        if let Some(q) = top_level(expr, K::Question) {
            note_uncertain();
            let (yes, no) = match top_level(&expr[q + 1..], K::Colon) {
                Some(c) => (&expr[q + 1..q + 1 + c], &expr[q + 2 + c..]),
                None => (&expr[q + 1..], &expr[..0]),
            };
            return self.expr_ty(cx, prefix, yes, depth + 1).or_else(|| self.expr_ty(cx, prefix, no, depth + 1));
        }
        let mut start = 0;
        let mut derefs = 0;
        let mut addrs = 0u8;
        while let Some(t) = expr.get(start).filter(|t| {
            matches!(t.kind, K::Star | K::Amp | K::AmpAmp | K::Plus | K::Minus) || t.is_keyword(Keyword::Const)
        }) {
            derefs += (t.kind == K::Star) as usize;
            addrs += (t.kind == K::Amp) as u8;
            start += 1;
        }
        let (mut ty, mut i) = self.primary_ty(cx, prefix, expr, start, depth)?;
        while let Some(t) = expr.get(i) {
            match t.kind {
                K::Dot | K::Arrow => {
                    let recv = if t.kind == K::Arrow { self.arrow_ty(cx, ty) } else { ty };
                    let n = expr.get(i + 1).filter(|t| t.kind == K::Ident)?;
                    i += 2;
                    let mut targs = Vec::new();
                    if expr.get(i).is_some_and(|t| t.kind == K::Lt) {
                        let close = matching_fwd(expr, i)?;
                        targs = split_args(&expr[i + 1..close], cx.text);
                        i = close + 1;
                    }
                    let mut arity = None;
                    if expr.get(i).is_some_and(|t| t.kind == K::LParen) {
                        let close = matching_fwd(expr, i)?;
                        let inner = &expr[i + 1..close];
                        arity = Some(if inner.is_empty() { 0 } else { 1 + (0..inner.len()).filter(|&k| inner[k].kind == K::Comma && matching_back_depth0(inner, k)).count() });
                        i = close + 1;
                    }
                    ty = self.operator_ty_with_targs(cx, &recv, cx.text_of(n), arity, &targs)?;
                }
                K::LBracket => {
                    i = matching_fwd(expr, i)? + 1;
                    ty = if ty.ptr > 0 {
                        Ty { ptr: ty.ptr - 1, ..ty }
                    } else {
                        match self.operator_ty(cx, &ty, "operator[]").filter(|t| self.resolves(t)) {
                            Some(t) => t,
                            None => {
                                note_uncertain();
                                ty.args.first().and_then(|a| parse_ty(a)).unwrap_or(ty)
                            }
                        }
                    };
                }
                _ => break,
            }
        }
        for _ in 0..derefs {
            ty = self.deref_ty(cx, ty);
        }
        ty.ptr = ty.ptr.saturating_add(addrs);
        let Some(t) = expr.get(i) else { return Some(ty) };
        match t.kind {
            K::Eq | K::Comma | K::Semi => Some(ty),
            // Binary operator: only overloaded ones on class types yield members; arithmetic keeps the left type.
            _ => self.operator_ty(cx, &ty, &format!("operator{}", cx.text_of(t))).or_else(|| PRIMS.contains(&ty.head.as_str()).then_some(ty)),
        }
    }

    /// A primary expression at `expr[i..]` and the index just after it.
    fn primary_ty(&self, cx: &Cx, prefix: &[Token], expr: &[Token], mut i: usize, depth: u8) -> Option<(Ty, usize)> {
        let tx = |t: &Token| t.text(cx.text);
        if let Some(t) = expr.get(i).filter(|t| matches!(t.kind, K::String | K::Char | K::Number)) {
            let (head, ptr) = match t.kind {
                K::Number if tx(t).starts_with("0x") || !tx(t).contains(['.', 'e']) => ("int", 0),
                K::Number => ("double", 0),
                K::String => ("char", 1),
                _ => ("char", 0),
            };
            return Some((Ty { head: head.to_owned(), ptr, ..Ty::default() }, i + 1));
        }
        if let Some(t) = expr.get(i).filter(|t| t.kind == K::Ident && t.keyword == Keyword::Reserved) {
            match tx(t) {
                "true" | "false" => return Some((Ty { head: "bool".to_owned(), ptr: 0, ..Ty::default() }, i + 1)),
                "nullptr" => return Some((Ty { head: "nullptr_t".to_owned(), ptr: 1, ..Ty::default() }, i + 1)),
                _ => {}
            }
        }
        if expr.get(i).is_some_and(|t| t.kind == K::LParen) {
            let j = matching_fwd(expr, i)?;
            let inner = &expr[i + 1..j];
            let casting = expr.get(j + 1).is_some_and(|t| matches!(t.kind, K::Ident | K::LParen));
            if casting && let Some(t) = declared_type_tail(inner, cx.text).filter(|t| self.resolves(t)) {
                return Some((t, expr.len()));
            }
            return Some((self.expr_ty(cx, prefix, inner, depth + 1)?, j + 1));
        }
        let is_new = expr.get(i).is_some_and(|t| t.kind == K::Ident && tx(t) == "new");
        i += is_new as usize;

        let mut path: Vec<&str> = Vec::new();
        let mut targs: Vec<String> = Vec::new();
        loop {
            let t = expr.get(i).filter(|t| t.kind == K::Ident)?;
            path.push(tx(t));
            i += 1;
            if expr.get(i).is_some_and(|t| t.kind == K::Lt) {
                let close = matching_fwd(expr, i)?;
                if targs.is_empty() {
                    targs = split_args(&expr[i + 1..close], cx.text);
                }
                i = close + 1;
            }
            if expr.get(i).is_some_and(|t| t.kind == K::ColonColon) {
                i += 1;
            } else {
                break;
            }
        }
        let name = path.pop()?;
        let open = i;
        let called = expr.get(i).is_some_and(|t| matches!(t.kind, K::LParen | K::LBrace));
        if called {
            i = matching_fwd(expr, i)? + 1;
        }
        let ty = if is_new {
            self.qualify_at(cx, Ty { head: name.to_owned(), args: targs, qual: path.last().map(|q| q.to_string()).unwrap_or_default(), ptr: 1, vis: 0, vis_offset: None })
        } else if called && PASS_THROUGH.contains(&name) {
            note_uncertain();
            let args = &expr[open + 1..i - 1];
            let first = &args[..top_level(args, K::Comma).unwrap_or(args.len())];
            self.expr_ty(cx, prefix, first, depth + 1)?
        } else if called {
            let args = (expr[open].kind == K::LParen).then(|| &expr[open + 1..i - 1]);
            self.call_ty(cx, prefix, depth, path.last().copied(), name, &targs, args)?
        } else if let Some(q) = path.last() {
            let owners = self.resolve_records(self.idx.db.lookup(q).iter().copied());
            self.member_ty(cx, &owners, name, None)?
        } else {
            self.ident_ty(cx, prefix, name, depth)?
        };
        Some((ty, i))
    }

    fn resolves(&self, ty: &Ty) -> bool {
        !self.resolve_records(self.lookup_ty(ty)).is_empty()
    }

    /// Member `name` (usually an `operator…`) of the class `ty` names, or its bases.
    fn operator_ty(&self, cx: &Cx, ty: &Ty, name: &str) -> Option<Ty> {
        self.operator_ty_with_targs(cx, ty, name, None, &[])
    }

    fn operator_ty_with_targs(&self, cx: &Cx, ty: &Ty, name: &str, arity: Option<usize>, targs: &[String]) -> Option<Ty> {
        let ty = &self.expand_alias(cx, ty.clone());
        let mut owners = self.resolve_records(self.lookup_ty(ty));
        self.choose_specialization(&mut owners, (!ty.args.is_empty()).then_some(&ty.args[..]));
        self.member_ty_with_targs(cx, &owners, name, Some(ty), arity, targs)
    }

    /// Replaces an alias used as a type (`using Vec = eastl::vector<Foo>;`,
    /// `typedef ... Vec2;`) by what it spells, so its template arguments survive.
    fn expand_alias(&self, cx: &Cx, mut ty: Ty) -> Ty {
        let db = &self.idx.db;
        for _ in 0..4 {
            if !ty.args.is_empty() {
                break;
            }
            let cands = self.lookup_ty(&ty);
            if cands.iter().any(|&c| db.symbol(c).kind.is_record()) {
                break;
            }
            let aliases = cands.iter().copied().filter(|&c| db.symbol(c).kind == SymbolKind::TypeAlias);
            let preferred = aliases.clone().find(|c| db.symbol(*c).parent.is_some_and(|p| cx.scopes.contains(&p)));
            let next = preferred.into_iter().chain(aliases.take(8)).find_map(|a| self.alias_full_ty(cx, a).filter(|t| t.head != ty.head));
            match next {
                Some(t) => ty = Ty { ptr: t.ptr + ty.ptr, ..t },
                None => break,
            }
        }
        ty
    }

    /// The type reached through `->`.
    fn arrow_ty(&self, cx: &Cx, ty: Ty) -> Ty {
        let ty = self.expand_alias(cx, ty);
        if ty.ptr > 0 {
            return Ty { ptr: ty.ptr - 1, ..ty };
        }
        if let Some(t) = ty.smart_inner() {
            return t;
        }
        // `operator->` returns a pointer to the object.
        match self.operator_ty(cx, &ty, "operator->").filter(|t| self.resolves(t)) {
            Some(t) => Ty { ptr: t.ptr.saturating_sub(1), ..t },
            None => {
                note_uncertain();
                ty
            }
        }
    }

    /// The type of `*expr`.
    fn deref_ty(&self, cx: &Cx, ty: Ty) -> Ty {
        let ty = self.expand_alias(cx, ty);
        if ty.ptr > 0 {
            return Ty { ptr: ty.ptr - 1, ..ty };
        }
        if let Some(t) = ty.smart_inner() {
            return t;
        }
        match self.operator_ty(cx, &ty, "operator*").filter(|t| self.resolves(t)) {
            Some(t) => t,
            None => {
                note_uncertain();
                ty
            }
        }
    }

    /// Element type when iterating over a value of type `ty` in a range-for.
    fn element_ty(&self, cx: &Cx, ty: Ty) -> Option<Ty> {
        note_uncertain();
        let ty = self.expand_alias(cx, ty);
        if ty.head.contains("map") && ty.args.len() >= 2 {
            return container_alias("value_type", &ty);
        }
        if let Some(a) = ty.args.first() {
            return parse_ty(a);
        }
        match self.operator_ty(cx, &ty, "begin") {
            Some(it) => Some(self.deref_ty(cx, it)),
            None => Some(ty), // plain C array
        }
    }

    /// Type of a name declared with `auto` (possibly as one element of a structured binding).
    fn auto_decl_ty(&self, cx: &Cx, prefix: &[Token], d: Decl, depth: u8) -> Option<Ty> {
        match d {
            Decl::Ty(t) => Some(self.qualify_at(cx, t)),
            Decl::Auto { decl, start, end } => self.expr_ty(cx, &prefix[..decl], &prefix[start..end], depth + 1),
            Decl::Range { decl, start, end } => {
                let container = self.expr_ty(cx, &prefix[..decl], &prefix[start..end], depth + 1)?;
                self.element_ty(cx, container)
            }
            Decl::Bind(n, inner) => {
                let whole = self.auto_decl_ty(cx, prefix, *inner, depth)?;
                self.binding_ty(cx, &whole, n)
            }
        }
    }

    /// Type of the `n`th name in `auto [a, b, ...] = <value of type ty>`.
    fn binding_ty(&self, cx: &Cx, ty: &Ty, n: usize) -> Option<Ty> {
        let ty = &self.expand_alias(cx, ty.clone());
        if matches!(ty.head.as_str(), "pair" | "tuple") {
            return ty.args.get(n).and_then(|a| parse_ty(a));
        }
        if ty.head == "array" {
            return ty.args.first().and_then(|a| parse_ty(a));
        }
        let db = &self.idx.db;
        let mut owners = self.resolve_records(self.lookup_ty(ty));
        self.choose_specialization(&mut owners, (!ty.args.is_empty()).then_some(&ty.args[..]));
        let owner = *owners.first()?;
        let field = db.children(owner).iter().copied().filter(|&m| db.symbol(m).kind == SymbolKind::Field && !db.symbol(m).flags.contains(crate::symbols::SymbolFlags::STATIC)).nth(n)?;
        let t = self.decl_ty(cx, field)?;
        Some(self.instantiate(cx, t, owner, ty))
    }

    /// Inferred type of the `auto` local `name` declared at `decl_offset`, as written (`Foo<Bar>`).
    pub(super) fn local_type(&self, path: &str, text: &str, name: &str, decl_offset: u32) -> Option<String> {
        self.local_type_with_ptr(path, text, name, decl_offset).map(|(t, _)| t)
    }

    /// Inferred type and pointer indirection count of the `auto` local `name` declared at `decl_offset`.
    pub(super) fn local_type_with_ptr(&self, path: &str, text: &str, name: &str, decl_offset: u32) -> Option<(String, u8)> {
        // Keep tokens up to the end of the declaring statement (or range-for header).
        let mut depth = 0i32;
        let mut cut = text.len();
        for (k, &b) in text.as_bytes().iter().enumerate().skip(decl_offset as usize) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth < 0 {
                        cut = k + 1;
                        break;
                    }
                }
                b';' if depth <= 0 => {
                    cut = k + 1;
                    break;
                }
                _ => {}
            }
        }
        let scopes = self.scopes_at(self.idx.file_index(path), decl_offset);
        let cx = Cx { path, text, scopes: &scopes, offset: decl_offset };
        let toks = sig_tokens(&text[..cut]);
        let ty = self.ident_ty(&cx, &toks, name, 0)?;
        Some((ty.text(), ty.ptr))
    }

    /// Type of the variable, parameter, field or `this` called `name`.
    fn ident_ty(&self, cx: &Cx, prefix: &[Token], name: &str, depth: u8) -> Option<Ty> {
        let db = &self.idx.db;
        if name == "this" {
            let c = cx.scopes.iter().copied().find(|&c| db.symbol(c).kind.is_record())?;
            return Some(Ty { ptr: 1, ..self.ty_of(c) });
        }
        let local_prefix = match cx.scopes.iter().copied().find(|&sc| db.symbol(sc).kind.is_callable()) {
            Some(fn_id) => {
                let fn_start = db.symbol(fn_id).extent_start;
                &prefix[prefix.partition_point(|t| t.start < fn_start)..]
            }
            None => prefix,
        };
        match declared_before(local_prefix, cx.text, name, self.query_id) {
            Some(Decl::Ty(t)) => return Some(self.qualify_at(cx, t)),
            Some(d) => return self.auto_decl_ty(cx, local_prefix, d, depth),
            None => {}
        }
        let (in_scope, in_bases) = self.scope_set(cx.scopes);
        for owner in in_scope.into_iter().chain(in_bases) {
            for &m in db.children(owner) {
                if db.name(m) == name && matches!(db.symbol(m).kind, SymbolKind::Field | SymbolKind::Variable) {
                    return self.decl_ty(cx, m);
                }
            }
        }
        if depth <= MAX_DEPTH {
            let mut global_var_hits = 0usize;
            let mut global_var_ty: Option<Ty> = None;
            for &id in db.lookup(name) {
                let s = db.symbol(id);
                if s.kind == SymbolKind::Variable && s.parent.is_none() {
                    if let Some(ty) = self.decl_ty(cx, id) {
                        global_var_hits += 1;
                        if global_var_ty.is_none() {
                            global_var_ty = Some(ty);
                        }
                    }
                } else if s.kind == SymbolKind::Macro {
                    let mty = self.source_of(cx, s, |src| {
                        let body = src.get(s.name_offset as usize..(s.extent_end as usize).min(src.len()))?;
                        let mtoks = sig_tokens(body);
                        if mtoks.len() < 2 {
                            return None;
                        }
                        // Function-like `#define F(x)` has `(` immediately abutting the macro name.
                        if mtoks[1].kind == K::LParen && mtoks[1].start == mtoks[0].end() {
                            return None;
                        }
                        self.expr_ty(cx, &[], &mtoks[1..], depth + 1)
                    });
                    if mty.is_some() {
                        note_uncertain();
                        return mty;
                    }
                }
            }
            if global_var_hits > 1 {
                note_uncertain();
            }
            if global_var_ty.is_some() {
                return global_var_ty;
            }
        }
        None
    }

    /// Result type of calling `name` (optionally qualified by `qual`). With the
    /// call's `args` (and the expression `prefix` they are evaluated in), the
    /// overload whose parameter types fit the argument types best is chosen.
    #[allow(clippy::too_many_arguments)]
    fn call_ty(&self, cx: &Cx, prefix: &[Token], depth: u8, qual: Option<&str>, name: &str, targs: &[String], args: Option<&[Token]>) -> Option<Ty> {
        if name.ends_with("_cast") {
            return targs.first().and_then(|a| parse_ty(a));
        }
        if MAKE_SMART.contains(&name) {
            note_uncertain();
            return targs.first().map(|a| Ty { head: "unique_ptr".to_owned(), args: vec![a.clone()], ..Ty::default() });
        }
        let db = &self.idx.db;
        let fi = self.idx.file_index(cx.path);
        if !self.resolve_records(db.lookup(name).iter().copied().filter(|&c| self.function_local_visible(c, fi, cx.offset))).is_empty() {
            return Some(self.qualify_at(cx, Ty { head: name.to_owned(), args: targs.to_vec(), qual: qual.unwrap_or_default().to_owned(), ptr: 0, vis: 0, vis_offset: None }));
        }
        let (in_scope, in_bases) = self.scope_set(cx.scopes);
        let is_fn = |c: SymbolId| db.name(c) == name && matches!(db.symbol(c).kind, SymbolKind::Function | SymbolKind::Method);
        let qual_ok = |c: SymbolId| qual.is_none_or(|q| db.symbol(c).parent.is_some_and(|p| db.name(p) == q));
        let (rec_scopes, ns_scopes): (Vec<SymbolId>, Vec<SymbolId>) = in_scope.into_iter().partition(|&o| db.symbol(o).kind.is_record());
        let mut cands: Vec<SymbolId> = rec_scopes
            .into_iter()
            .chain(in_bases)
            .chain(ns_scopes)
            .flat_map(|o| db.children(o).iter().copied())
            .filter(|&c| is_fn(c) && qual_ok(c))
            .collect();
        // Methods of unrelated classes are not candidates for an unqualified call.
        let global = db.lookup(name).iter().copied().filter(|&c| is_fn(c) && qual_ok(c));
        let global: Vec<SymbolId> = global.collect();
        let free = |c: &SymbolId| qual.is_some() || db.symbol(*c).parent.is_none_or(|p| !db.symbol(p).kind.is_record());
        cands.extend(global.iter().copied().filter(free));
        if cands.is_empty() {
            cands = global;
        }
        if cands.len() > 1 {
            note_uncertain();
        }
        let Some(args) = args.filter(|_| cands.len() > 1) else {
            return cands.into_iter().find_map(|c| self.decl_ty(cx, c).map(|t| self.instantiate_callable(cx, t, c, targs)));
        };
        let arg_tys: Vec<Option<Ty>> = split_call_args(args).into_iter().map(|a| self.expr_ty(cx, prefix, a, depth + 1)).collect();
        let mut best: Option<((bool, i32, bool), Ty)> = None;
        for c in cands {
            let Some(ret) = self.decl_ty(cx, c).map(|t| self.instantiate_callable(cx, t, c, targs)) else { continue };
            let (fits, score) = self.call_fit(cx, c, &arg_tys);
            let key = (fits, score, ret.head != "void");
            if best.as_ref().is_none_or(|(k, _)| key > *k) {
                best = Some((key, ret));
            }
        }
        best.map(|(_, t)| t)
    }

    /// Of equally ranked overloads of the call at `toks[i]`, those whose
    /// parameter types fit the arguments best. Unchanged when no argument type is known.
    pub(super) fn best_overloads(&self, path: &str, text: &str, toks: &[Token], i: usize, cands: Vec<SymbolId>) -> Vec<SymbolId> {
        if cands.len() > 1 {
            note_uncertain();
        }
        let open = i + 1;
        let Some(close) = matching_fwd(toks, open) else { return cands };
        let scopes = self.scopes_at(self.idx.file_index(path), toks[i].start);
        let cx = Cx { path, text, scopes: &scopes, offset: toks[i].start };
        let arg_tys: Vec<Option<Ty>> = split_call_args(&toks[open + 1..close]).into_iter().map(|a| self.expr_ty(&cx, &toks[..=open], a, 1)).collect();
        if arg_tys.iter().all(Option::is_none) {
            return cands;
        }
        let fits: Vec<(SymbolId, (bool, i32))> = cands.iter().map(|&c| (c, self.call_fit(&cx, c, &arg_tys))).collect();
        let best = fits.iter().map(|f| f.1).max();
        fits.into_iter().filter(|f| Some(f.1) == best).map(|f| f.0).collect()
    }

    /// Parameter types of the function `s` declares (and whether each has a
    /// default), and whether it is variadic.
    fn param_tys(&self, cx: &Cx, id: SymbolId) -> Option<std::sync::Arc<Params>> {
        let cache = &self.idx.param_cache.0;
        if let Ok(c) = cache.read()
            && let Some(hit) = c.get(&(id.index() as u32))
        {
            return hit.clone();
        }
        let parsed = self.parse_param_tys(cx, self.idx.db.symbol(id)).map(std::sync::Arc::new);
        if let Ok(mut c) = cache.write() {
            c.insert(id.index() as u32, parsed.clone());
        }
        parsed
    }

    fn parse_param_tys(&self, cx: &Cx, s: &crate::symbols::Symbol) -> Option<Params> {
        self.source_of(cx, s, |src| {
            let head = src.get(s.name_offset as usize..(s.name_offset as usize + 600).min(s.extent_end as usize).min(src.len()))?;
            let toks = sig_tokens(head);
            let mut open = toks.iter().position(|t| t.kind == K::LParen)?;
            if toks.first().is_some_and(|t| t.keyword == Keyword::Operator)
                && open == 1
                && toks.get(2).is_some_and(|t| t.kind == K::RParen)
                && toks.get(3).is_some_and(|t| t.kind == K::LParen)
            {
                open = 3;
            }
            let close = matching_fwd(&toks, open)?;
            let inner = &toks[open + 1..close];
            let mut out: Vec<(Option<Ty>, bool)> = Vec::new();
            let mut has_pack = false;
            if !(inner.is_empty() || (inner.len() == 1 && inner[0].text(head) == "void")) {
                for p in split_call_args(inner) {
                    if p.len() == 1 && p[0].kind == K::Ellipsis {
                        has_pack = false;
                        continue; // C-style `...` adds variadicity, not a required parameter.
                    }
                    let def = top_level(p, K::Eq);
                    let mut ty = &p[..def.unwrap_or(p.len())];
                    let is_pack = ty.iter().any(|t| t.kind == K::Ellipsis);
                    if is_pack {
                        if ty.len() >= 2 && ty[ty.len() - 1].kind == K::Ident && ty[ty.len() - 2].kind == K::Ellipsis {
                            ty = &ty[..ty.len() - 1];
                        }
                        if ty.last().is_some_and(|t| t.kind == K::Ellipsis) {
                            ty = &ty[..ty.len() - 1];
                        }
                        out.push((declared_type_tail(ty, head), true));
                        has_pack = true;
                    } else {
                        let named = |t: &Token| matches!(t.kind, K::Ident | K::Gt | K::Star | K::Amp | K::AmpAmp);
                        if ty.len() >= 2 && ty[ty.len() - 1].kind == K::Ident && named(&ty[ty.len() - 2]) {
                            ty = &ty[..ty.len() - 1];
                        }
                        out.push((declared_type_tail(ty, head), def.is_some()));
                        has_pack = false;
                    }
                }
            }
            Some((out, inner.iter().any(|t| t.kind == K::Ellipsis), has_pack))
        })
    }

    /// Whether `c` accepts `args.len()` arguments and how well its parameter
    /// types match the argument types (higher is better).
    fn call_fit(&self, cx: &Cx, c: SymbolId, args: &[Option<Ty>]) -> (bool, i32) {
        let Some(parsed) = self.param_tys(cx, c) else {
            return (true, 0);
        };
        let (params, variadic) = (&parsed.0, parsed.1);
        let n = args.len();
        let required = params.iter().filter(|p| !p.1).count();
        let fits = n >= required && (variadic || n <= params.len());
        let mut score = 0;
        for (a, (p, _)) in args.iter().zip(params.iter()) {
            let (Some(a), Some(p)) = (a, p) else { continue };
            score += self.arg_fit(cx, a, p, true);
        }
        (fits, score)
    }

    /// How well an argument of type `arg` fits a parameter of type `param`:
    /// 2 same type, 1 derived-to-base or compatible built-ins, 0 through an
    /// implicit conversion (when `conv`) or unknown, negative for a mismatch.
    fn arg_fit(&self, cx: &Cx, arg: &Ty, param: &Ty, conv: bool) -> i32 {
        if arg.head == "nullptr_t" {
            return if param.ptr > 0 || param.head == "nullptr_t" { 2 } else { -4 };
        }
        let rec = |t: &Ty| self.resolve_records(self.lookup_ty(t)).first().copied();
        let (ra, rp) = (rec(arg), rec(param));
        if arg.ptr != param.ptr {
            if param.head == "void" && param.ptr > 0 && arg.ptr > 0 {
                return 0;
            }
            if conv && param.ptr == 0 && rp.is_some_and(|p| self.converts_via_ctor(cx, p, arg)) {
                return 0;
            }
            // A bare template parameter or unresolved name could be a pointer itself.
            let known = |t: &Ty, r: Option<SymbolId>| r.is_some() || t.head == "void" || PRIMS.contains(&t.head.as_str());
            return if known(arg, ra) && known(param, rp) { -4 } else { 0 };
        }
        if arg.head == param.head && (ra.is_none() || rp.is_none() || ra == rp) {
            return 2;
        }
        if arg.ptr > 0 && param.head == "void" && param.ptr == 1 {
            return 0;
        }
        let (ap, pp) = (PRIMS.contains(&arg.head.as_str()), PRIMS.contains(&param.head.as_str()));
        match (ra, rp) {
            (Some(a), Some(p)) => {
                if self.idx.hier.is_a(a, p) {
                    1
                } else if conv && arg.ptr == 0 && (self.converts_via_ctor(cx, p, arg) || self.converts_via_operator(cx, a, param)) {
                    0
                } else {
                    -3
                }
            }
            (Some(a), None) if pp => {
                if conv && arg.ptr == 0 && self.converts_via_operator(cx, a, param) { 0 } else { -3 }
            }
            (None, Some(p)) if ap => {
                if conv && self.converts_via_ctor(cx, p, arg) { 0 } else { -3 }
            }
            (None, None) if ap && pp => {
                if arg.ptr > 0 {
                    -4
                } else if prim_family(&arg.head) == prim_family(&param.head) {
                    1
                } else {
                    -1
                }
            }
            _ => 0,
        }
    }

    /// Whether a value of type `arg` converts to the class `target` through a
    /// non-explicit constructor callable with one argument.
    fn converts_via_ctor(&self, cx: &Cx, target: SymbolId, arg: &Ty) -> bool {
        let db = &self.idx.db;
        db.children(target).iter().copied().filter(|&m| db.symbol(m).kind == SymbolKind::Constructor && !db.symbol(m).flags.contains(crate::symbols::SymbolFlags::EXPLICIT)).any(|m| {
            let Some(parsed) = self.param_tys(cx, m) else { return false };
            let params = &parsed.0;
            let required = params.iter().filter(|p| !p.1).count();
            required <= 1 && params.first().and_then(|p| p.0.as_ref()).is_some_and(|p| self.arg_fit(cx, arg, p, false) > 0)
        })
    }

    /// Whether the class `source` has a non-explicit conversion operator to `target`.
    fn converts_via_operator(&self, cx: &Cx, source: SymbolId, target: &Ty) -> bool {
        let db = &self.idx.db;
        let mut owners = vec![source];
        self.idx.hier.all_bases(source, &mut owners);
        owners.iter().any(|&o| {
            db.children(o).iter().any(|&m| {
                let s = db.symbol(m);
                if s.kind != SymbolKind::Method || s.flags.contains(crate::symbols::SymbolFlags::EXPLICIT) {
                    return false;
                }
                // Conversion operators are named by their target type: `operator int`, `operator const char*`.
                let Some(to) = db.name(m).strip_prefix("operator ") else { return false };
                !matches!(to, "new" | "delete" | "new[]" | "delete[]" | "co_await") && parse_ty(to).is_some_and(|t| self.arg_fit(cx, &t, target, false) > 0)
            })
        })
    }

    /// Type of member `name` (field type or method return type) of `owners` or their bases.
    /// `recv` is the instantiated type the member is accessed on; template
    /// parameters in the member's type are replaced by its arguments.
    fn member_ty(&self, cx: &Cx, owners: &[SymbolId], name: &str, recv: Option<&Ty>) -> Option<Ty> {
        self.member_ty_n(cx, owners, name, recv, None)
    }

    /// Record types that a non-pointer field `field` has (unwrapping type aliases and specializations).
    pub(super) fn field_records(&self, path: &str, text: &str, offset: u32, field: SymbolId) -> Vec<SymbolId> {
        let scopes = self.scopes_at(self.idx.file_index(path), offset);
        let cx = Cx { path, text, scopes: &scopes, offset };
        let Some(ty) = self.decl_ty(&cx, field).filter(|t| t.ptr == 0) else { return Vec::new() };
        let ty = self.expand_alias(&cx, ty);
        let mut recs = self.resolve_records(self.lookup_ty(&ty));
        self.choose_specialization(&mut recs, (!ty.args.is_empty()).then_some(&ty.args[..]));
        recs
    }

    /// `(required, maximum)` argument counts of the function declared by `s`.
    fn arity_range(&self, cx: &Cx, s: &crate::symbols::Symbol) -> Option<(usize, usize)> {
        self.source_of(cx, s, |src| {
            let head = src.get(s.name_offset as usize..(s.name_offset as usize + 600).min(s.extent_end as usize).min(src.len()))?;
            let toks = sig_tokens(head);
            let open = toks.iter().position(|t| t.kind == K::LParen)?;
            let close = matching_fwd(&toks, open)?;
            let inner = &toks[open + 1..close];
            if inner.is_empty() || (inner.len() == 1 && inner[0].text(head) == "void") {
                return Some((0, 0));
            }
            let (mut depth, mut total, mut defaulted, mut has_default) = (0i32, 1usize, 0usize, false);
            for t in inner {
                match t.kind {
                    K::Lt | K::LParen | K::LBracket | K::LBrace => depth += 1,
                    K::Gt | K::RParen | K::RBracket | K::RBrace => depth -= 1,
                    K::Eq if depth == 0 => has_default = true,
                    K::Comma if depth == 0 => {
                        total += 1;
                        defaulted += has_default as usize;
                        has_default = false;
                    }
                    _ => {}
                }
            }
            defaulted += has_default as usize;
            let variadic = inner.iter().any(|t| t.kind == K::Ellipsis);
            Some((total - defaulted, if variadic { usize::MAX } else { total }))
        })
    }

    /// [`Self::member_ty`] for a call with `arity` arguments: among overloads
    /// the one that accepts that many arguments and returns a value wins.
    fn member_ty_n(&self, cx: &Cx, owners: &[SymbolId], name: &str, recv: Option<&Ty>, arity: Option<usize>) -> Option<Ty> {
        self.member_ty_with_targs(cx, owners, name, recv, arity, &[])
    }

    fn member_ty_with_targs(&self, cx: &Cx, owners: &[SymbolId], name: &str, recv: Option<&Ty>, arity: Option<usize>, targs: &[String]) -> Option<Ty> {
        if owners.len() > 1 {
            note_uncertain();
        }
        let db = &self.idx.db;
        // Each class to search with the type its template parameters are bound by
        // (bases get theirs from the arguments written in the derived class's base list).
        let mut chain: Vec<(SymbolId, Option<Ty>)> = owners.iter().map(|&o| (o, recv.cloned())).collect();
        let mut i = 0;
        while i < chain.len() && chain.len() < 64 {
            let (o, r) = chain[i].clone();
            for &b in self.idx.hier.bases(o) {
                if !chain.iter().any(|(c, _)| *c == b) {
                    let bty = r.as_ref().and_then(|r| self.base_ty(cx, o, r, b));
                    chain.push((b, bty));
                }
            }
            i += 1;
        }
        chain.iter().find_map(|(o, r)| {
            let mut best: Option<((bool, bool), Ty)> = None;
            let mut matched = 0usize;
            for m in db.children(*o).iter().copied().filter(|&m| db.name(m) == name && matches!(db.symbol(m).kind, SymbolKind::Field | SymbolKind::Variable | SymbolKind::Function | SymbolKind::Method)) {
                let Some(ty) = self.decl_ty(cx, m) else { continue };
                matched += 1;
                let ty = match r {
                    Some(r) => self.instantiate(cx, ty, *o, r),
                    None => ty,
                };
                let ty = self.instantiate_callable(cx, ty, m, targs);
                let is_fn = matches!(db.symbol(m).kind, SymbolKind::Function | SymbolKind::Method);
                let fits = match (arity, is_fn) {
                    (Some(n), true) => self.arity_range(cx, db.symbol(m)).is_none_or(|(lo, hi)| (lo..=hi).contains(&n)),
                    _ => true,
                };
                let key = (fits, ty.head != "void");
                if best.as_ref().is_none_or(|(k, _)| key > *k) {
                    best = Some((key, ty));
                }
            }
            if matched > 1 {
                note_uncertain();
            }
            best.map(|(_, t)| t)
        })
    }

    /// `base` as written in the base list of `derived` (`: public vector<T, A>`),
    /// with `derived`'s template parameters replaced from `recv`.
    fn base_ty(&self, cx: &Cx, derived: SymbolId, recv: &Ty, base: SymbolId) -> Option<Ty> {
        let db = &self.idx.db;
        let s = db.symbol(derived);
        let bname = db.name(base);
        let written = self.source_of(cx, s, |src| {
            let head = src.get(s.name_offset as usize..(s.name_offset as usize + 600).min(s.extent_end as usize).min(src.len()))?;
            let toks = sig_tokens(head);
            let colon = toks.iter().position(|t| t.kind == K::Colon)?;
            let end = toks.iter().position(|t| t.kind == K::LBrace).unwrap_or(toks.len());
            let i = (colon..end).find(|&i| toks[i].kind == K::Ident && toks[i].text(head) == bname && toks.get(i + 1).is_some_and(|t| t.kind == K::Lt))?;
            let close = matching_fwd(&toks, i + 1)?;
            Some(split_args(&toks[i + 2..close], head))
        })?;
        let base_ty = self.ty_of(base);
        Some(self.instantiate(cx, Ty { head: bname.to_owned(), args: written, qual: base_ty.qual, ptr: 0, vis: base_ty.vis, vis_offset: base_ty.vis_offset }, derived, recv))
    }

    /// Substitutes explicit call-site template arguments (`fn<Args>(...)`) into `ty`.
    fn instantiate_callable(&self, cx: &Cx, ty: Ty, fn_id: SymbolId, targs: &[String]) -> Ty {
        if targs.is_empty() {
            return ty;
        }
        let params = self.template_params(cx, fn_id);
        if params.is_empty() {
            return ty;
        }
        let args: Vec<String> = targs
            .iter()
            .map(|a| {
                let stars = a.len() - a.trim_end_matches('*').len();
                match parse_ty(&a[..a.len() - stars]) {
                    Some(t) => self.qualify_at(cx, t).text() + &"*".repeat(stars),
                    None => a.clone(),
                }
            })
            .collect();
        let recv = Ty { args, ..Ty::default() };
        let mut out = self.subst(cx, ty, fn_id, &params, &recv, 0);
        // Specializations of an instantiated return type are visible at the call site, not only in the header declaring the template.
        out.vis = self.idx.file_index(cx.path).map_or(0, |f| f as u32 + 1);
        out
    }

    /// `ty`, written inside template `owner`, as seen from `recv = owner<args>`.
    fn instantiate(&self, cx: &Cx, ty: Ty, owner: SymbolId, recv: &Ty) -> Ty {
        let params = self.template_params(cx, owner);
        if params.is_empty() {
            return ty;
        }
        if self.idx.db.symbol(owner).flags.contains(crate::symbols::SymbolFlags::SPECIALIZATION) {
            // `struct X<T*>`: each parameter is bound by where it appears in the written arguments.
            let written = self.spec_args(owner);
            let args = params
                .iter()
                .map(|p| {
                    let k = written.iter().position(|w| w.trim_end_matches('*') == p)?;
                    let stars = written[k].len() - p.len();
                    let a = recv.args.get(k)?;
                    Some(a[..a.len().saturating_sub(stars)].to_owned())
                })
                .map(Option::unwrap_or_default)
                .collect();
            return self.subst(cx, ty, owner, &params, &Ty { head: recv.head.clone(), args, qual: recv.qual.clone(), ptr: recv.ptr, vis: recv.vis, vis_offset: recv.vis_offset }, 0);
        }
        self.subst(cx, ty, owner, &params, recv, 0)
    }

    fn subst(&self, cx: &Cx, ty: Ty, owner: SymbolId, params: &[String], recv: &Ty, depth: u8) -> Ty {
        if depth > 6 {
            note_uncertain();
            return ty;
        }
        if let Some(i) = params.iter().position(|p| *p == ty.head) {
            return match recv.args.get(i).and_then(|a| parse_ty(a)) {
                Some(t) => Ty { ptr: t.ptr + ty.ptr, ..t },
                None => {
                    note_uncertain();
                    ty
                }
            };
        }
        if ty.args.is_empty() {
            let own = self.idx.db.children(owner).iter().copied().find(|&m| self.idx.db.name(m) == ty.head && self.idx.db.symbol(m).kind == SymbolKind::TypeAlias);
            let expanded = match own {
                Some(m) => self.alias_full_ty(cx, m),
                None => container_alias(&ty.head, &self.subst_args(cx, recv, owner, params, recv, depth)),
            };
            if let Some(t) = expanded {
                return self.subst(cx, t, owner, params, recv, depth + 1);
            }
        }
        self.subst_args(cx, &ty, owner, params, recv, depth)
    }

    fn subst_args(&self, cx: &Cx, ty: &Ty, owner: SymbolId, params: &[String], recv: &Ty, depth: u8) -> Ty {
        let args = ty
            .args
            .iter()
            .map(|a| match parse_ty(a) {
                Some(t) => self.subst(cx, t, owner, params, recv, depth + 1).text(),
                None => a.clone(),
            })
            .collect();
        Ty { head: ty.head.clone(), args, qual: ty.qual.clone(), ptr: ty.ptr, vis: ty.vis, vis_offset: ty.vis_offset }
    }

    /// Source text of the file declaring `s`.
    fn source_of<R>(&self, cx: &Cx, s: &crate::symbols::Symbol, f: impl FnOnce(&str) -> Option<R>) -> Option<R> {
        let fpath = self.idx.db.files.path(s.file);
        let t = if fpath == cx.path { None } else { self.texts.text(fpath) };
        f(t.as_ref().map(|t| t.as_str()).unwrap_or(cx.text))
    }

    /// Names of the template parameters of `id`, read from the `template<...>`
    /// header written just before its declaration.
    fn template_params(&self, cx: &Cx, id: SymbolId) -> Vec<String> {
        let s = self.idx.db.symbol(id);
        if !s.flags.contains(crate::symbols::SymbolFlags::TEMPLATE) {
            return Vec::new();
        }
        self.source_of(cx, s, |src| template_header(src, s.extent_start as usize).map(|h| h.params.into_iter().map(|p| p.name).collect())).unwrap_or_default()
    }

    /// The type a `using X = T;` / `typedef T X;` declaration spells, with its arguments.
    fn alias_full_ty(&self, cx: &Cx, id: SymbolId) -> Option<Ty> {
        let s = self.idx.db.symbol(id);
        let name = self.idx.db.name(id);
        self.source_of(cx, s, |text| {
            let src = text.get(s.extent_start as usize..s.extent_end as usize)?;
            let toks = sig_tokens(src);
            let (lo, hi) = if toks.first()?.is_keyword(Keyword::Using) {
                let eq = toks.iter().position(|t| t.kind == K::Eq)?;
                (eq + 1, toks.len() - toks.last().is_some_and(|t| t.kind == K::Semi) as usize)
            } else {
                (1, toks.iter().rposition(|t| t.kind == K::Ident && t.text(src) == name)?)
            };
            declared_type_tail(toks.get(lo..hi)?, src)
        })
        .map(|t| self.qualify_in(t, id))
    }

    /// Written type of a declaration: a field/variable's type or a function's return type.
    fn decl_ty(&self, cx: &Cx, id: SymbolId) -> Option<Ty> {
        if let Some(raw) = self.idx.db.macro_return_type(id) {
            let toks = sig_tokens(raw);
            return declared_type_tail(&toks, raw)
                .filter(|t| t.head != "auto")
                .map(|t| self.qualify_in(t, id));
        }
        let s = self.idx.db.symbol(id);
        self.source_of(cx, s, |src| {
            let slice = src.get(s.extent_start.min(s.name_offset) as usize..s.name_offset as usize)?;
            let toks = sig_tokens(slice);
            // `Foo arr[10];` decays to `Foo*` in expressions; mark uncertain so proof-mode
            // doesn't treat an array as a non-pointer value.
            if matches!(s.kind, SymbolKind::Field | SymbolKind::Variable) {
                let after_start = (s.name_offset as usize + self.idx.db.name(id).len()).min(src.len());
                if let Some(after) = src.get(after_start..(s.extent_end as usize).min(src.len()))
                    && after.trim_start().starts_with('[')
                {
                    note_uncertain();
                }
            }
            // `struct [Name] { ... } name;`: the type is the written name, or for an unnamed
            // one the name the parser gave it after the member.
            if toks.last().is_some_and(|t| t.kind == K::RBrace) {
                let scope = s.parent.map(|p| self.idx.db.qualified_name(p)).unwrap_or_default();
                let written = toks.get(1).filter(|t| t.kind == K::Ident).map(|t| t.text(slice).to_owned());
                let head = written.unwrap_or_else(|| format!("<anon {}>", self.idx.db.name(id)));
                return Some(Ty { head, qual: format!("::{scope}"), ..Ty::default() });
            }
            declared_type_tail(&toks, slice).filter(|t| t.head != "auto")
        })
        .map(|t| self.qualify_in(t, id))
    }

    /// The class (or other type) `id` itself, written fully qualified.
    fn ty_of(&self, id: SymbolId) -> Ty {
        let db = &self.idx.db;
        let q = db.qualified_name(id);
        let scope = q.rfind("::").map_or("", |i| &q[..i]);
        let sym = db.symbol(id);
        let vis = self.idx.file_index(db.files.path(sym.file)).map_or(0, |f| f as u32 + 1);
        Ty { head: db.name(id).to_owned(), args: Vec::new(), qual: format!("::{scope}"), ptr: 0, vis, vis_offset: Some(sym.name_offset) }
    }

    /// Resolves the receiver of `.` or `->` at `toks[op_idx]` in proof mode.
    /// Returns `Some` only when every resolution step was completely certain
    /// (no heuristics, no guesses, no ambiguous overloads or aliases).
    pub(crate) fn resolve_certain_receiver(&self, path: &str, text: &str, toks: &[Token], op_idx: usize, scopes: &[SymbolId]) -> Option<CertainReceiver> {
        clear_certainty();
        let cur_fi = self.idx.file_index(path)?;
        // Template parameters can shadow real class names (e.g. `template <class Node>`)
        // and dependent expressions inside templates cannot be proven without instantiation.
        if self.in_template_scope(Some(cur_fi), toks[op_idx].start)
            || scopes.iter().any(|&sc| self.idx.db.symbol(sc).flags.contains(crate::symbols::SymbolFlags::TEMPLATE))
        {
            return None;
        }
        let recv_start = expr_start(&toks[..op_idx]);
        if recv_start >= op_idx {
            return None;
        }
        let cx = Cx { path, text, scopes, offset: toks[op_idx].start };
        let ty = self.expr_ty(&cx, &toks[..recv_start], &toks[recv_start..op_idx], 0)?;
        if take_uncertain() {
            return None;
        }
        let expanded = self.expand_alias(&cx, ty);
        if take_uncertain() || !expanded.args.is_empty() {
            return None;
        }
        let fn_prefix = self.enclosing_callable(Some(cur_fi), toks[op_idx].start).map(|fn_id| {
            let fn_start = self.idx.db.symbol(fn_id).extent_start;
            &toks[toks.partition_point(|t| t.start < fn_start)..op_idx]
        });
        if fn_prefix.is_some_and(|fp| has_local_record_def(fp, text, &expanded.head)) {
            return None;
        }
        let recs = self.resolve_records(self.lookup_ty(&expanded));
        if take_uncertain() || recs.len() != 1 {
            return None;
        }
        let record = recs[0];
        if fn_prefix.is_some_and(|fp| {
            let rname = self.idx.db.name(record);
            rname != expanded.head && has_local_record_def(fp, text, rname)
        }) {
            return None;
        }
        let reachable = self.idx.reachable_files(cur_fi);
        let is_reachable = |sym: SymbolId| -> bool {
            let file_path = self.idx.db.files.path(self.idx.db.symbol(sym).file);
            self.idx.file_index(file_path).is_some_and(|f| f == cur_fi || reachable.contains(&(f as u32)))
        };
        if !is_reachable(record) {
            return None;
        }
        let raw_ptr_depth = expanded.ptr;
        if toks[op_idx].kind == K::Arrow && raw_ptr_depth == 0 {
            let db = &self.idx.db;
            let mut chain = vec![record];
            self.idx.hier.all_bases(record, &mut chain);
            let has_arrow_op = chain.iter().any(|&o| db.children(o).iter().any(|&m| db.name(m) == "operator->"));
            if !has_arrow_op {
                return Some(CertainReceiver { record, raw_ptr_depth: 0, arrow_target: None, has_arrow_op: false });
            }
            clear_certainty();
            let arrow_target = self.member_ty_n(&cx, &[record], "operator->", None, Some(0)).and_then(|ret| {
                if take_uncertain() {
                    return None;
                }
                let ret = self.expand_alias(&cx, ret);
                if take_uncertain() || ret.ptr != 1 || !ret.args.is_empty() {
                    return None;
                }
                if fn_prefix.is_some_and(|fp| has_local_record_def(fp, text, &ret.head)) {
                    return None;
                }
                let targets = self.resolve_records(self.lookup_ty(&ret));
                if take_uncertain() || targets.len() != 1 {
                    return None;
                }
                let target = targets[0];
                if !is_reachable(target) {
                    return None;
                }
                if fn_prefix.is_some_and(|fp| {
                    let tname = self.idx.db.name(target);
                    tname != ret.head && has_local_record_def(fp, text, tname)
                }) {
                    return None;
                }
                Some(target)
            });
            return Some(CertainReceiver { record, raw_ptr_depth: 0, arrow_target, has_arrow_op: true });
        }
        Some(CertainReceiver { record, raw_ptr_depth, arrow_target: None, has_arrow_op: false })
    }

    /// True if `name` is declared as a local variable, parameter, class field, or in-scope variable.
    /// Used by Tier 3 call diagnostics to skip callable variables (lambdas, `std::function`, functors).
    pub(crate) fn has_value_decl_in_scope(&self, text: &str, prefix: &[Token], name: &str, scopes: &[SymbolId]) -> bool {
        let db = &self.idx.db;
        let local_prefix = match scopes.iter().copied().find(|&sc| db.symbol(sc).kind.is_callable()) {
            Some(fn_id) => {
                let fn_start = db.symbol(fn_id).extent_start;
                &prefix[prefix.partition_point(|t| t.start < fn_start)..]
            }
            None => prefix,
        };
        if declared_before(local_prefix, text, name, self.query_id).is_some() {
            return true;
        }
        let (in_scope, in_bases) = self.scope_set(scopes);
        in_scope.into_iter().chain(in_bases).any(|owner| {
            db.children(owner)
                .iter()
                .any(|&m| db.name(m) == name && matches!(db.symbol(m).kind, SymbolKind::Field | SymbolKind::Variable))
        })
    }

    /// True if `arg` is certainly a built-in scalar/string/nullptr literal or has a certain
    /// primitive type (no class/enum type that could trigger ADL on an unqualified free call).
    pub(crate) fn is_certain_primitive_arg(&self, path: &str, text: &str, prefix: &[Token], arg: &[Token], scopes: &[SymbolId]) -> bool {
        if arg.is_empty() {
            return false;
        }
        let inner = if arg.len() == 2 && matches!(arg[0].kind, K::Minus | K::Plus | K::Bang | K::Tilde) {
            &arg[1..]
        } else {
            arg
        };
        if inner.len() == 1 {
            let t = inner[0];
            if matches!(t.kind, K::Number | K::String | K::Char) {
                return true;
            }
            if t.kind == K::Ident && matches!(t.text(text), "true" | "false" | "nullptr" | "NULL") {
                return true;
            }
        }
        clear_certainty();
        let cx = Cx { path, text, scopes, offset: arg[0].start };
        let Some(ty) = self.expr_ty(&cx, prefix, arg, 0) else {
            return false;
        };
        if take_uncertain() || !ty.args.is_empty() {
            return false;
        }
        PRIMS.contains(&ty.head.as_str()) && (ty.ptr == 0 || matches!(ty.head.as_str(), "char" | "void"))
    }

    /// Parses the parameter arity of callable symbol `id` for proof-mode Tier 3 diagnostics.
    /// Returns `Some((min_req, max_args, is_variadic_or_pack))` or `None` if unparseable or
    /// containing preprocessor conditionals (`#if`) inside the parameter list.
    pub(crate) fn parse_callable_arity(&self, path: &str, text: &str, id: SymbolId) -> Option<(usize, usize, bool)> {
        let s = self.idx.db.symbol(id);
        let cx = Cx { path, text, scopes: &[], offset: s.name_offset };
        // Bail out if the parameter list contains any `#` (conditional compilation inside params)
        // or if the closing `)` wasn't found within the header window.
        let safe_header = self.source_of(&cx, s, |src| {
            let head = src.get(s.name_offset as usize..(s.name_offset as usize + 600).min(s.extent_end as usize).min(src.len()))?;
            let open_byte = head.find('(')?;
            let mut depth = 0i32;
            let mut close_byte = None;
            for (idx, b) in head.bytes().enumerate().skip(open_byte) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            close_byte = Some(idx);
                            break;
                        }
                    }
                    b'#' => return None,
                    _ => {}
                }
            }
            close_byte?;
            // Also skip `extern "C"` with empty `()` in headers that may be C-style unspecified args.
            let pre = src.get(s.extent_start.min(s.name_offset) as usize..s.name_offset as usize).unwrap_or("");
            let is_extern_c = pre.contains("extern \"C\"") || pre.contains("extern\"C\"");
            Some((is_extern_c, open_byte, close_byte.unwrap()))
        })?;
        let parsed = self.param_tys(&cx, id)?;
        let (params, variadic, has_pack) = (&parsed.0, parsed.1, parsed.2);
        if variadic || has_pack {
            let min_req = params.iter().filter(|p| !p.1).count();
            return Some((min_req, usize::MAX, true));
        }
        if safe_header.0 && params.is_empty() {
            // `extern "C" void foo();` — conservative skip.
            return None;
        }
        if params.iter().any(|(ty, _)| ty.is_none()) {
            return None;
        }
        let min_req = params.iter().filter(|p| !p.1).count();
        Some((min_req, params.len(), false))
    }
}

/// Proof-mode receiver resolution result for `.` / `->`.
pub(crate) struct CertainReceiver {
    pub record: SymbolId,
    pub raw_ptr_depth: u8,
    pub arrow_target: Option<SymbolId>,
    pub has_arrow_op: bool,
}

/// Whether the token at `at` sits outside any bracket pair within `toks`.
fn matching_back_depth0(toks: &[Token], at: usize) -> bool {
    let mut depth = 0i32;
    for t in &toks[..at] {
        match t.kind {
            K::Lt | K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::Gt | K::RParen | K::RBracket | K::RBrace => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

/// Index of the first token of the receiver expression that ends `toks`.
fn expr_start(toks: &[Token]) -> usize {
    let mut i = toks.len();
    loop {
        let Some(j) = operand_start(toks, i) else { return i };
        i = j;
        if i > 0 && matches!(toks[i - 1].kind, K::Dot | K::Arrow | K::ColonColon) {
            i -= 1;
        } else {
            return i;
        }
    }
}

/// Start of `name[<args>]` followed by any call/subscript groups, ending at `end`.
fn operand_start(toks: &[Token], end: usize) -> Option<usize> {
    let mut i = end;
    let mut paren = false;
    while i > 0 && matches!(toks[i - 1].kind, K::RParen | K::RBracket | K::Gt) {
        paren = toks[i - 1].kind == K::RParen;
        i = matching_back(toks, i - 1)?;
    }
    if i > 0 && toks[i - 1].kind == K::Ident {
        Some(i - 1)
    } else if paren {
        Some(i) // a parenthesized primary: `(*p).`
    } else {
        None
    }
}

/// True if `toks` (a function-body prefix before a use site) defines a local
/// `struct`/`class`/`union`/`enum` `<name>`, `using <name> = ...`, or `typedef ... <name>;`
/// that would hide an outer/global record of the same name.
pub(crate) fn has_local_record_def(toks: &[Token], text: &str, name: &str) -> bool {
    let mut i = 0;
    while i + 2 < toks.len() {
        let kw = toks[i].keyword;
        if matches!(kw, Keyword::Struct | Keyword::Class | Keyword::Union | Keyword::Enum) {
            let mut j = i + 1;
            if kw == Keyword::Enum && j < toks.len() && matches!(toks[j].keyword, Keyword::Class | Keyword::Struct) {
                j += 1;
            }
            while j < toks.len() {
                if toks[j].kind == K::LBracket {
                    if let Some(close) = matching_fwd(toks, j) {
                        j = close + 1;
                        continue;
                    }
                    break;
                }
                if toks[j].kind == K::Ident
                    && matches!(toks[j].text(text), "alignas" | "__declspec" | "__attribute__")
                    && toks.get(j + 1).is_some_and(|t| t.kind == K::LParen)
                {
                    if let Some(close) = matching_fwd(toks, j + 1) {
                        j = close + 1;
                        continue;
                    }
                    break;
                }
                break;
            }
            if j < toks.len() && toks[j].kind == K::Ident && toks[j].text(text) == name {
                let mut k = j + 1;
                if kw != Keyword::Enum && k < toks.len() && toks[k].keyword == Keyword::Final {
                    k += 1;
                }
                if k < toks.len()
                    && (matches!(toks[k].kind, K::LBrace | K::Colon) || (kw == Keyword::Enum && toks[k].kind == K::Semi))
                {
                    return true;
                }
            }
        } else if kw == Keyword::Using {
            if toks.get(i + 1).is_some_and(|t| t.kind == K::Ident && t.text(text) == name)
                && toks.get(i + 2).is_some_and(|t| t.kind == K::Eq)
            {
                return true;
            }
        } else if kw == Keyword::Typedef {
            let mut j = i + 1;
            let (mut p, mut b, mut br) = (0i32, 0i32, 0i32);
            while j < toks.len() {
                let top = p == 0 && b == 0 && br == 0;
                if top && matches!(toks[j].kind, K::Semi | K::Comma) {
                    if j > i + 1 && toks[j - 1].kind == K::Ident && toks[j - 1].text(text) == name {
                        return true;
                    }
                    if toks[j].kind == K::Semi {
                        break;
                    }
                }
                match toks[j].kind {
                    K::LParen => p += 1,
                    K::RParen => p = (p - 1).max(0),
                    K::LBracket => b += 1,
                    K::RBracket => b = (b - 1).max(0),
                    K::LBrace => br += 1,
                    K::RBrace => br = (br - 1).max(0),
                    _ => {}
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

/// `toks` split on commas outside any brackets (top-level angle brackets included).
pub(crate) fn split_call_args(toks: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let (mut paren, mut bracket, mut brace, mut angle, mut start) = (0i32, 0i32, 0i32, 0i32, 0);
    for (i, t) in toks.iter().enumerate() {
        let top = paren == 0 && bracket == 0 && brace == 0;
        match t.kind {
            K::LParen => paren += 1,
            K::RParen => paren = (paren - 1).max(0),
            K::LBracket => bracket += 1,
            K::RBracket => bracket = (bracket - 1).max(0),
            K::LBrace => {
                if top {
                    angle = 0;
                }
                brace += 1;
            }
            K::RBrace => {
                brace = (brace - 1).max(0);
                if paren == 0 && bracket == 0 && brace == 0 {
                    angle = 0;
                }
            }
            K::Semi if top => angle = 0,
            K::Lt if top => angle += 1,
            K::Gt if top => angle = (angle - 1).max(0),
            K::Comma if top && angle == 0 => {
                out.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() {
        out.push(&toks[start..]);
    }
    out
}

/// First index in `toks` of a `kind` token outside any brackets.
fn top_level(toks: &[Token], kind: K) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            k if k == kind && depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn close_of(k: K) -> Option<K> {
    Some(match k {
        K::LParen => K::RParen,
        K::LBracket => K::RBracket,
        K::LBrace => K::RBrace,
        K::Lt => K::Gt,
        _ => return None,
    })
}

fn open_of(k: K) -> Option<K> {
    Some(match k {
        K::RParen => K::LParen,
        K::RBracket => K::LBracket,
        K::RBrace => K::LBrace,
        K::Gt => K::Lt,
        _ => return None,
    })
}

/// Index of the token closing the group opened at `toks[i]`.
pub(crate) fn matching_fwd(toks: &[Token], i: usize) -> Option<usize> {
    let open = toks[i].kind;
    let close = close_of(open)?;
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(i) {
        if t.kind == open {
            depth += 1;
        } else if t.kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// Index of the token opening the group closed at `toks[i]`.
pub(crate) fn matching_back(toks: &[Token], i: usize) -> Option<usize> {
    let close = toks[i].kind;
    let open = open_of(close)?;
    let mut depth = 0i32;
    for j in (0..=i).rev() {
        if toks[j].kind == close {
            depth += 1;
        } else if toks[j].kind == open {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// Type spelled at the end of `toks` in a declaration like
/// `eastl::vector<Foo> *`, reduced to its leading template name and arguments.
fn declared_type_tail(toks: &[Token], text: &str) -> Option<Ty> {
    let mut i = toks.len();
    let mut ptr = 0u8;
    // Out-of-line definitions: `Foo* Bar::baz` leaves `Bar::` before the name.
    while i >= 2 && toks[i - 1].kind == K::ColonColon && toks[i - 2].kind == K::Ident {
        i -= 2;
    }
    while i > 0 && (matches!(toks[i - 1].kind, K::Star | K::Amp | K::AmpAmp) || toks[i - 1].is_keyword(Keyword::Const)) {
        ptr += (toks[i - 1].kind == K::Star) as u8;
        i -= 1;
    }
    let mut args = Vec::new();
    if i > 0 && toks[i - 1].kind == K::Gt {
        let open = matching_back(toks, i - 1)?;
        args = split_args(&toks[open + 1..i - 1], text);
        i = open;
    }
    // `conditional<B, X, Y>::type`: the trait's result.
    if i >= 3 && args.is_empty() && toks[i - 1].kind == K::Ident && toks[i - 1].text(text) == "type" && toks[i - 2].kind == K::ColonColon && toks[i - 3].kind == K::Gt {
        let inner = declared_type_tail(&toks[..i - 2], text)?;
        return Some(trait_result(&inner).unwrap_or(inner));
    }
    let name = (i > 0 && toks[i - 1].kind == K::Ident).then(|| i - 1)?;
    let (mut lo, mut path) = (name, Vec::new());
    while lo >= 2 && toks[lo - 1].kind == K::ColonColon && toks[lo - 2].kind == K::Ident {
        path.push(toks[lo - 2].text(text));
        lo -= 2;
    }
    path.reverse();
    let rooted = lo >= 1 && toks[lo - 1].kind == K::ColonColon && (lo == 1 || !matches!(toks[lo - 2].kind, K::Gt | K::Ident));
    let qual = match (rooted, path.is_empty()) {
        (false, _) => path.join("::"),
        (true, true) => "::".to_owned(),
        (true, false) => format!("::{}", path.join("::")),
    };
    let ty = Ty { head: toks[name].text(text).to_owned(), args, qual, ptr, vis: 0, vis_offset: None };
    Some(trait_result(&ty).unwrap_or(ty))
}

/// What a type-trait application like `conditional_t<B, X, Y>` or
/// `remove_reference<T>` stands for, when the choice doesn't depend on values.
fn trait_result(ty: &Ty) -> Option<Ty> {
    let name = ty.head.strip_suffix("_t").unwrap_or(&ty.head);
    let pick = match name {
        "conditional" => 2,
        "enable_if" => 1,
        "remove_reference" | "remove_const" | "remove_cv" | "remove_volatile" | "remove_pointer" | "remove_cvref" | "decay" | "add_pointer" | "add_const" | "add_lvalue_reference"
        | "add_rvalue_reference" | "type_identity" | "identity" => 0,
        _ => return None,
    };
    let res = parse_ty(ty.args.get(pick)?)?;
    note_uncertain();
    Some(res)
}

/// The type written in `s`, e.g. `vector<Foo>`.
fn parse_ty(s: &str) -> Option<Ty> {
    let toks = sig_tokens(s);
    declared_type_tail(&toks, s)
}

/// Template arguments (the tokens between `<` and `>`) as normalized type
/// texts; an argument that isn't a type (`3`, `sizeof(T)`) becomes empty so
/// positions stay aligned with the parameters.
pub(super) fn split_args(toks: &[Token], text: &str) -> Vec<String> {
    // Pointer-ness is kept (`Foo*`) so partial specializations like `X<T*>` can be told apart.
    let norm = |seg: &[Token]| {
        let stars = seg.iter().rev().take_while(|t| matches!(t.kind, K::Star | K::Amp | K::AmpAmp) || t.is_keyword(Keyword::Const)).filter(|t| t.kind == K::Star).count();
        declared_type_tail(seg, text).map(|t| t.text() + &"*".repeat(stars)).unwrap_or_default()
    };
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            K::Lt | K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::Gt | K::RParen | K::RBracket | K::RBrace => depth -= 1,
            K::Comma if depth == 0 => {
                out.push(norm(&toks[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() {
        out.push(norm(&toks[start..]));
    }
    out
}

/// Where the range expression of a range-for that starts at `from` ends: the
/// closing paren of the `for (`.
fn range_end(toks: &[Token], from: usize) -> usize {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(from) {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen if depth == 0 => return j,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            _ => {}
        }
    }
    toks.len()
}

/// Where the initializer starting at `from` ends: the next top-level `;` or
/// unmatched closing bracket (e.g. `if (auto* p = expr)`).
fn init_end(toks: &[Token], from: usize) -> usize {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(from) {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace if depth == 0 => return j,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            K::Semi if depth <= 0 => return j,
            _ => {}
        }
    }
    toks.len()
}

/// The `[`..`]` of the structured binding `auto& [a, b]` that names `toks[i]`.
fn binding_group(toks: &[Token], text: &str, i: usize) -> Option<(usize, usize)> {
    let mut lb = i;
    loop {
        lb = lb.checked_sub(1)?;
        match toks[lb].kind {
            K::Ident | K::Comma => {}
            K::LBracket => break,
            _ => return None,
        }
    }
    let mut k = lb;
    while k > 0 && (matches!(toks[k - 1].kind, K::Star | K::Amp | K::AmpAmp) || toks[k - 1].is_keyword(Keyword::Const)) {
        k -= 1;
    }
    if k == 0 || toks[k - 1].kind != K::Ident || toks[k - 1].text(text) != "auto" {
        return None;
    }
    Some((lb, matching_fwd(toks, lb).filter(|&rb| rb > i)?))
}

#[derive(Default)]
struct DeclScanCache {
    key: (u64, usize, usize, u32),
    scanned_up_to: usize,
    last_checked_start: u32,
    block_stack: Vec<u32>,
    block_end: Vec<usize>,
    paren_depth: i32,
    saw_semi_before_body: bool,
    /// `(token_idx, enclosing_block_id, in_paren)` per identifier name.
    by_name: std::collections::HashMap<String, Vec<(usize, u32, bool)>>,
}

std::thread_local! {
    static DECL_SCAN_CACHE: std::cell::RefCell<DeclScanCache> = std::cell::RefCell::new(DeclScanCache::default());
}

fn is_decl_follower(kind: K) -> bool {
    matches!(kind, K::Semi | K::Eq | K::LParen | K::LBrace | K::Comma | K::RParen | K::LBracket | K::RBracket | K::Colon)
}

fn decl_at_index(toks: &[Token], text: &str, i: usize) -> Option<Decl> {
    if let Some((lb, rb)) = binding_group(toks, text, i) {
        let n = toks[lb + 1..i].iter().filter(|t| t.kind == K::Ident).count();
        let start = rb + 2;
        let inner = match toks.get(rb + 1).map(|t| t.kind) {
            Some(K::Colon) => Decl::Range { decl: lb, start, end: range_end(toks, start) },
            Some(K::Eq) => Decl::Auto { decl: lb, start, end: init_end(toks, start) },
            _ => return None,
        };
        return Some(Decl::Bind(n, Box::new(inner)));
    }
    let ty = declared_type_tail(&toks[..i], text)?;
    // `typedef unsigned long size_t;` and `using Alias = T;` declare types, never value variables.
    for back in (0..i).rev() {
        let bt = &toks[back];
        if matches!(bt.kind, K::Semi | K::LBrace | K::RBrace | K::LParen | K::RParen) {
            break;
        }
        if bt.is_keyword(Keyword::Using) || bt.text(text) == "typedef" {
            return None;
        }
    }
    // `return x;` and the like are uses of `x`, not declarations of type `return`.
    if matches!(ty.head.as_str(), "return" | "else" | "throw" | "delete" | "case" | "goto" | "co_return" | "co_yield" | "co_await" | "new" | "sizeof" | "typeid" | "do") {
        return None;
    }
    if ty.head != "auto" {
        if toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
            note_uncertain();
        }
        return Some(Decl::Ty(ty));
    }
    match toks.get(i + 1).map(|n| n.kind) {
        Some(K::Colon) => Some(Decl::Range { decl: i, start: i + 2, end: range_end(toks, i + 2) }),
        Some(K::Eq) => Some(Decl::Auto { decl: i, start: i + 2, end: init_end(toks, i + 2) }),
        _ => None,
    }
}

/// True if a declaration at `decl_idx` in `toks` is still in scope at the end of `toks`.
/// Rejects declarations inside an already-closed `{ ... }` block, a finished lambda parameter
/// list `[...](...){...}`, or a finished `if`/`for`/`while`/`switch`/`catch` header.
fn decl_in_scope_at(toks: &[Token], text: &str, decl_idx: usize) -> bool {
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut exited_paren = false;
    let mut after_paren_depth = 0i32;
    let mut entered_body = false;
    let mut in_ctor_init = false;

    for (offset, t) in toks[decl_idx + 1..].iter().enumerate() {
        let j = decl_idx + 1 + offset;
        match t.kind {
            K::LBrace => {
                if exited_paren && !in_ctor_init && brace_depth == 0 && after_paren_depth == 0 {
                    entered_body = true;
                }
                brace_depth += 1;
            }
            K::RBrace => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return false;
                }
                if exited_paren && entered_body && brace_depth == 0 && after_paren_depth == 0 {
                    if toks.get(j + 1).is_some_and(|n| n.text(text) == "else") {
                        entered_body = false;
                    } else {
                        return false;
                    }
                }
            }
            K::LParen => {
                if exited_paren {
                    after_paren_depth += 1;
                } else {
                    paren_depth += 1;
                }
            }
            K::RParen => {
                if exited_paren {
                    if after_paren_depth > 0 {
                        after_paren_depth -= 1;
                    }
                } else {
                    paren_depth -= 1;
                    if paren_depth < 0 {
                        exited_paren = true;
                    }
                }
            }
            K::Colon if exited_paren && !entered_body && brace_depth == 0 && after_paren_depth == 0 => {
                // Constructor member initializer list `S(T v) : m{1} { ... }`:
                // `v` stays in scope for the entire constructor body.
                in_ctor_init = true;
            }
            K::Semi if exited_paren && !in_ctor_init && brace_depth == 0 && after_paren_depth == 0 => {
                if !toks.get(j + 1).is_some_and(|n| n.text(text) == "else") {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// Finds the nearest earlier declaration `Type [*&] name` of `name` in `toks`
/// (tokens of `text` before the use). Uses an incremental per-query token-index cache
/// when repeatedly growing `toks` across a large file (`outgoing_calls` / `scan_file`).
fn declared_before(toks: &[Token], text: &str, name: &str, query_id: u64) -> Option<Decl> {
    if toks.len() <= 1 {
        return None;
    }
    if query_id != 0 && toks.len() > 64 {
        let last = toks.len() - 1;
        if toks[last].kind == K::Ident && toks[last].text(text) == name {
            if let Some(d) = decl_at_index(toks, text, last) {
                return Some(d);
            }
        }
        let key = (query_id, text.as_ptr() as usize, text.len(), toks[0].start);
        return DECL_SCAN_CACHE.with(|cell| {
            let mut st = cell.borrow_mut();
            let same_stream = st.key == key
                && (st.scanned_up_to == 0
                    || toks.get(st.scanned_up_to - 1).map(|t| t.start) == Some(st.last_checked_start));
            if !same_stream {
                st.key = key;
                st.scanned_up_to = 0;
                st.last_checked_start = 0;
                st.block_stack.clear();
                st.block_stack.push(0);
                st.block_end.clear();
                st.block_end.push(usize::MAX);
                st.paren_depth = 0;
                st.saw_semi_before_body = false;
                st.by_name.clear();
            }
            if last > st.scanned_up_to {
                for idx in st.scanned_up_to..last {
                    let t = &toks[idx];
                    match t.kind {
                        K::LBrace => {
                            let id = st.block_end.len() as u32;
                            st.block_end.push(usize::MAX);
                            st.block_stack.push(id);
                        }
                        K::RBrace => {
                            if st.block_stack.len() > 1 {
                                let id = st.block_stack.pop().unwrap();
                                st.block_end[id as usize] = idx;
                            }
                        }
                        K::LParen => st.paren_depth += 1,
                        K::RParen => st.paren_depth = (st.paren_depth - 1).max(0),
                        K::Semi if st.block_end.len() == 1 && st.paren_depth == 0 => {
                            st.saw_semi_before_body = true;
                        }
                        K::Ident if idx >= 1 && is_decl_follower(toks[idx + 1].kind) => {
                            let block_id = *st.block_stack.last().unwrap_or(&0);
                            let in_paren = st.paren_depth > 0;
                            st.by_name.entry(t.text(text).to_owned()).or_default().push((idx, block_id, in_paren));
                        }
                        _ => {}
                    }
                }
                st.scanned_up_to = last;
                st.last_checked_start = toks[last - 1].start;
            }
            let positions = st.by_name.get(name)?;
            let cut = positions.partition_point(|&(p, _, _)| p < last);
            let last_closes_block = (last == st.scanned_up_to && toks[last].kind == K::RBrace && st.block_stack.len() > 1)
                .then(|| *st.block_stack.last().unwrap());
            for &(idx, block_id, in_paren) in positions[..cut].iter().rev() {
                // O(1) check: if the enclosing `{ ... }` block closed before `toks.len()`, out of scope.
                if st.block_end[block_id as usize] < toks.len() || last_closes_block == Some(block_id) {
                    continue;
                }
                // For declarations inside `(...)`, verify the header scope hasn't ended.
                // Fast O(1) path for the enclosing function's own parameter list (block 0 before body block 1).
                if in_paren {
                    let is_open_fn_param = block_id == 0
                        && !st.saw_semi_before_body
                        && st.block_end.len() > 1
                        && st.block_end[1] >= toks.len()
                        && last_closes_block != Some(1);
                    if !is_open_fn_param && !decl_in_scope_at(toks, text, idx) {
                        continue;
                    }
                }
                if let Some(d) = decl_at_index(toks, text, idx) {
                    return Some(d);
                }
            }
            None
        });
    }
    for i in (1..toks.len()).rev() {
        let t = &toks[i];
        if t.kind != K::Ident || t.text(text) != name {
            continue;
        }
        let follows = toks.get(i + 1).is_none_or(|n| is_decl_follower(n.kind));
        if !follows {
            continue;
        }
        if !decl_in_scope_at(toks, text, i) {
            continue;
        }
        if let Some(d) = decl_at_index(toks, text, i) {
            return Some(d);
        }
    }
    None
}

const KNOWN_FORWARDERS: &[&str] = &[
    "make_unique",
    "make_shared",
    "make_intrusive",
    "allocate_shared",
    "make_optional",
    "construct_at",
    "make_obj_using_allocator",
    "uninitialized_construct_using_allocator",
    "emplace",
    "make_unique_for_overwrite",
];

impl Query<'_> {
    /// Prefer an out-of-line or inline definition of a constructor/destructor declaration `decl`.
    pub(super) fn prefer_ctor_def(&self, decl: SymbolId) -> SymbolId {
        let s = self.idx.db.symbol(decl);
        if s.flags.contains(crate::symbols::SymbolFlags::DEFINITION) {
            return decl;
        }
        self.idx.hier.out_of_line_defs(decl).first().copied().unwrap_or(decl)
    }

    fn all_viable_ctors(&self, record: SymbolId) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let out: Vec<SymbolId> = db
            .children(record)
            .iter()
            .copied()
            .filter(|&c| {
                let s = db.symbol(c);
                s.kind == SymbolKind::Constructor
                    && !s.flags.contains(crate::symbols::SymbolFlags::DELETED)
            })
            .map(|c| self.prefer_ctor_def(c))
            .collect();
        if out.is_empty() { vec![record] } else { out }
    }

    /// True if `name` is a template parameter of an enclosing function/class template in `cx.scopes`.
    fn is_enclosing_tparam(&self, cx: &Cx, name: &str) -> bool {
        cx.scopes.iter().any(|&sc| {
            self.idx.db.symbol(sc).flags.contains(crate::symbols::SymbolFlags::TEMPLATE)
                && self.template_params(cx, sc).iter().any(|p| p == name)
        })
    }

    fn is_concrete_arg(&self, cx: &Cx, arg: &Option<Ty>) -> bool {
        let Some(a) = arg else { return false };
        if a.qual.is_empty() && self.is_enclosing_tparam(cx, &a.head) {
            return false;
        }
        PRIMS.contains(&a.head.as_str()) || a.head == "nullptr_t" || !self.lookup_ty(a).is_empty()
    }

    /// Cheap syntactic + symbol-table prefilter before calling `scopes_at` for vexing-parse checks.
    fn could_be_vexing_type_param(&self, text: &str, seg: &[Token]) -> bool {
        let mut k = 0usize;
        while k < seg.len() && (matches!(seg[k].keyword, Keyword::Const | Keyword::Volatile) || seg[k].kind == K::ColonColon) {
            k += 1;
        }
        let mut last_ident = None;
        while k < seg.len() {
            if seg[k].kind == K::ColonColon {
                k += 1;
                continue;
            }
            if seg[k].kind == K::Ident {
                last_ident = Some(seg[k].text(text));
                k += 1;
                if k < seg.len() && seg[k].kind == K::Lt {
                    let Some(gt) = super::ctor_syntax::skip_targs_fwd(seg, k) else { return false };
                    k = gt + 1;
                }
                if k < seg.len() && seg[k].kind == K::ColonColon {
                    continue;
                }
                break;
            }
            return false;
        }
        let Some(name) = last_ident else { return false };
        PRIMS.contains(&name) || self.idx.db.lookup(name).iter().any(|&id| self.idx.db.symbol(id).kind.is_type())
    }

    /// True if `seg` inside `Widget name(seg, ...);` names a type parameter (`Other`, `Other* p`,
    /// `size_t = 0`, `Other()`) rather than a value expression (`o`, `a * b`, `make_other()`).
    fn is_vexing_type_param(&self, cx: &Cx, prefix: &[Token], seg: &[Token]) -> bool {
        if seg.is_empty() {
            return false;
        }
        let mut k = 0usize;
        while k < seg.len() && matches!(seg[k].keyword, Keyword::Const | Keyword::Volatile) {
            k += 1;
        }
        // Walk optional `ns::Type<T>`
        let mut last_ident = None;
        while k < seg.len() {
            if seg[k].kind == K::ColonColon {
                k += 1;
                continue;
            }
            if seg[k].kind == K::Ident && (seg[k].keyword == Keyword::None || PRIMS.contains(&seg[k].text(cx.text))) {
                last_ident = Some(seg[k].text(cx.text));
                k += 1;
                if k < seg.len() && seg[k].kind == K::Lt {
                    let Some(gt) = super::ctor_syntax::skip_targs_fwd(seg, k) else { return false };
                    k = gt + 1;
                }
                if k < seg.len() && seg[k].kind == K::ColonColon {
                    continue;
                }
                break;
            }
            return false;
        }
        let Some(name) = last_ident else { return false };
        let empty_parens_tail = k + 2 == seg.len() && seg[k].kind == K::LParen && seg[k + 1].kind == K::RParen;
        if !empty_parens_tail {
            while k < seg.len()
                && (matches!(seg[k].kind, K::Star | K::Amp | K::AmpAmp)
                    || matches!(seg[k].keyword, Keyword::Const | Keyword::Volatile))
            {
                k += 1;
            }
            if k < seg.len() && seg[k].kind == K::Ident && seg[k].keyword == Keyword::None {
                k += 1;
            }
            while k < seg.len() && seg[k].kind == K::LBracket {
                let Some(rb) = matching_fwd(seg, k) else { return false };
                k = rb + 1;
            }
            if k < seg.len() && seg[k].kind == K::Eq {
                k = seg.len();
            }
            if k != seg.len() {
                return false;
            }
        }
        // If `name` is a local/parameter/member value in scope, it's an expression (`Widget w(o)` / `Widget w(a * b)`).
        if !empty_parens_tail && self.ident_ty(cx, prefix, name, 1).is_some() {
            return false;
        }
        if PRIMS.contains(&name) {
            return true;
        }
        let db = &self.idx.db;
        let syms = db.lookup(name);
        let has_type = syms.iter().any(|&id| db.symbol(id).kind.is_type());
        if !has_type {
            return false;
        }
        if empty_parens_tail {
            return true;
        }
        let has_value = syms.iter().any(|&id| {
            matches!(db.symbol(id).kind, SymbolKind::Variable | SymbolKind::EnumConstant | SymbolKind::Field)
        });
        !has_value
    }

    /// Resolve a syntactic [`CtorSite`](super::ctor_syntax::CtorSite) on `record` (whose type
    /// token is `toks[i]`) to the best matching constructor symbol(s) (preferring out-of-line
    /// definitions), or `vec![record]` when implicit, aggregate, or unresolvable.
    pub(super) fn resolve_ctor_call(
        &self,
        path: &str,
        text: &str,
        toks: &[Token],
        i: usize,
        record: SymbolId,
        site: &super::ctor_syntax::CtorSite,
    ) -> Vec<SymbolId> {
        use super::ctor_syntax::CtorSite;
        let record = self.idx.hier.canonical(record);
        let db = &self.idx.db;
        if !db.symbol(record).kind.is_record() {
            return vec![record];
        }

        // Fast Path 2 (Plan §2): before calling `scopes_at` or `expr_ty`, handle records with
        // 0 declared constructors or non-template direct sites with a single arity-viable constructor.
        if let CtorSite::Direct { targs: None, parens, braced, allow_explicit } = *site {
            let ctors: Vec<SymbolId> = db
                .children(record)
                .iter()
                .copied()
                .filter(|&c| {
                    let s = db.symbol(c);
                    s.kind == SymbolKind::Constructor
                        && !s.flags.contains(crate::symbols::SymbolFlags::DELETED)
                        && (allow_explicit || !s.flags.contains(crate::symbols::SymbolFlags::EXPLICIT))
                })
                .collect();
            if ctors.is_empty() {
                return vec![record];
            }
            if !braced {
                let (n, maybe_vexing) = match parens {
                    None => (0usize, false),
                    Some((open, close)) => {
                        let has_decl_name = open > i + 1
                            && toks[open - 1].kind == K::Ident
                            && toks[open - 1].keyword == Keyword::None;
                        let raw_args = split_call_args(&toks[open + 1..close]);
                        let vex = has_decl_name
                            && !raw_args.is_empty()
                            && raw_args.iter().all(|seg| self.could_be_vexing_type_param(text, seg));
                        (raw_args.len(), vex)
                    }
                };
                // Skip n == 1 so 1-arg copy/move candidates always check implicit copy in `score_ctors`.
                if !maybe_vexing && n != 1 {
                    let empty_cx = Cx { path, text, scopes: &[], offset: toks[i].start };
                    let mut arity_ok: Vec<SymbolId> = Vec::with_capacity(ctors.len());
                    for &c in &ctors {
                        let fits = match self.param_tys(&empty_cx, c) {
                            None => true,
                            Some(parsed) => {
                                let (params, variadic) = (&parsed.0, parsed.1);
                                let required = params.iter().filter(|p| !p.1).count();
                                n >= required && (variadic || n <= params.len())
                            }
                        };
                        if fits {
                            arity_ok.push(c);
                        }
                    }
                    if arity_ok.is_empty() {
                        return vec![record];
                    }
                    if arity_ok.len() == 1 {
                        return vec![self.prefer_ctor_def(arity_ok[0])];
                    }
                }
            }
        }

        let scopes = self.scopes_at(self.idx.file_index(path), toks[i].start);
        let cx = Cx { path, text, scopes: &scopes, offset: toks[i].start };

        match *site {
            CtorSite::Forwarding {
                site_targs,
                callee_tok,
                call_parens: (open, close),
                type_arg_index,
                ..
            } => {
                let callee_name = toks[callee_tok].text(text);
                let fn_cands: Vec<SymbolId> = db
                    .lookup(callee_name)
                    .iter()
                    .copied()
                    .filter(|&id| matches!(db.symbol(id).kind, SymbolKind::Function | SymbolKind::Method))
                    .collect();
                let known_fwd = KNOWN_FORWARDERS.contains(&callee_name);
                if fn_cands.is_empty() {
                    if !known_fwd {
                        return vec![record];
                    }
                } else {
                    let any_template = fn_cands
                        .iter()
                        .any(|&id| db.symbol(id).flags.contains(crate::symbols::SymbolFlags::TEMPLATE));
                    if !any_template && !known_fwd {
                        return vec![record];
                    }
                    let any_variadic = fn_cands
                        .iter()
                        .any(|&id| self.param_tys(&cx, id).is_some_and(|p| p.1));
                    if !any_variadic {
                        // Non-variadic template wrapper (e.g. `template<class T> T* make_unique(int)`):
                        // outer args do not map 1-to-1 to `T`'s constructor parameters.
                        return if known_fwd { self.all_viable_ctors(record) } else { vec![record] };
                    }
                }
                if type_arg_index != 0 {
                    return self.all_viable_ctors(record);
                }
                if callee_name == "make_unique_for_overwrite" {
                    return self.score_ctors(&cx, record, site_targs, toks, &[], false, true);
                }
                let raw_args = split_call_args(&toks[open + 1..close]);
                let skip = usize::from(matches!(callee_name, "allocate_shared" | "construct_at"));
                let forwarded = &raw_args[skip.min(raw_args.len())..];
                let arg_tys: Vec<Option<Ty>> = forwarded
                    .iter()
                    .map(|a| self.expr_ty(&cx, &toks[..=open], a, 1))
                    .collect();
                self.score_ctors(&cx, record, site_targs, toks, &arg_tys, false, true)
            }
            CtorSite::CopyInit { targs: site_targs, expr_start, expr_end } => {
                let Some(rhs_ty) = self.expr_ty(&cx, &toks[..expr_start], &toks[expr_start..expr_end], 1) else {
                    return vec![record];
                };
                self.score_ctors(&cx, record, site_targs, toks, &[Some(rhs_ty)], false, false)
            }
            CtorSite::Direct { targs: site_targs, parens, braced, allow_explicit } => {
                let arg_tys: Vec<Option<Ty>> = match parens {
                    None => Vec::new(),
                    Some((open, close)) => {
                        let end_tok = site_targs.map_or(i, |(_, gt)| gt);
                        let has_decl_name = !braced
                            && open > end_tok + 1
                            && toks[open - 1].kind == K::Ident
                            && toks[open - 1].keyword == Keyword::None;
                        let raw_args = split_call_args(&toks[open + 1..close]);
                        if has_decl_name
                            && !raw_args.is_empty()
                            && raw_args.iter().all(|seg| self.is_vexing_type_param(&cx, &toks[..open], seg))
                        {
                            return vec![record];
                        }
                        raw_args
                            .into_iter()
                            .map(|a| self.expr_ty(&cx, &toks[..=open], a, 1))
                            .collect()
                    }
                };
                self.score_ctors(&cx, record, site_targs, toks, &arg_tys, braced, allow_explicit)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn score_ctors(
        &self,
        cx: &Cx,
        mut record: SymbolId,
        site_targs: Option<(usize, usize)>,
        toks: &[Token],
        arg_tys: &[Option<Ty>],
        braced: bool,
        allow_explicit: bool,
    ) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let recv_ty = site_targs.map(|(lt, gt)| {
            let written = split_args(&toks[lt + 1..gt], cx.text);
            let qname = db.qualified_name(record);
            let mut specs: Vec<SymbolId> = self
                .resolve_records(db.lookup(db.name(record)).iter().copied())
                .into_iter()
                .filter(|&r| db.qualified_name(r) == qname)
                .collect();
            self.choose_specialization(&mut specs, (!written.is_empty()).then_some(&written[..]));
            if specs.len() == 1 {
                record = specs[0];
            }
            Ty {
                head: db.name(record).to_owned(),
                args: written,
                ..self.ty_of(record)
            }
        });

        let ctors: Vec<SymbolId> = db
            .children(record)
            .iter()
            .copied()
            .filter(|&c| {
                let s = db.symbol(c);
                s.kind == SymbolKind::Constructor
                    && !s.flags.contains(crate::symbols::SymbolFlags::DELETED)
                    && (allow_explicit || !s.flags.contains(crate::symbols::SymbolFlags::EXPLICIT))
            })
            .collect();
        if ctors.is_empty() {
            return vec![record];
        }

        // Uniform copy/move constructor rule (C++ [class.copy.ctor]):
        // When called with 1 value argument whose type `is_a(arg, record)`, check whether `record`
        // user-declares a viable copy/move constructor taking `record` itself (`ptr == 0`).
        // If none is declared, the implicitly-declared copy/move constructor wins over base or
        // conversion constructors (`Box(const Base&)`, `Num(int)` via `operator int`), returning `[record]`.
        if arg_tys.len() == 1
            && let Some(a0) = &arg_tys[0]
            && a0.ptr == 0
            && !(a0.qual.is_empty() && self.is_enclosing_tparam(cx, &a0.head))
            && self
                .resolve_records(self.lookup_ty(a0))
                .iter()
                .any(|&r| self.idx.hier.is_a(self.idx.hier.canonical(r), record))
        {
            let has_user_copy_or_move = ctors.iter().any(|&c| {
                let Some(parsed) = self.param_tys(cx, c) else { return false };
                let params = &parsed.0;
                let required = params.iter().filter(|p| !p.1).count();
                required <= 1
                    && params.first().and_then(|p| p.0.as_ref()).is_some_and(|p0| {
                        p0.ptr == 0
                            && self
                                .resolve_records(self.lookup_ty(p0))
                                .iter()
                                .any(|&pr| self.idx.hier.canonical(pr) == record)
                    })
            });
            if !has_user_copy_or_move {
                return vec![record];
            }
        }

        // Brace-list-initialization prefers viable `std::initializer_list<E>` constructors
        // for non-empty `{...}` lists (C++ [over.match.list]).
        if braced && !arg_tys.is_empty() {
            let mut il_best: Vec<(SymbolId, i32)> = Vec::new();
            for &c in &ctors {
                let Some(parsed) = self.param_tys(cx, c) else { continue };
                let params = &parsed.0;
                let required = params.iter().filter(|p| !p.1).count();
                let Some(Some(p0)) = params.first().map(|p| &p.0) else { continue };
                if required > 1 || p0.head != "initializer_list" {
                    continue;
                }
                let elem_ty = p0.args.first().and_then(|s| parse_ty(s)).map(|e| match &recv_ty {
                    Some(r) => self.instantiate(cx, e, record, r),
                    None => e,
                });
                let mut total = 0i32;
                let mut ok = true;
                for arg in arg_tys {
                    if let (Some(a), Some(e)) = (arg, &elem_ty) {
                        if a.qual.is_empty() && self.is_enclosing_tparam(cx, &a.head) {
                            continue;
                        }
                        let f = self.arg_fit(cx, a, e, true);
                        if f < -1 {
                            ok = false;
                            break;
                        }
                        total += f;
                    }
                }
                if ok {
                    il_best.push((c, total));
                }
            }
            if let Some(best_score) = il_best.iter().map(|x| x.1).max() {
                let out: Vec<SymbolId> = il_best
                    .into_iter()
                    .filter(|x| x.1 == best_score)
                    .map(|(c, _)| self.prefer_ctor_def(c))
                    .collect();
                if out.len() > 1 && arg_tys.iter().any(|a| !self.is_concrete_arg(cx, a)) {
                    note_guess();
                }
                return out;
            }
        }

        let class_tparams = if recv_ty.is_none() {
            self.template_params(cx, record)
        } else {
            Vec::new()
        };
        let n = arg_tys.len();
        let mut viable: Vec<(SymbolId, i32)> = Vec::with_capacity(ctors.len());

        for &c in &ctors {
            let Some(parsed) = self.param_tys(cx, c) else {
                viable.push((c, 0));
                continue;
            };
            let (params, variadic, has_pack) = (&parsed.0, parsed.1, parsed.2);
            let required = params.iter().filter(|p| !p.1).count();
            let is_init_list_ctor = params
                .first()
                .and_then(|p| p.0.as_ref())
                .is_some_and(|p0| p0.head == "initializer_list");

            // Empty `{}` accepts `initializer_list`, but ranks below a true 0-arg default ctor.
            if braced && n == 0 && is_init_list_ctor && required <= 1 {
                viable.push((c, -1));
                continue;
            }
            if n < required || (!variadic && n > params.len()) {
                continue;
            }

            let mut score = 0i32;
            let mut ok = true;
            let mut deduced: Vec<(&str, &Ty)> = Vec::new();
            for (idx, arg_opt) in arg_tys.iter().enumerate() {
                let raw_p = params
                    .get(idx)
                    .and_then(|p| p.0.as_ref())
                    .or_else(|| has_pack.then(|| params.last().and_then(|p| p.0.as_ref())).flatten());
                let (Some(a), Some(raw_p)) = (arg_opt, raw_p) else { continue };
                if a.qual.is_empty() && self.is_enclosing_tparam(cx, &a.head) {
                    continue;
                }
                let p = match &recv_ty {
                    Some(r) => self.instantiate(cx, raw_p.clone(), record, r),
                    None => raw_p.clone(),
                };
                if recv_ty.is_none()
                    && p.ptr == 0
                    && p.args.is_empty()
                    && class_tparams.iter().any(|tp| tp == &p.head)
                {
                    if let Some((_, bound)) = deduced.iter().find(|(k, _)| *k == p.head.as_str()) {
                        let f = self.arg_fit(cx, a, bound, true);
                        if f < -1 {
                            ok = false;
                            break;
                        }
                        score += f;
                    } else {
                        deduced.push((raw_p.head.as_str(), a));
                    }
                    continue;
                }
                let f = self.arg_fit(cx, a, &p, true);
                if f < -1 {
                    ok = false;
                    break;
                }
                score += f;
            }
            if ok {
                viable.push((c, score));
            }
        }

        let Some(best_score) = viable.iter().map(|x| x.1).max() else {
            return vec![record];
        };
        let out: Vec<SymbolId> = viable
            .into_iter()
            .filter(|x| x.1 == best_score)
            .map(|(c, _)| self.prefer_ctor_def(c))
            .collect();
        if out.len() > 1 && arg_tys.iter().any(|a| !self.is_concrete_arg(cx, a)) {
            note_guess();
        }
        out
    }
}

#[cfg(test)]
mod ctor_resolution_tests {
    use super::*;
    use crate::query::DiskText;
    use crate::query::ctor_syntax::{BracketCtx, classify_ctor_site};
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

        fn resolve_at(&self, rel: &str, src: &str, class_name: &str, needle: &str) -> Vec<String> {
            let q = Query::new(&self.idx, &DiskText);
            let path = self.path(rel);
            let toks = sig_tokens(src);
            let byte = src.find(needle).unwrap_or_else(|| panic!("missing `{needle}`")) as u32;
            let i = toks
                .iter()
                .position(|t| t.kind == K::Ident && t.start >= byte && t.text(src) == class_name)
                .unwrap_or_else(|| panic!("no `{class_name}` at `{needle}`"));
            let record = q
                .resolve_records(self.idx.db.lookup(class_name).iter().copied())
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("missing record `{class_name}`"));
            let sites = classify_ctor_site(&toks, src, i, BracketCtx::Single);
            if sites.as_slice().is_empty() {
                return vec![label(&self.idx, record)];
            }
            let mut out = Vec::new();
            for site in sites.as_slice() {
                for id in q.resolve_ctor_call(&path, src, &toks, i, record, site) {
                    out.push(label(&self.idx, id));
                }
            }
            out
        }
    }

    fn label(idx: &Index, id: SymbolId) -> String {
        let s = idx.db.symbol(id);
        let file = idx.db.file_path(id).rsplit('/').next().unwrap_or("");
        let line = idx
            .db
            .files
            .path(s.file);
        let text = std::fs::read_to_string(line).unwrap();
        let line_no = text[..s.name_offset as usize].bytes().filter(|&b| b == b'\n').count() + 1;
        format!("{:?}:{file}:{line_no}", s.kind)
    }

    #[test]
    fn overload_scoring_and_out_of_line_preference() {
        let h = "\
struct Widget {
    Widget();
    Widget(int a);
    Widget(const char* s);
    Widget(int a, double b);
    Widget(bool flag);
    Widget(int* ptr);
};
struct PtrOnly {
    PtrOnly(int a);
    PtrOnly(int* p);
};
";
        let cpp = "\
#include \"w.h\"
Widget::Widget() {}
Widget::Widget(int a) {}
Widget::Widget(const char* s) {}
void f(int* p) {
    Widget a;
    Widget b(-1);
    Widget c(\"hi\");
    Widget d(1, 2.5);
    Widget e(true);
    Widget g(p);
    Widget ambig(nullptr);
    PtrOnly z(nullptr);
}
";
        let t = TestIdx::new(&[("w.h", h), ("w.cpp", cpp)], &["w.cpp"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget a;"), ["Constructor:w.cpp:2"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget b(-1)"), ["Constructor:w.cpp:3"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget c(\"hi\")"), ["Constructor:w.cpp:4"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget d(1, 2.5)"), ["Constructor:w.h:5"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget e(true)"), ["Constructor:w.h:6"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget g(p)"), ["Constructor:w.h:7"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "Widget", "Widget ambig(nullptr)"), ["Constructor:w.cpp:4", "Constructor:w.h:7"]);
        assert_eq!(t.resolve_at("w.cpp", cpp, "PtrOnly", "PtrOnly z(nullptr)"), ["Constructor:w.h:11"]);
    }

    #[test]
    fn initializer_list_explicit_and_implicit_fallbacks() {
        let src = "\
namespace std { template <class T> struct initializer_list {}; }
struct Vec {
    Vec();
    Vec(std::initializer_list<int> l);
    Vec(int a, int b, int c);
};
struct Explicit {
    explicit Explicit(int x);
    Explicit(double d);
};
struct Pod { int x; int y; };
struct OnlyDefault { OnlyDefault(); };
void f(OnlyDefault& orig) {
    Vec v0{};
    Vec v1{1, 2, 3};
    Vec v2(1, 2, 3);
    Explicit e1(1);
    Explicit e2 = 1;
    Explicit e3 = {1};
    Explicit e4{1};
    Pod p{1, 2};
    OnlyDefault copy(orig);
}
";
        let t = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Vec", "Vec v0{}"), ["Constructor:a.cpp:3"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Vec", "Vec v1{1, 2, 3}"), ["Constructor:a.cpp:4"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Vec", "Vec v2(1, 2, 3)"), ["Constructor:a.cpp:5"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Explicit", "Explicit e1(1)"), ["Constructor:a.cpp:8"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Explicit", "Explicit e2 = 1"), ["Constructor:a.cpp:9"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Explicit", "Explicit e3 = {1}"), ["Constructor:a.cpp:9"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Explicit", "Explicit e4{1}"), ["Constructor:a.cpp:8"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Pod", "Pod p{1, 2}"), ["Struct:a.cpp:11"]);
        assert_eq!(t.resolve_at("a.cpp", src, "OnlyDefault", "OnlyDefault copy(orig)"), ["Struct:a.cpp:12"]);
    }

    #[test]
    fn template_substitution_ctad_variadic_vexing_and_forwarding() {
        let src = "\
template <class T> struct Box {
    Box(T v);
    Box(const char* s);
};
struct Pack {
    Pack(int a);
    template <class... A> Pack(A... as);
};
struct Other { Other(); Other(int); };
Other make_other();
struct Widget {
    Widget();
    Widget(Other o);
};
namespace std {
    template <class T, class... Args> T* make_unique(Args&&... args);
    template <class T, class Alloc, class... Args> T* allocate_shared(const Alloc& a, Args&&... args);
    template <class T> struct vector { vector(); };
}
void f(Other o, int alloc) {
    Box<int> b1(1);
    Box<int> b2(\"hi\");
    Box b3(1);
    Box b4(\"hi\");
    Pack p1(1);
    Pack p2(1, 2, 3);
    Pack p3(\"hi\");
    Widget vex(Other());
    Widget fn_decl(Other);
    Widget real1(o);
    Widget real2(make_other());
    auto u1 = std::make_unique<Pack>(1);
    auto u2 = std::allocate_shared<Box<int>>(alloc, 7);
    auto v = std::vector<Widget>();
}
";
        let t = TestIdx::new(&[("a.cpp", src)], &["a.cpp"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Box", "Box<int> b1(1)"), ["Constructor:a.cpp:2"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Box", "Box<int> b2(\"hi\")"), ["Constructor:a.cpp:3"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Box", "Box b3(1)"), ["Constructor:a.cpp:2"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Box", "Box b4(\"hi\")"), ["Constructor:a.cpp:3"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Pack", "Pack p1(1)"), ["Constructor:a.cpp:6"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Pack", "Pack p2(1, 2, 3)"), ["Constructor:a.cpp:7"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Pack", "Pack p3(\"hi\")"), ["Constructor:a.cpp:7"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Widget", "Widget vex(Other())"), ["Struct:a.cpp:11"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Widget", "Widget fn_decl(Other)"), ["Struct:a.cpp:11"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Widget", "Widget real1(o)"), ["Constructor:a.cpp:13"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Widget", "Widget real2(make_other())"), ["Constructor:a.cpp:13"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Pack", "Pack>(1)"), ["Constructor:a.cpp:6"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Box", "Box<int>>(alloc, 7)"), ["Constructor:a.cpp:2"]);
        assert_eq!(t.resolve_at("a.cpp", src, "Widget", "Widget>()"), ["Struct:a.cpp:11"]);
    }
}
