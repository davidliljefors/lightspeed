//! Semantic tokens: one classification per identifier, from the name's
//! candidates in the symbol database.
//!
//! No per-token resolution happens here. When every symbol with that name has
//! the same kind the answer is a hash lookup; otherwise cheap syntactic hints
//! (`name(`, `.name`, `name::`) narrow the candidates. Parameters and locals
//! come first, from one binding pass per function (see `Query::local_kinds`).

use super::types::matching_fwd;
use super::{LocalKind, Query, sig_tokens};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::symbols::{FileId, SymbolFlags, SymbolId, SymbolKind};

pub const TOKEN_TYPES: [&str; 14] = ["namespace", "class", "struct", "enum", "enumMember", "function", "method", "property", "macro", "type", "variable", "parameter", "typeParameter", "string"];
pub const MODIFIERS: [&str; 5] = ["static", "readonly", "abstract", "declaration", "unused"];
const DECLARATION: u8 = 8;
const UNUSED: u8 = 16;

const NAMESPACE: u8 = 0;
const CLASS: u8 = 1;
const ENUM: u8 = 3;
const ENUM_MEMBER: u8 = 4;
const FUNCTION: u8 = 5;
const METHOD: u8 = 6;
const PROPERTY: u8 = 7;
const MACRO: u8 = 8;
const TYPE: u8 = 9;
const VARIABLE: u8 = 10;
const PARAMETER: u8 = 11;
const TYPE_PARAMETER: u8 = 12;
const STRING: u8 = 13;

/// Byte ranges of the header names in `#include`/`#include_next`/`#import` lines, in source order.
fn include_names(toks: &[crate::lexer::Token], text: &str) -> Vec<(u32, u32)> {
    toks.windows(2)
        .filter(|w| w[0].kind == K::Hash && w[0].at_line_start() && !w[1].at_line_start() && matches!(w[1].text(text), "include" | "include_next" | "import"))
        .filter_map(|w| crate::workspace::index::include_name_span(text, w[0].start))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PpLine {
    None,
    SkipAll,
    MacrosOnly,
    DirectiveOnly,
}

fn pp_line_state(toks: &[Token], text: &str, hash_idx: usize) -> (PpLine, Option<usize>) {
    let Some(dir) = toks.get(hash_idx + 1).filter(|t| !t.at_line_start()) else {
        return (PpLine::DirectiveOnly, None);
    };
    let state = match dir.text(text) {
        "pragma" | "error" | "warning" | "line" | "else" | "endif" => PpLine::SkipAll,
        "if" | "elif" | "ifdef" | "ifndef" | "undef" | "elifdef" | "elifndef" => PpLine::MacrosOnly,
        _ => PpLine::DirectiveOnly,
    };
    (state, Some(hash_idx + 1))
}

fn is_pp_operator(name: &str) -> bool {
    matches!(
        name,
        "defined"
            | "__has_include"
            | "__has_include_next"
            | "__has_cpp_attribute"
            | "__has_c_attribute"
            | "__has_attribute"
            | "__has_builtin"
            | "__has_feature"
            | "__has_extension"
            | "__has_warning"
    )
}

/// True when `toks[lt]` (`<`) opens a template argument list immediately followed by `(`.
fn is_template_call(toks: &[Token], lt: usize) -> bool {
    let mut angle = 0u32;
    let mut paren = 0u32;
    for (j, t) in toks.iter().enumerate().skip(lt).take(128) {
        match t.kind {
            K::LParen | K::LBracket => paren += 1,
            K::RParen | K::RBracket => {
                let Some(p) = paren.checked_sub(1) else { return false };
                paren = p;
            }
            K::Semi | K::LBrace | K::RBrace => return false,
            K::Lt if paren == 0 => angle += 1,
            K::Gt if paren == 0 => {
                angle -= 1;
                if angle == 0 {
                    return toks.get(j + 1).is_some_and(|n| n.kind == K::LParen);
                }
            }
            _ => {}
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemTok {
    pub start: u32,
    pub len: u32,
    pub ty: u8,
    /// Bit set over [`MODIFIERS`].
    pub mods: u8,
}

fn token_type(k: SymbolKind) -> u8 {
    match k {
        SymbolKind::Namespace => NAMESPACE,
        // Themes colour `struct` like its keyword; the class-key says nothing about the type.
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::Union => CLASS,
        SymbolKind::Enum => ENUM,
        SymbolKind::EnumConstant => ENUM_MEMBER,
        SymbolKind::Function => FUNCTION,
        SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Destructor => METHOD,
        SymbolKind::Field => PROPERTY,
        SymbolKind::Variable => VARIABLE,
        SymbolKind::TypeAlias => TYPE,
        SymbolKind::Macro => MACRO,
    }
}

impl Query<'_> {
    /// The symbol that colours `toks[i]` among the same-named `cands` that `fits`,
    /// without per-token resolution or `TextStore` access: prefer the exact declaration
    /// at `tok_start`, then symbols in the current file, then `#include`-reachable files,
    /// breaking ties in favour of definitions over forward declarations.
    fn pick_candidate(
        &self,
        fi: Option<usize>,
        reach: Option<&hashbrown::HashSet<u32, rustc_hash::FxBuildHasher>>,
        file_ranks: &mut rustc_hash::FxHashMap<FileId, u8>,
        tok_start: u32,
        is_decl: bool,
        cands: &[SymbolId],
        fits: &dyn Fn(SymbolKind) -> bool,
    ) -> Option<SymbolId> {
        let db = &self.idx.db;
        let mut best: Option<(u8, SymbolId)> = None;
        for &c in cands {
            let s = db.symbol(c);
            if !fits(s.kind) {
                continue;
            }
            if let Some(enc) = db.enclosing_callable(c) {
                let enc_s = db.symbol(enc);
                let enc_rank = *file_ranks.entry(enc_s.file).or_insert_with(|| match self.idx.file_index(db.files.path(enc_s.file)) {
                    Some(sym_fi) if fi == Some(sym_fi) => 2,
                    Some(sym_fi) if reach.is_some_and(|r| r.contains(&(sym_fi as u32))) => 1,
                    _ => 0,
                });
                if enc_rank != 2 || tok_start < enc_s.extent_start || tok_start > enc_s.extent_end {
                    continue;
                }
            }
            // Translate `db.files` FileId -> `idx.files` slot once per unique FileId, since
            // `db.files` is case-sensitive while `idx.files` normalizes by `path_key`.
            let file_rank = *file_ranks.entry(s.file).or_insert_with(|| match self.idx.file_index(db.files.path(s.file)) {
                Some(sym_fi) if fi == Some(sym_fi) => 2,
                Some(sym_fi) if reach.is_some_and(|r| r.contains(&(sym_fi as u32))) => 1,
                _ => 0,
            });
            if is_decl && file_rank == 2 && db.name_range(c).0 == tok_start {
                return Some(c);
            }
            let score = (file_rank << 1) | u8::from(s.flags.contains(SymbolFlags::DEFINITION));
            if best.is_none_or(|(b, _)| score > b) {
                best = Some((score, c));
                if !is_decl && score == 5 {
                    break;
                }
            }
        }
        best.map(|(_, c)| c)
    }

    /// Sorted token indices of top-level member/base initializer identifiers in constructor
    /// initializer lists overlapping `[lo, hi)` (e.g. `m_log` in `: m_log(log), m_x{x}`).
    fn ctor_init_tokens(&self, toks: &[Token], fi: usize, lo: u32, hi: u32) -> Vec<usize> {
        let db = &self.idx.db;
        let mut out = Vec::new();
        for id in self.idx.file_symbols(fi) {
            let s = db.symbol(id);
            if s.kind != SymbolKind::Constructor || s.extent_start >= hi || s.extent_end < lo {
                continue;
            }
            let Ok(name_tok) = toks.binary_search_by_key(&s.name_offset, |t| t.start) else { continue };
            let Some(lparen) = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen) else { continue };
            let Some(rparen) = matching_fwd(toks, lparen) else { continue };
            let (mut j, mut in_init) = (rparen + 1, false);
            while let Some(t) = toks.get(j) {
                match t.kind {
                    K::Semi => break,
                    K::Colon if !in_init => in_init = true,
                    K::LParen | K::LBracket => j = matching_fwd(toks, j).unwrap_or(j),
                    K::Lt if in_init => j = matching_fwd(toks, j).unwrap_or(j),
                    K::LBrace if in_init && j > 0 && matches!(toks[j - 1].kind, K::Ident | K::Gt) => {
                        j = matching_fwd(toks, j).unwrap_or(j);
                    }
                    K::LBrace => break,
                    K::Ident if in_init && j > 0 && matches!(toks[j - 1].kind, K::Colon | K::Comma) => {
                        if toks.get(j + 1).is_some_and(|n| matches!(n.kind, K::LParen | K::LBrace)) {
                            out.push(j);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Classified identifiers of `text` that start inside `range` (all if `None`), in source order.
    pub fn semantic_tokens(&self, path: &str, text: &str, range: Option<(u32, u32)>) -> Vec<SemTok> {
        if self.cancelled() {
            return Vec::new();
        }
        let db = &self.idx.db;
        let toks = sig_tokens(text);
        let (lo, hi) = range.unwrap_or((0, u32::MAX));
        let locals = self.local_kinds(&toks, text, path, lo, hi);
        if self.cancelled() {
            return Vec::new();
        }
        let fi = self.idx.file_index(path);
        let reach = fi.map(|f| self.idx.reachable_files(f));
        let mut file_ranks: rustc_hash::FxHashMap<FileId, u8> = Default::default();
        // Name offsets of the symbols this file declares, sorted.
        let mut declared: Vec<u32> = fi.map(|f| self.idx.file_symbols(f).map(|id| db.name_range(id).0).collect()).unwrap_or_default();
        declared.sort_unstable();
        let ctor_inits = fi.map(|f| self.ctor_init_tokens(&toks, f, lo, hi)).unwrap_or_default();
        let first = toks.partition_point(|t| t.end() <= lo);
        let mut out = Vec::new();
        // A header name is one string, not a run of identifiers.
        let includes = include_names(&toks, text);
        out.extend(includes.iter().filter(|&&(s, e)| s < hi && e > lo).map(|&(s, e)| SemTok { start: s, len: e - s, ty: STRING, mods: 0 }));
        let (mut pp, mut pp_dir) = if first < toks.len() {
            let mut ls = first;
            while ls > 0 && !toks[ls].at_line_start() {
                ls -= 1;
            }
            if toks[ls].kind == K::Hash && toks[ls].at_line_start() {
                pp_line_state(&toks, text, ls)
            } else {
                (PpLine::None, None)
            }
        } else {
            (PpLine::None, None)
        };
        for i in first..toks.len() {
            if (i - first) % 256 == 255 && self.cancelled() {
                return Vec::new();
            }
            let t = &toks[i];
            if t.start >= hi {
                break;
            }
            if t.at_line_start() {
                if t.kind == K::Hash {
                    (pp, pp_dir) = pp_line_state(&toks, text, i);
                    continue;
                }
                pp = PpLine::None;
                pp_dir = None;
            }
            if t.kind != K::Ident || t.keyword == Keyword::Reserved {
                continue;
            }
            if pp_dir == Some(i) || pp == PpLine::SkipAll || (pp == PpLine::MacrosOnly && is_pp_operator(t.text(text))) {
                continue;
            }
            let inc = includes.partition_point(|&(_, e)| e <= t.start);
            if includes.get(inc).is_some_and(|&(s, _)| s <= t.start) {
                continue;
            }
            if pp != PpLine::MacrosOnly {
                if let Some((k, is_decl, is_unused)) = locals[i] {
                    let ty = match k {
                        LocalKind::Param => PARAMETER,
                        LocalKind::Variable => VARIABLE,
                        LocalKind::TemplateParam => TYPE_PARAMETER,
                    };
                    let mut mods = if is_decl { DECLARATION } else { 0 };
                    if is_unused {
                        mods |= UNUSED;
                    }
                    out.push(SemTok { start: t.start, len: t.len, ty, mods });
                    continue;
                }
            }
            let cands = db.lookup(t.text(text));
            if cands.is_empty() {
                continue;
            }
            let prev = i.checked_sub(1).map(|p| toks[p].kind);
            let next = toks.get(i + 1).map(|n| n.kind);
            let member = matches!(prev, Some(K::Dot | K::Arrow));
            let call = next == Some(K::LParen) || (next == Some(K::Lt) && is_template_call(&toks, i + 1));
            let scope = next == Some(K::ColonColon);
            let is_decl = declared.binary_search(&t.start).is_ok();
            let ctor_init = ctor_inits.binary_search(&i).is_ok();
            // `class X;` / `struct X` name a type, whatever else shares the name.
            let elaborated = i > 0 && matches!(toks[i - 1].keyword, Keyword::Class | Keyword::Struct | Keyword::Union | Keyword::Enum);
            let fits = |k: SymbolKind| {
                if pp == PpLine::MacrosOnly {
                    k == SymbolKind::Macro
                } else if elaborated {
                    k.is_type() || k == SymbolKind::Macro
                } else if member {
                    matches!(k, SymbolKind::Field | SymbolKind::Variable)
                } else if scope {
                    k.is_scope() || k == SymbolKind::TypeAlias
                } else if ctor_init {
                    k == SymbolKind::Field || k.is_type()
                } else if call {
                    (k.is_callable() && (is_decl || !matches!(k, SymbolKind::Constructor | SymbolKind::Destructor))) || k.is_type() || k == SymbolKind::Macro
                } else {
                    // A bare name is not a constructor, which shares its class's name.
                    !matches!(k, SymbolKind::Constructor | SymbolKind::Destructor)
                }
            };
            let c = if pp != PpLine::MacrosOnly && !elaborated && member && call {
                self.pick_candidate(fi, reach.as_deref(), &mut file_ranks, t.start, is_decl, cands, &|k| k == SymbolKind::Method)
                    .or_else(|| self.pick_candidate(fi, reach.as_deref(), &mut file_ranks, t.start, is_decl, cands, &|k| matches!(k, SymbolKind::Field | SymbolKind::Variable)))
            } else {
                self.pick_candidate(fi, reach.as_deref(), &mut file_ranks, t.start, is_decl, cands, &fits)
            };
            let Some(c) = c else { continue };
            let s = db.symbol(c);
            let mut mods = if is_decl { DECLARATION } else { 0 };
            for (bit, flag) in [(1, SymbolFlags::STATIC), (2, SymbolFlags::CONST), (4, SymbolFlags::PURE)] {
                if s.flags.contains(flag) {
                    mods |= bit;
                }
            }
            out.push(SemTok { start: t.start, len: t.len, ty: token_type(s.kind), mods });
        }
        out.sort_unstable_by_key(|t| t.start);
        out
    }
}
