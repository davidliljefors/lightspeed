//! Native, zero-false-positive C++ diagnostics (Phase 1: preprocessor & syntax).
//!
//! Policy: **precision over recall**. Every diagnostic rule is gated so that
//! incomplete environments (unresolved headers, unknown compiler profiles,
//! generated headers, or macro-expanded delimiters) suppress ambiguous errors
//! rather than emitting false positives.

use std::hash::Hasher;

use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use crate::lexer::{Keyword as Kw, Token, TokenFlags, TokenKind as K};
use crate::parser::{OpaqueKind, ParseOutput};
use crate::pp::{DiagKind, PpOutput, Profile};
use crate::query::Query;
use crate::query::types::{has_local_record_def, matching_back, matching_fwd};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// Controls which diagnostic phases are active. Defaults to [`Self::Off`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DiagnosticsMode {
    #[default]
    Off,
    Syntax,
    Semantic,
    All,
}

impl DiagnosticsMode {
    #[inline]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    #[inline]
    pub const fn includes_syntax(self) -> bool {
        matches!(self, Self::Syntax | Self::All)
    }

    #[inline]
    pub const fn includes_semantic(self) -> bool {
        matches!(self, Self::Semantic | Self::All)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Syntax => "syntax",
            Self::Semantic => "semantic",
            Self::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" => Some(Self::Off),
            "syntax" => Some(Self::Syntax),
            "semantic" => Some(Self::Semantic),
            "all" | "true" | "1" => Some(Self::All),
            _ => None,
        }
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        match v {
            serde_json::Value::Bool(true) => Some(Self::All),
            serde_json::Value::Bool(false) => Some(Self::Off),
            serde_json::Value::String(s) => Self::parse(s),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl DiagnosticSeverity {
    #[inline]
    pub const fn lsp_code(self) -> u8 {
        match self {
            Self::Error => 1,
            Self::Warning => 2,
            Self::Information => 3,
            Self::Hint => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    PpCond,
    PpExpr,
    IncludeNotFound,
    UnterminatedLiteral,
    BracketMismatch,
    BracketUnclosed,
    MissingSemicolon,
    MissingStmtSemicolon,
    UnknownMember,
    MemberAccessOp,
    WrongArgCount,
    UnresolvedIdent,
    ReturnMismatch,
}

impl DiagnosticCode {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PpCond => "pp-cond",
            Self::PpExpr => "pp-expr",
            Self::IncludeNotFound => "include-not-found",
            Self::UnterminatedLiteral => "unterminated-literal",
            Self::BracketMismatch => "bracket-mismatch",
            Self::BracketUnclosed => "bracket-unclosed",
            Self::MissingSemicolon | Self::MissingStmtSemicolon => "missing-semicolon",
            Self::UnknownMember => "unknown-member",
            Self::MemberAccessOp => "member-access-op",
            Self::WrongArgCount => "wrong-arg-count",
            Self::UnresolvedIdent => "unresolved-ident",
            Self::ReturnMismatch => "return-mismatch",
        }
    }

    #[inline]
    pub const fn is_semantic(self) -> bool {
        matches!(
            self,
            Self::UnknownMember
                | Self::MemberAccessOp
                | Self::WrongArgCount
                | Self::UnresolvedIdent
                | Self::ReturnMismatch
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub severity: DiagnosticSeverity,
    /// Inclusive start byte offset in the main file.
    pub start: u32,
    /// Exclusive end byte offset in the main file (`end >= start`).
    pub end: u32,
    pub message: String,
}

/// Context needed to gate diagnostics with zero false positives.
#[derive(Clone, Copy, Debug)]
pub struct FileDiagContext {
    /// True only when the file is a TU with an exact compile-database entry
    /// (not a header with inherited/guessed flags or an orphan file).
    pub is_exact_tu: bool,
    /// True only when system include discovery succeeded for this TU's flag set
    /// and no `--sysroot` / `-isysroot` / framework ambiguity is present.
    pub has_system_includes: bool,
    /// Effective compiler profile used during preprocessing.
    pub profile: Profile,
    pub mode: DiagnosticsMode,
}

/// Per-file diagnostic snapshot captured while `PpOutput` and `ParseOutput` are live.
#[derive(Clone, Debug, Default)]
pub struct FileDiagData {
    pub diagnostics: Vec<Diagnostic>,
    /// Sorted byte offsets of non-macro main-file tokens (used by later phases).
    pub main_tok_offsets: Vec<u32>,
    /// Sorted byte ranges `(start, end)` of inactive `#if`/`#else`/`#elif` regions in the main file.
    pub skipped: Vec<(u32, u32)>,
    /// Normalized paths of every header file actually entered while preprocessing this file
    /// (excluding the main file itself).
    pub entered_headers: Vec<String>,
    /// Number of unresolved `#include` directives encountered while preprocessing this file.
    pub unresolved_includes: u32,
    /// True only when the file is a TU with an exact compile-database entry.
    pub is_exact_tu: bool,
}

impl FileDiagData {
    /// Deterministic 64-bit digest of the diagnostic list, used to suppress duplicate LSP publishes.
    pub fn digest(&self) -> u64 {
        Self::digest_of(&self.diagnostics)
    }

    /// Deterministic 64-bit digest of an arbitrary diagnostic slice.
    pub fn digest_of(diagnostics: &[Diagnostic]) -> u64 {
        let mut h = FxHasher::default();
        h.write_usize(diagnostics.len());
        for d in diagnostics {
            h.write_u8(d.code as u8);
            h.write_u8(d.severity as u8);
            h.write_u32(d.start);
            h.write_u32(d.end);
            h.write(d.message.as_bytes());
        }
        h.finish()
    }

    /// True if Phase 1 found any structural/preprocessor error in this file that
    /// should block Phase 2/3 semantic diagnostics.
    pub fn has_structural_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| {
            d.severity == DiagnosticSeverity::Error
                && !d.code.is_semantic()
                && d.code != DiagnosticCode::MissingStmtSemicolon
        })
    }

    /// True if `off` is the start byte offset of a non-macro active token in this TU.
    #[inline]
    pub fn has_main_tok(&self, off: u32) -> bool {
        self.main_tok_offsets.binary_search(&off).is_ok()
    }

    /// True if `off` lies inside an inactive `#if`/`#else`/`#elif` skipped region.
    #[inline]
    pub fn is_skipped(&self, off: u32) -> bool {
        let idx = self.skipped.partition_point(|&(_, end)| end <= off);
        self.skipped.get(idx).is_some_and(|&(start, end)| off >= start && off < end)
    }

    /// True if any skipped region overlaps the byte range `[start, end)`.
    #[inline]
    pub fn has_skipped_overlap(&self, start: u32, end: u32) -> bool {
        let idx = self.skipped.partition_point(|&(_, se)| se <= start);
        self.skipped.get(idx).is_some_and(|&(ss, _)| ss < end)
    }
}

/// Returns true for common build-time generated headers that may not exist on disk yet.
pub fn is_generated_header(inc_name: &str) -> bool {
    let base = inc_name.rsplit(['/', '\\']).next().unwrap_or(inc_name);
    let lower = base.to_ascii_lowercase();
    lower.ends_with(".generated.h")
        || lower.ends_with(".generated.inl")
        || lower.ends_with(".pb.h")
        || lower.ends_with(".pb.cc")
        || lower.ends_with(".grpc.pb.h")
        || lower.ends_with(".tlh")
        || lower.ends_with(".g.h")
        || lower.ends_with(".gen.h")
        || lower.ends_with(".gen.cpp")
        || lower.ends_with(".gen.inl")
        || (lower.starts_with("moc_") && lower.ends_with(".cpp"))
        || (lower.starts_with("ui_") && lower.ends_with(".h"))
}

/// Captures Phase 1 diagnostics and main-file token offsets from a freshly preprocessed & parsed file.
pub fn analyze_file(out: &PpOutput, pres: &ParseOutput, src: &str, ctx: FileDiagContext) -> FileDiagData {
    if !ctx.mode.is_enabled() {
        return FileDiagData::default();
    }

    let mut main_tok_offsets: Vec<u32> = out
        .tokens
        .iter()
        .filter(|t| !t.from_macro() && !t.pooled())
        .map(|t| t.off)
        .collect();
    main_tok_offsets.sort_unstable();
    main_tok_offsets.dedup();

    let mut diagnostics = Vec::new();
    collect_pp_diags(out, src, &ctx, &mut diagnostics);
    collect_unterminated_literals(out, src, &mut diagnostics);
    collect_bracket_diags(out, src, &mut diagnostics);
    collect_missing_semicolons(out, pres, src, &mut diagnostics);
    collect_missing_stmt_semicolons(out, pres, src, &ctx, &mut diagnostics);

    diagnostics.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.code.cmp(&b.code)));
    diagnostics.dedup();

    FileDiagData {
        diagnostics,
        main_tok_offsets,
        skipped: out.skipped.clone(),
        entered_headers: out.entered.clone(),
        unresolved_includes: out.stats.unresolved,
        is_exact_tu: ctx.is_exact_tu,
    }
}

fn directive_span(src: &str, loc: u32) -> (u32, u32) {
    let max = src.len() as u32;
    let start = loc.min(max);
    let Some(rest) = src.get(start as usize..) else {
        return (start, start);
    };
    let bytes = rest.as_bytes();
    let mut i = 0;
    if bytes.first() == Some(&b'#') {
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
    }
    let end = if i > 0 { start + i as u32 } else { (start + 1).min(max) };
    (start, end)
}

fn include_arg_span(src: &str, hash: u32) -> Option<(u32, u32)> {
    let rest = src.get(hash as usize..)?;
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let after_hash = line.strip_prefix('#')?.trim_start();
    let after_kw = after_hash.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_').trim_start();
    let close = match after_kw.chars().next()? {
        '"' => '"',
        '<' => '>',
        _ => return None,
    };
    let start = line.len() - after_kw.len();
    let inner_end = line[start + 1..].find(close)?;
    Some((hash + start as u32, hash + (start + 1 + inner_end + 1) as u32))
}

fn collect_pp_diags(out: &PpOutput, src: &str, ctx: &FileDiagContext, diags: &mut Vec<Diagnostic>) {
    for d in &out.diagnostics {
        match d.kind {
            DiagKind::UnterminatedIf | DiagKind::ElseWithoutIf | DiagKind::EndifWithoutIf | DiagKind::ElseAfterElse => {
                let (start, end) = directive_span(src, d.loc);
                let message = match d.kind {
                    DiagKind::UnterminatedIf => "unterminated #if/#ifdef/#ifndef",
                    DiagKind::ElseWithoutIf => "#else/#elif without matching #if",
                    DiagKind::EndifWithoutIf => "#endif without matching #if",
                    DiagKind::ElseAfterElse => "#else/#elif after #else",
                    _ => unreachable!(),
                };
                diags.push(Diagnostic {
                    code: DiagnosticCode::PpCond,
                    severity: DiagnosticSeverity::Error,
                    start,
                    end,
                    message: message.into(),
                });
            }
            DiagKind::BadExpression | DiagKind::DivisionByZero => {
                if out.stats.unresolved == 0 && !d.has_builtin && ctx.profile != Profile::None {
                    let (start, end) = directive_span(src, d.loc);
                    let message = match d.kind {
                        DiagKind::BadExpression => "invalid preprocessor expression",
                        DiagKind::DivisionByZero => "division by zero in preprocessor expression",
                        _ => unreachable!(),
                    };
                    diags.push(Diagnostic {
                        code: DiagnosticCode::PpExpr,
                        severity: DiagnosticSeverity::Error,
                        start,
                        end,
                        message: message.into(),
                    });
                }
            }
            DiagKind::IncludeNotFound => {
                if !ctx.is_exact_tu {
                    continue;
                }
                let Some(rec) = out.includes.iter().find(|r| r.loc == d.loc && out.include_path(r).is_none()) else {
                    continue;
                };
                if rec.angled && !ctx.has_system_includes {
                    continue;
                }
                let inc_name = out.include_name(rec);
                if is_generated_header(inc_name) {
                    continue;
                }
                let (start, end) = include_arg_span(src, d.loc).unwrap_or_else(|| directive_span(src, d.loc));
                diags.push(Diagnostic {
                    code: DiagnosticCode::IncludeNotFound,
                    severity: DiagnosticSeverity::Error,
                    start,
                    end,
                    message: format!("file not found: '{inc_name}'"),
                });
            }
            // Never publish UserError (#error), ExpansionLimit, IncludeTooDeep, or other noisy PP diagnostics.
            DiagKind::UserError
            | DiagKind::ExpansionLimit
            | DiagKind::IncludeTooDeep
            | DiagKind::BadInclude
            | DiagKind::BadDefine
            | DiagKind::UnterminatedMacroArgs
            | DiagKind::UnknownDirective
            | DiagKind::BadDirective => {}
        }
    }
}

fn collect_unterminated_literals(out: &PpOutput, src: &str, diags: &mut Vec<Diagnostic>) {
    let max = src.len() as u32;
    for t in &out.tokens {
        if !t.unterminated() {
            continue;
        }
        let (start, end) = if !t.pooled() && !t.from_macro() {
            (t.off.min(max), (t.off + t.len).min(max))
        } else {
            let s = t.loc.min(max);
            (s, (s + 1).min(max))
        };
        let message = match t.kind {
            K::String => "unterminated string literal",
            K::Char => "unterminated character literal",
            _ => "unterminated literal",
        };
        diags.push(Diagnostic {
            code: DiagnosticCode::UnterminatedLiteral,
            severity: DiagnosticSeverity::Error,
            start,
            end,
            message: message.into(),
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delim {
    Paren,
    Brace,
    Bracket,
}

impl Delim {
    fn open_ch(self) -> char {
        match self {
            Self::Paren => '(',
            Self::Brace => '{',
            Self::Bracket => '[',
        }
    }

    fn close_ch(self) -> char {
        match self {
            Self::Paren => ')',
            Self::Brace => '}',
            Self::Bracket => ']',
        }
    }
}

#[derive(Clone, Copy)]
struct OpenDelim {
    kind: Delim,
    loc: u32,
    len: u32,
    from_macro: bool,
}

fn collect_bracket_diags(out: &PpOutput, src: &str, diags: &mut Vec<Diagnostic>) {
    let max = src.len() as u32;
    let unresolved = out.stats.unresolved;
    let mut stack: Vec<OpenDelim> = Vec::new();

    for t in &out.tokens {
        let open = match t.kind {
            K::LParen => Some(Delim::Paren),
            K::LBrace => Some(Delim::Brace),
            K::LBracket => Some(Delim::Bracket),
            _ => None,
        };
        if let Some(kind) = open {
            stack.push(OpenDelim { kind, loc: t.loc, len: if t.from_macro() { 1 } else { t.len.max(1) }, from_macro: t.from_macro() });
            continue;
        }

        let close = match t.kind {
            K::RParen => Some(Delim::Paren),
            K::RBrace => Some(Delim::Brace),
            K::RBracket => Some(Delim::Bracket),
            _ => None,
        };
        let Some(kind) = close else { continue };

        match stack.last() {
            Some(top) if top.kind == kind => {
                stack.pop();
            }
            None => {
                if !t.from_macro() && unresolved == 0 {
                    let s = t.loc.min(max);
                    let e = (s + t.len.max(1)).min(max);
                    diags.push(Diagnostic {
                        code: DiagnosticCode::BracketMismatch,
                        severity: DiagnosticSeverity::Error,
                        start: s,
                        end: e,
                        message: format!("unmatched closing '{}'", kind.close_ch()),
                    });
                }
            }
            Some(&top) => {
                if let Some(pos) = stack.iter().rposition(|o| o.kind == kind) {
                    // An outer opener matches this closer: the inner opener(s) above it are unclosed.
                    // Report on the unclosed opener(s) instead of blaming the outer closer.
                    if !t.from_macro() {
                        for open in &stack[pos + 1..] {
                            if open.from_macro {
                                continue;
                            }
                            let s = open.loc.min(max);
                            let e = (s + open.len.max(1)).min(max);
                            diags.push(Diagnostic {
                                code: DiagnosticCode::BracketUnclosed,
                                severity: DiagnosticSeverity::Error,
                                start: s,
                                end: e,
                                message: format!("unclosed '{}'", open.kind.open_ch()),
                            });
                        }
                    }
                    stack.truncate(pos);
                } else {
                    let suppress = t.from_macro() || (top.from_macro && unresolved > 0);
                    if !suppress {
                        let s = t.loc.min(max);
                        let e = (s + t.len.max(1)).min(max);
                        diags.push(Diagnostic {
                            code: DiagnosticCode::BracketMismatch,
                            severity: DiagnosticSeverity::Error,
                            start: s,
                            end: e,
                            message: format!(
                                "mismatched closing '{}': expected '{}'",
                                kind.close_ch(),
                                top.kind.close_ch()
                            ),
                        });
                    }
                }
            }
        }
    }

    if unresolved == 0 {
        for open in stack {
            if open.from_macro {
                continue;
            }
            let s = open.loc.min(max);
            let e = (s + open.len).min(max);
            diags.push(Diagnostic {
                code: DiagnosticCode::BracketUnclosed,
                severity: DiagnosticSeverity::Error,
                start: s,
                end: e,
                message: format!("unclosed '{}'", open.kind.open_ch()),
            });
        }
    }
}

fn is_decl_start_after_type_def(t: &crate::pp::PpToken) -> bool {
    match t.kind {
        K::RBrace => true,
        K::Keyword => matches!(
            t.keyword,
            Kw::Class
                | Kw::Struct
                | Kw::Union
                | Kw::Enum
                | Kw::Namespace
                | Kw::Template
                | Kw::Using
                | Kw::Typedef
                | Kw::Static
                | Kw::Inline
                | Kw::Extern
                | Kw::Constexpr
                | Kw::Consteval
                | Kw::Constinit
                | Kw::Virtual
                | Kw::Friend
                | Kw::Public
                | Kw::Private
                | Kw::Protected
        ),
        _ => false,
    }
}

fn collect_missing_semicolons(out: &PpOutput, pres: &ParseOutput, src: &str, diags: &mut Vec<Diagnostic>) {
    let max = src.len() as u32;
    for &close_idx in &pres.type_def_closes {
        let idx = close_idx as usize;
        let Some(close_tok) = out.tokens.get(idx) else { continue };
        if close_tok.kind != K::RBrace || close_tok.from_macro() {
            continue;
        }
        match out.tokens.get(idx + 1) {
            None => {
                // Missing `;` at EOF after `struct Foo {}` is a real error; gate on unresolved == 0
                // in case a missing trailing include supplied the declarator/semicolon.
                if out.stats.unresolved == 0 {
                    let s = close_tok.loc.min(max);
                    let e = (s + close_tok.len.max(1)).min(max);
                    diags.push(Diagnostic {
                        code: DiagnosticCode::MissingSemicolon,
                        severity: DiagnosticSeverity::Error,
                        start: s,
                        end: e,
                        message: "expected ';' after type definition".into(),
                    });
                }
            }
            Some(next_tok) => {
                if next_tok.from_macro() || !is_decl_start_after_type_def(next_tok) {
                    continue;
                }
                // Only fire when the next token is on a new line relative to `}`.
                let between = src.get(close_tok.loc as usize..next_tok.loc as usize);
                if between.is_none_or(|b| !b.contains('\n')) {
                    continue;
                }
                let s = close_tok.loc.min(max);
                let e = (s + close_tok.len.max(1)).min(max);
                diags.push(Diagnostic {
                    code: DiagnosticCode::MissingSemicolon,
                    severity: DiagnosticSeverity::Error,
                    start: s,
                    end: e,
                    message: "expected ';' after type definition".into(),
                });
            }
        }
    }
}

fn is_stmt_start_kw(text: &str) -> bool {
    matches!(
        text,
        "return"
            | "co_return"
            | "break"
            | "continue"
            | "goto"
            | "for"
            | "while"
            | "if"
            | "switch"
            | "do"
            | "try"
            | "throw"
    )
}

fn is_expr_end_tok(t: &crate::pp::PpToken, text: &str) -> bool {
    match t.kind {
        K::Number | K::String | K::Char | K::RParen | K::RBracket => true,
        K::Op => matches!(text, "++" | "--"),
        K::Ident => !matches!(
            text,
            "else"
                | "do"
                | "try"
                | "__try"
                | "__finally"
                | "goto"
                | "case"
                | "default"
                | "const"
                | "volatile"
                | "mutable"
                | "override"
                | "final"
        ),
        _ => false,
    }
}

fn is_all_caps_macro_name(name: &str) -> bool {
    let mut upper = 0u32;
    for b in name.bytes() {
        if b.is_ascii_uppercase() {
            upper += 1;
        } else if !b.is_ascii_digit() && b != b'_' {
            return false;
        }
    }
    upper >= 2
}

fn matching_pp_paren_back(toks: &[crate::pp::PpToken], close: usize, min_idx: usize) -> Option<usize> {
    let mut depth = 0u32;
    let mut k = close;
    loop {
        match toks[k].kind {
            K::RParen => depth += 1,
            K::LParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
        if k == min_idx {
            return None;
        }
        k -= 1;
    }
}

fn is_ternary_colon(toks: &[crate::pp::PpToken], colon_idx: usize, body_start: usize) -> bool {
    let mut k = colon_idx;
    let mut depth = 0u32;
    while k > body_start {
        k -= 1;
        let t = &toks[k];
        if depth == 0 {
            if t.kind == K::Question {
                return true;
            }
            if matches!(t.kind, K::Semi | K::LBrace | K::RBrace | K::Colon) {
                return false;
            }
        }
        match t.kind {
            K::RParen | K::RBracket | K::RBrace => depth += 1,
            K::LParen | K::LBracket | K::LBrace => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Walks backward from `i` to the previous statement boundary (`;`, `{`, `}`, or label `:`)
/// inside `(body_start..=i)`, returning `(stmt_start, has_macro_or_pooled)`.
fn scan_stmt_back(toks: &[crate::pp::PpToken], i: usize, body_start: usize) -> (usize, bool) {
    let mut k = i;
    let mut depth = 0u32;
    let mut has_macro = false;
    while k > body_start {
        let t = &toks[k];
        if depth == 0 {
            if matches!(t.kind, K::Semi | K::LBrace | K::RBrace) {
                return (k + 1, has_macro);
            }
            if t.kind == K::Colon && !is_ternary_colon(toks, k, body_start) {
                return (k + 1, has_macro);
            }
        }
        if t.from_macro() || t.pooled() {
            has_macro = true;
        }
        match t.kind {
            K::RParen | K::RBracket | K::RBrace => depth += 1,
            K::LParen | K::LBracket | K::LBrace => depth = depth.saturating_sub(1),
            _ => {}
        }
        k -= 1;
    }
    (body_start + 1, has_macro)
}

fn line_starts_with_asm(src: &str, off: u32) -> bool {
    let off = (off as usize).min(src.len());
    let line_start = src[..off].rfind('\n').map_or(0, |p| p + 1);
    let mut rest = src[line_start..off].trim_start();
    // Skip an optional leading `label:` prefix on the same line.
    if let Some(colon) = rest.find(':') {
        let before = rest[..colon].trim_end();
        if !before.is_empty() && before.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            rest = rest[colon + 1..].trim_start();
        }
    }
    let word_len = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
    matches!(&rest[..word_len], "__asm" | "_asm" | "asm")
}

fn is_paren_header_before(t: &crate::pp::PpToken, text: &str) -> bool {
    match t.kind {
        K::RBracket | K::Gt => true,
        K::Ident | K::Keyword => matches!(
            text,
            "if" | "for"
                | "while"
                | "switch"
                | "catch"
                | "constexpr"
                | "consteval"
                | "each"
                | "__pragma"
                | "_Pragma"
                | "__attribute__"
                | "__declspec"
                | "alignas"
                | "noexcept"
                | "requires"
                | "__if_exists"
                | "__if_not_exists"
                | "__except"
        ),
        _ => false,
    }
}

fn collect_missing_stmt_semicolons(
    out: &PpOutput,
    pres: &ParseOutput,
    src: &str,
    ctx: &FileDiagContext,
    diags: &mut Vec<Diagnostic>,
) {
    if !ctx.mode.is_enabled()
        || !ctx.is_exact_tu
        || out.stats.unresolved != 0
        || out.has_diag(DiagKind::UnterminatedMacroArgs)
        || out.has_diag(DiagKind::ExpansionLimit)
        || diags.iter().any(|d| matches!(d.code, DiagnosticCode::BracketMismatch | DiagnosticCode::BracketUnclosed))
    {
        return;
    }

    let max = src.len() as u32;
    let toks = &out.tokens;

    for blk in &pres.opaque {
        if blk.kind != OpaqueKind::Body {
            continue;
        }
        let body_start = blk.start as usize;
        let body_end = (blk.end as usize).min(toks.len());
        if body_end <= body_start + 2 {
            continue;
        }

        for i in (body_start + 1)..(body_end - 1) {
            let tok_i = &toks[i];
            let tok_next = &toks[i + 1];
            if tok_i.from_macro() || tok_i.pooled() || tok_next.from_macro() || tok_next.pooled() {
                continue;
            }
            if tok_next.kind != K::Ident {
                continue;
            }
            let next_text = out.text(tok_next, src);
            if !is_stmt_start_kw(next_text) {
                continue;
            }

            let i_end = tok_i.off + tok_i.len;
            let next_start = tok_next.off;
            if next_start <= i_end {
                continue;
            }
            let Some(between) = src.get(i_end as usize..next_start as usize) else {
                continue;
            };
            if !between.contains('\n') {
                continue;
            }

            let i_text = out.text(tok_i, src);
            if !is_expr_end_tok(tok_i, i_text) {
                continue;
            }

            // Guard 2: no preprocessor directive between `i` and `i + 1`.
            if has_pp_directive_between(src, i_end, next_start) {
                continue;
            }

            // Guard 8: C++ attribute `]]`.
            if tok_i.kind == K::RBracket && toks[i - 1].kind == K::RBracket {
                continue;
            }

            // Guard 4: `)` followed by `throw` or `try`.
            if tok_i.kind == K::RParen && matches!(next_text, "throw" | "try") {
                continue;
            }

            // Guard 1: zero `from_macro` / pooled tokens anywhere in the statement.
            let (stmt_start, has_macro) = scan_stmt_back(toks, i, body_start);
            if has_macro || stmt_start > i {
                continue;
            }

            // Guard 7: brace-less MSVC/GCC asm statement (check the physical line too, since
            // MSVC asm uses `;` for comments and `:` for segment overrides like `fs:[0x30]`).
            if matches!(out.text(&toks[stmt_start], src), "__asm" | "_asm" | "asm") || line_starts_with_asm(src, tok_i.off) {
                continue;
            }

            if tok_i.kind == K::RParen {
                let Some(open_p) = matching_pp_paren_back(toks, i, body_start) else {
                    continue;
                };
                if open_p > body_start {
                    let before = &toks[open_p - 1];
                    let before_text = out.text(before, src);
                    // Guard 5: paren header guard (`if (...)`, `for (...)`, `[]()`, `__attribute__(...)`, etc.).
                    if is_paren_header_before(before, before_text) {
                        continue;
                    }
                    // Guard 3: unexpanded ALL_CAPS call `IDENT(...)`.
                    let standalone_call = open_p == stmt_start + 1
                        || (open_p >= 2 && {
                            let prev = &toks[open_p - 2];
                            prev.kind == K::RParen
                                || (prev.kind == K::Ident && matches!(out.text(prev, src), "else" | "do" | "try"))
                        });
                    if standalone_call && before.kind == K::Ident && is_all_caps_macro_name(before_text) {
                        continue;
                    }
                }
            }

            let pos = i_end.min(max);
            let bytes = src.as_bytes();
            let mut line_start = pos as usize;
            while line_start > 0 && bytes[line_start - 1] != b'\n' {
                line_start -= 1;
            }
            while line_start < pos as usize && matches!(bytes[line_start], b' ' | b'\t' | b'\r') {
                line_start += 1;
            }
            diags.push(Diagnostic {
                code: DiagnosticCode::MissingStmtSemicolon,
                severity: DiagnosticSeverity::Error,
                start: (line_start as u32).min(pos),
                end: pos,
                message: "expected ';' after statement".into(),
            });
        }
    }
}

/// Returns true iff `record` has a single complete definition reachable from
/// `cur_file`, is neither a template nor a specialization, was parsed without
/// incomplete constructs (`#if`, opaque blocks, recoveries, `__declspec(property)`,
/// `decltype`), has no unresolved bases, and every transitive base is also complete.
pub fn is_record_complete(q: &Query, cur_file: Option<usize>, record: SymbolId) -> bool {
    let Some(cur_fi) = cur_file else {
        return false;
    };
    let idx = q.index();
    let db = &idx.db;
    let hier = &idx.hier;
    let reachable = idx.reachable_files(cur_fi);
    let is_reachable = |sym: SymbolId| -> bool {
        let file_path = db.files.path(db.symbol(sym).file);
        idx.file_index(file_path).is_some_and(|f| f == cur_fi || reachable.contains(&(f as u32)))
    };
    let mut visited: FxHashSet<SymbolId> = FxHashSet::default();
    let mut stack = vec![record];
    while let Some(cur) = stack.pop() {
        let s = db.symbol(cur);
        if !s.kind.is_record() || s.flags.contains(SymbolFlags::DEAD) {
            return false;
        }
        let qname = db.qualified_name(cur);
        let mut def: Option<SymbolId> = None;
        for &cand in db.lookup_id(s.name) {
            let cs = db.symbol(cand);
            if cs.kind.is_record()
                && cs.flags.contains(SymbolFlags::DEFINITION)
                && !cs.flags.contains(SymbolFlags::DEAD)
                && db.qualified_name(cand) == qname
                && is_reachable(cand)
            {
                if def.is_some() {
                    // Multiple reachable definitions -> incomplete.
                    return false;
                }
                def = Some(cand);
            }
        }
        let Some(def) = def else {
            return false;
        };
        if s.flags.contains(SymbolFlags::DEFINITION) && def != cur {
            return false;
        }
        if !visited.insert(def) {
            continue;
        }
        let ds = db.symbol(def);
        if db.is_incomplete_record(def)
            || ds.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::SPECIALIZATION)
            || hier.has_unresolved_base(def)
        {
            return false;
        }
        for &b in hier.bases(def) {
            if !visited.contains(&b) {
                stack.push(b);
            }
        }
    }
    true
}

/// Returns true if `record` or any transitive base declares a member named `name`,
/// including direct children, anonymous union/struct members, and unscoped enum enumerators.
fn record_has_member(q: &Query, record: SymbolId, name: &str) -> bool {
    let idx = q.index();
    let db = &idx.db;
    let hier = &idx.hier;
    let mut visited: FxHashSet<SymbolId> = FxHashSet::default();
    let mut stack = vec![record];
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        for &m in db.children(cur) {
            let ms = db.symbol(m);
            if ms.flags.contains(SymbolFlags::DEAD) {
                continue;
            }
            if db.name(m) == name {
                return true;
            }
            if ms.kind == SymbolKind::Enum && !ms.flags.contains(SymbolFlags::SCOPED) {
                for &e in db.children(m) {
                    if !db.symbol(e).flags.contains(SymbolFlags::DEAD) && db.name(e) == name {
                        return true;
                    }
                }
            } else if ms.kind.is_record() && (db.name(m).is_empty() || db.name(m).starts_with("<anon")) {
                stack.push(m);
            }
        }
        for &b in hier.bases(cur) {
            if !visited.contains(&b) {
                stack.push(b);
            }
        }
    }
    false
}

/// Lexes `text` for semantic diagnostics, stripping `#...` preprocessor directive lines
/// and tokens inside inactive `#if`/`#else`/`#elif` skipped regions so inactive declarations
/// and directives never leak into type lookup or call argument counting.
fn active_semantic_tokens(text: &str, data: &FileDiagData) -> Vec<Token> {
    let raw = crate::query::sig_tokens(text);
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let t = raw[i];
        if t.kind == K::Hash && t.flags.contains(TokenFlags::BOL) {
            i += 1;
            while i < raw.len() && !raw[i].flags.contains(TokenFlags::BOL) {
                i += 1;
            }
            continue;
        }
        if !data.is_skipped(t.start) {
            out.push(t);
        }
        i += 1;
    }
    out
}

/// True if the raw source slice `text[start..end]` contains a preprocessor directive line (`#` at start of line).
fn has_pp_directive_between(text: &str, start: u32, end: u32) -> bool {
    let Some(slice) = text.get(start as usize..end as usize) else {
        return false;
    };
    let at_line_start = start == 0 || text.as_bytes().get(start as usize - 1) == Some(&b'\n');
    let mut bol = at_line_start;
    for b in slice.bytes() {
        match b {
            b'\n' => bol = true,
            b' ' | b'\t' | b'\r' => {}
            b'#' if bol => return true,
            _ => bol = false,
        }
    }
    false
}

/// Runs Phase 2 semantic diagnostics (Tier 2: `unknown-member`, `member-access-op`;
/// Tier 3: `wrong-arg-count`) and, when `mode == DiagnosticsMode::All`, Phase 3
/// diagnostics (Tier 4: `unresolved-ident`; Tier 5: `return-mismatch`) on a TU.
/// Returns `None` if cancelled mid-way.
pub fn analyze_semantic(q: &Query, path: &str, text: &str, data: &FileDiagData, mode: DiagnosticsMode) -> Option<Vec<Diagnostic>> {
    if !mode.includes_semantic() || !data.is_exact_tu || data.has_structural_errors() {
        return Some(Vec::new());
    }
    if q.cancelled() {
        return None;
    }
    let toks = active_semantic_tokens(text, data);
    let fi = q.index().file_index(path);
    let is_c_file = path.ends_with(".c") || path.ends_with(".C");
    let mut diagnostics = Vec::new();

    collect_member_diags(q, path, text, &toks, fi, data, &mut diagnostics)?;
    if !is_c_file {
        collect_call_diags(q, path, text, &toks, fi, data, &mut diagnostics)?;
        if mode == DiagnosticsMode::All {
            collect_qualified_unresolved_diags(q, text, &toks, fi, data, &mut diagnostics)?;
            if data.unresolved_includes == 0 {
                collect_unqualified_unresolved_diags(q, text, &toks, fi, data, &mut diagnostics)?;
            }
            collect_return_mismatch_diags(q, text, &toks, fi, data, &mut diagnostics)?;
        }
    }

    diagnostics.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.code.cmp(&b.code)));
    diagnostics.dedup();
    Some(diagnostics)
}

/// True if the `->` at `arrow_idx` is a trailing return type (`auto f() -> T` or `[]() -> T`).
fn is_trailing_return_type(toks: &[Token], text: &str, arrow_idx: usize) -> bool {
    if arrow_idx == 0 {
        return false;
    }
    let prev = toks[arrow_idx - 1];
    if matches!(prev.kind, K::Amp | K::AmpAmp)
        || matches!(prev.keyword, Kw::Const | Kw::Volatile | Kw::Noexcept | Kw::Mutable | Kw::Override | Kw::Final)
    {
        return true;
    }
    if prev.kind == K::RParen {
        // Walk backwards to find matching `(`.
        let mut depth = 0i32;
        let mut open = None;
        for j in (0..arrow_idx).rev() {
            match toks[j].kind {
                K::RParen => depth += 1,
                K::LParen => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(open) = open {
            if open > 0 && toks[open - 1].kind == K::RBracket {
                return true; // `[]() -> T`
            }
            if open > 0 && toks[open - 1].kind == K::Ident {
                for j in (0..open - 1).rev() {
                    let t = toks[j];
                    if matches!(t.kind, K::Semi | K::LBrace | K::RBrace | K::Eq) {
                        break;
                    }
                    if t.text(text) == "auto" {
                        return true; // `auto foo() -> T`
                    }
                }
            }
        }
    }
    false
}

/// Tier 2: `unknown-member` and `member-access-op`.
fn collect_member_diags(
    q: &Query,
    path: &str,
    text: &str,
    toks: &[Token],
    fi: Option<usize>,
    data: &FileDiagData,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let db = &q.index().db;
    for i in 1..toks.len().saturating_sub(1) {
        if i & 63 == 0 && q.cancelled() {
            return None;
        }
        let op = toks[i];
        if !matches!(op.kind, K::Dot | K::Arrow) {
            continue;
        }
        let mem = toks[i + 1];
        if mem.kind != K::Ident || mem.keyword != Kw::None {
            continue;
        }
        if !data.has_main_tok(op.start) || !data.has_main_tok(mem.start) {
            continue;
        }
        // Skip designated initializers `{ .x = 1 }` / `{ a, .x = 1 }`.
        if op.kind == K::Dot && matches!(toks[i - 1].kind, K::LBrace | K::Comma) {
            continue;
        }
        // Skip qualified base access `p->Base::x` and trailing return types `-> ns::T`.
        if toks.get(i + 2).is_some_and(|t| t.kind == K::ColonColon) {
            continue;
        }
        if op.kind == K::Arrow && is_trailing_return_type(toks, text, i) {
            continue;
        }
        let member_name = mem.text(text);
        if is_known_macro(db, member_name) {
            continue;
        }
        let scopes = q.scopes_at(fi, op.start);
        let Some(recv) = q.resolve_certain_receiver(path, text, toks, i, &scopes) else {
            continue;
        };
        if op.kind == K::Dot {
            if recv.raw_ptr_depth > 0 {
                if is_record_complete(q, fi, recv.record) {
                    out.push(Diagnostic {
                        code: DiagnosticCode::MemberAccessOp,
                        severity: DiagnosticSeverity::Error,
                        start: op.start,
                        end: op.end(),
                        message: format!(
                            "member reference type '{}*' is a pointer; did you mean to use '->'?",
                            db.qualified_name(recv.record)
                        ),
                    });
                }
            } else if is_record_complete(q, fi, recv.record) && !record_has_member(q, recv.record, member_name) {
                out.push(Diagnostic {
                    code: DiagnosticCode::UnknownMember,
                    severity: DiagnosticSeverity::Error,
                    start: mem.start,
                    end: mem.end(),
                    message: format!("no member named '{}' in '{}'", member_name, db.qualified_name(recv.record)),
                });
            }
        } else {
            // `->`
            if recv.raw_ptr_depth == 1 {
                if is_record_complete(q, fi, recv.record) && !record_has_member(q, recv.record, member_name) {
                    out.push(Diagnostic {
                        code: DiagnosticCode::UnknownMember,
                        severity: DiagnosticSeverity::Error,
                        start: mem.start,
                        end: mem.end(),
                        message: format!("no member named '{}' in '{}'", member_name, db.qualified_name(recv.record)),
                    });
                }
            } else if recv.raw_ptr_depth == 0 {
                if !is_record_complete(q, fi, recv.record) {
                    continue;
                }
                if !recv.has_arrow_op {
                    out.push(Diagnostic {
                        code: DiagnosticCode::MemberAccessOp,
                        severity: DiagnosticSeverity::Error,
                        start: op.start,
                        end: op.end(),
                        message: format!(
                            "member reference type '{}' is not a pointer; did you mean to use '.'?",
                            db.qualified_name(recv.record)
                        ),
                    });
                } else if let Some(target) = recv.arrow_target
                    && is_record_complete(q, fi, target)
                    && !record_has_member(q, target, member_name)
                {
                    out.push(Diagnostic {
                        code: DiagnosticCode::UnknownMember,
                        severity: DiagnosticSeverity::Error,
                        start: mem.start,
                        end: mem.end(),
                        message: format!("no member named '{}' in '{}'", member_name, db.qualified_name(target)),
                    });
                }
            }
        }
    }
    Some(())
}

fn is_known_macro(db: &crate::symbols::SymbolDb, name: &str) -> bool {
    db.lookup(name)
        .iter()
        .any(|&c| db.symbol(c).kind == SymbolKind::Macro && !db.symbol(c).flags.contains(SymbolFlags::DEAD))
}

fn is_special_call_name(name: &str) -> bool {
    matches!(
        name,
        "sizeof"
            | "alignof"
            | "decltype"
            | "typeid"
            | "noexcept"
            | "static_assert"
            | "static_cast"
            | "dynamic_cast"
            | "const_cast"
            | "reinterpret_cast"
            | "new"
            | "delete"
            | "defined"
            | "__has_include"
            | "__has_builtin"
            | "__has_feature"
            | "__declspec"
            | "__attribute__"
            | "__alignof"
            | "__alignof__"
            | "offsetof"
            | "va_start"
            | "va_arg"
            | "va_end"
            | "va_copy"
    )
}

/// Collects all live members named `callee` across `record` and all transitive bases (no name hiding).
/// Returns `None` if any member named `callee` is NOT a `Method`/`Function` (e.g. functor field or nested type).
fn collect_record_callables(q: &Query, record: SymbolId, callee: &str) -> Option<Vec<SymbolId>> {
    let idx = q.index();
    let db = &idx.db;
    let hier = &idx.hier;
    let mut visited: FxHashSet<SymbolId> = FxHashSet::default();
    let mut stack = vec![record];
    let mut overloads = Vec::new();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        for &m in db.children(cur) {
            let ms = db.symbol(m);
            if ms.flags.contains(SymbolFlags::DEAD) || db.name(m) != callee {
                continue;
            }
            if !matches!(ms.kind, SymbolKind::Method | SymbolKind::Function) {
                return None;
            }
            overloads.push(m);
        }
        for &b in hier.bases(cur) {
            if !visited.contains(&b) {
                stack.push(b);
            }
        }
    }
    Some(overloads)
}

/// Checks whether `actual_args` is invalid for EVERY overload in `overloads` (including all
/// redeclarations). Returns `Some(expected_desc)` only when guaranteed wrong, or `None` to suppress.
fn check_overload_arity(q: &Query, path: &str, text: &str, overloads: &[SymbolId], actual_args: usize) -> Option<String> {
    if overloads.is_empty() {
        return None;
    }
    let idx = q.index();
    let db = &idx.db;
    let hier = &idx.hier;

    // Expand every overload with all its redeclarations (`canon` + `hier.defs(canon)`).
    // Group by `(canonical_id, max_args)` so header defaults + `.cpp` defs merge their `[min_req, max_args]`.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut seen_syms: FxHashSet<SymbolId> = FxHashSet::default();

    // First collect all related symbols and validate none are templates/variadics/unparseable.
    let mut by_entity: rustc_hash::FxHashMap<SymbolId, (usize, usize)> = rustc_hash::FxHashMap::default();
    for &orig in overloads {
        let canon = hier.canonical(orig);
        let mut redecls = vec![orig, canon];
        redecls.extend_from_slice(hier.out_of_line_defs(canon));
        for id in redecls {
            if !seen_syms.insert(id) {
                continue;
            }
            let s = db.symbol(id);
            if s.flags.contains(SymbolFlags::DEAD) {
                continue;
            }
            if s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::SPECIALIZATION) {
                return None;
            }
            let (min_req, max_args, is_variadic) = q.parse_callable_arity(path, text, id)?;
            if is_variadic {
                return None;
            }
            let entry = by_entity.entry(canon).or_insert((min_req, max_args));
            entry.0 = entry.0.min(min_req);
            entry.1 = entry.1.max(max_args);
        }
    }

    if by_entity.is_empty() {
        return None;
    }

    // Also merge free-function redeclarations that share the same `max_args`
    // (free functions don't link header decl + `.cpp` def through `hier.defs`).
    let mut by_max: rustc_hash::FxHashMap<usize, usize> = rustc_hash::FxHashMap::default();
    for &(lo, hi) in by_entity.values() {
        let entry = by_max.entry(hi).or_insert(lo);
        *entry = (*entry).min(lo);
    }
    for (hi, lo) in by_max {
        groups.push((lo, hi));
    }

    if groups.iter().any(|&(lo, hi)| actual_args >= lo && actual_args <= hi) {
        return None;
    }

    groups.sort_unstable();
    let expected = if groups.len() == 1 {
        let (lo, hi) = groups[0];
        if lo == hi {
            format!("{lo}")
        } else {
            format!("{lo}..={hi}")
        }
    } else {
        let min_all = groups.iter().map(|g| g.0).min().unwrap_or(0);
        let max_all = groups.iter().map(|g| g.1).max().unwrap_or(0);
        format!("{min_all}..={max_all}")
    };
    Some(expected)
}

/// Splits call argument tokens on top-level commas in proof mode.
/// Tracks `()`, `[]`, `{}` separately from `<>` (which are only considered at
/// top level) and returns `None` if a top-level `<` is still open at a `,`
/// (ambiguous between `f(a < b, c > d)` and `f(T<A, B>(), c)`).
fn count_call_args(toks: &[Token]) -> Option<Vec<&[Token]>> {
    let mut out = Vec::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut angle = 0i32;
    let mut start = 0;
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
            K::Comma if top => {
                if angle > 0 {
                    return None;
                }
                out.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < toks.len() {
        out.push(&toks[start..]);
    }
    Some(out)
}

/// Tier 3: `wrong-arg-count`.
fn collect_call_diags(
    q: &Query,
    path: &str,
    text: &str,
    toks: &[Token],
    fi: Option<usize>,
    data: &FileDiagData,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let idx = q.index();
    let db = &idx.db;
    let mut qual_cache: FxHashMap<(Option<SymbolId>, bool, String), ResolvedQualPrefix> = FxHashMap::default();

    for i in 0..toks.len().saturating_sub(1) {
        if i & 63 == 0 && q.cancelled() {
            return None;
        }
        let tok = toks[i];
        if tok.kind != K::Ident || tok.keyword != Kw::None {
            continue;
        }
        if toks[i + 1].kind != K::LParen {
            continue;
        }
        let Some(close) = matching_fwd(toks, i + 1) else {
            continue;
        };
        if !data.has_main_tok(tok.start) || !data.has_main_tok(toks[i + 1].start) || !data.has_main_tok(toks[close].start) {
            continue;
        }
        // Skip function definitions / member initializer lists / declarations.
        if toks.get(close + 1).is_some_and(|t| matches!(t.kind, K::LBrace | K::Colon)) {
            continue;
        }
        if i > 0 {
            let prev = toks[i - 1];
            // `Type name(...)` or `Vec<T> name(...)` is a declaration/construction, not a call.
            let is_expr_kw = matches!(
                prev.text(text),
                "return" | "co_return" | "co_await" | "co_yield" | "throw" | "case" | "else" | "do"
            );
            if (prev.kind == K::Ident && !is_expr_kw) || prev.kind == K::Gt {
                continue;
            }
        }
        let callee = tok.text(text);
        if is_special_call_name(callee) || is_known_macro(db, callee) {
            continue;
        }
        if !q.in_callable_body(fi, tok.start) {
            continue;
        }
        let scopes = q.scopes_at(fi, tok.start);

        let arg_slice = &toks[i + 2..close];
        if arg_slice.iter().any(|t| t.kind == K::Ellipsis || !data.has_main_tok(t.start)) {
            continue;
        }
        if data.has_skipped_overlap(toks[i + 1].end(), toks[close].start)
            || has_pp_directive_between(text, toks[i + 1].end(), toks[close].start)
        {
            continue;
        }
        let Some(args) = count_call_args(arg_slice) else {
            continue;
        };
        let actual_args = if arg_slice.is_empty() { 0 } else { args.len() };

        let overloads: Vec<SymbolId> = if i >= 1 && matches!(toks[i - 1].kind, K::Dot | K::Arrow) {
            // Form 1: Member call `obj.fn(...)` / `ptr->fn(...)`.
            let op_idx = i - 1;
            if !data.has_main_tok(toks[op_idx].start) {
                continue;
            }
            let Some(recv) = q.resolve_certain_receiver(path, text, toks, op_idx, &scopes) else {
                continue;
            };
            let target = match toks[op_idx].kind {
                K::Dot if recv.raw_ptr_depth == 0 => recv.record,
                K::Arrow if recv.raw_ptr_depth == 1 => recv.record,
                K::Arrow if recv.raw_ptr_depth == 0 => match recv.arrow_target {
                    Some(t) => t,
                    None => continue,
                },
                _ => continue,
            };
            if !is_record_complete(q, fi, target) {
                continue;
            }
            let Some(cands) = collect_record_callables(q, target, callee) else {
                continue;
            };
            cands
        } else if i >= 1 && toks[i - 1].kind == K::ColonColon {
            // Form 2: Explicitly qualified call `Ns::fn(...)` or `::fn(...)`. ADL does NOT apply.
            if data.unresolved_includes > 0 {
                continue;
            }
            let Some(cands) = collect_qualified_callables(q, fi, text, toks, i, callee, &scopes, &mut qual_cache) else {
                continue;
            };
            cands
        } else {
            // Form 3: Unqualified call `fn(...)`.
            if data.unresolved_includes > 0 {
                continue;
            }
            // Skip locals, parameters, fields, and variables (lambdas, std::function, functors).
            if q.has_value_decl_in_scope(text, &toks[..i], callee, &scopes) {
                continue;
            }
            // Skip type names (constructors / functional casts `Foo(1)`).
            if db.lookup(callee).iter().any(|&c| {
                let s = db.symbol(c);
                !s.flags.contains(SymbolFlags::DEAD)
                    && (s.kind.is_record() || matches!(s.kind, SymbolKind::Enum | SymbolKind::TypeAlias))
            }) {
                continue;
            }
            // If inside a class method and `callee` is a member of that class/bases, check it as a member call.
            let enclosing_rec = scopes.iter().copied().find(|&s| db.symbol(s).kind.is_record());
            if let Some(rec) = enclosing_rec
                && record_has_member(q, rec, callee)
            {
                if !is_record_complete(q, fi, rec) {
                    continue;
                }
                let Some(cands) = collect_record_callables(q, rec, callee) else {
                    continue;
                };
                cands
            } else {
                // True unqualified free call: enforce strict ADL guard.
                if q.has_using_namespace_at(path, toks, text, i) {
                    continue;
                }
                if !args.iter().all(|a| q.is_certain_primitive_arg(path, text, &toks[..i], a, &scopes)) {
                    continue;
                }
                let Some(cands) = collect_unqualified_free_callables(q, callee, &scopes) else {
                    continue;
                };
                cands
            }
        };

        if let Some(expected) = check_overload_arity(q, path, text, &overloads, actual_args) {
            out.push(Diagnostic {
                code: DiagnosticCode::WrongArgCount,
                severity: DiagnosticSeverity::Error,
                start: tok.start,
                end: toks[close].end(),
                message: format!(
                    "no matching function for call to '{}': expected {} argument(s), got {}",
                    callee, expected, actual_args
                ),
            });
        }
    }
    Some(())
}

#[derive(Clone)]
enum ResolvedQualPrefix {
    None,
    Record(SymbolId),
    Namespace(String),
}

/// Collects callable candidates for an explicitly qualified call `A::B::callee(...)` or `::callee(...)`.
#[allow(clippy::too_many_arguments)]
fn collect_qualified_callables(
    q: &Query,
    fi: Option<usize>,
    text: &str,
    toks: &[Token],
    callee_idx: usize,
    callee: &str,
    scopes: &[SymbolId],
    qual_cache: &mut FxHashMap<(Option<SymbolId>, bool, String), ResolvedQualPrefix>,
) -> Option<Vec<SymbolId>> {
    let db = &q.index().db;
    let mut segs: Vec<&str> = Vec::new();
    let mut j = callee_idx - 1; // points at `::`
    let mut rooted = false;
    loop {
        if j == 0 {
            rooted = true;
            break;
        }
        let prev = toks[j - 1];
        if prev.kind == K::Ident && prev.keyword == Kw::None {
            segs.push(prev.text(text));
            if j >= 2 && toks[j - 2].kind == K::ColonColon {
                j -= 2;
                continue;
            }
            break;
        } else if matches!(prev.kind, K::Gt | K::RParen) {
            // Template qualifier `Foo<T>::bar(...)` or `decltype(...)::bar(...)` — bail out.
            return None;
        } else {
            rooted = true;
            break;
        }
    }
    segs.reverse();

    if segs.is_empty() && rooted {
        // Global `::callee(...)`
        let mut out = Vec::new();
        for &c in db.lookup(callee) {
            let s = db.symbol(c);
            if s.flags.contains(SymbolFlags::DEAD) || s.parent.is_some() {
                continue;
            }
            if s.kind != SymbolKind::Function {
                return None;
            }
            out.push(c);
        }
        return Some(out);
    }

    let qual_path = segs.join("::");
    let last_seg = *segs.last()?;
    let scope_key = if rooted {
        None
    } else {
        scopes.iter().copied().find(|&sc| {
            let k = db.symbol(sc).kind;
            k == SymbolKind::Namespace || k.is_record()
        })
    };
    let cache_key = (scope_key, rooted, qual_path.clone());
    let resolved = if let Some(hit) = qual_cache.get(&cache_key) {
        hit.clone()
    } else {
        // Try resolving relative to enclosing scopes first (unless rooted with `::`).
        let mut prefixes: Vec<String> = Vec::new();
        if !rooted {
            for &sc in scopes {
                let s = db.symbol(sc);
                if matches!(s.kind, SymbolKind::Namespace) || s.kind.is_record() {
                    prefixes.push(db.qualified_name(sc));
                }
            }
        }
        prefixes.push(String::new());

        let cands = db.lookup(last_seg);
        let mut res = ResolvedQualPrefix::None;
        for prefix in prefixes {
            let want = if prefix.is_empty() { qual_path.clone() } else { format!("{prefix}::{qual_path}") };
            let mut saw_ns = false;
            let mut saw_other = false;
            let mut matched_recs: Vec<SymbolId> = Vec::new();
            for &c in cands {
                let s = db.symbol(c);
                if s.flags.contains(SymbolFlags::DEAD) {
                    continue;
                }
                if s.kind == SymbolKind::Namespace {
                    if saw_ns {
                        continue;
                    }
                    if db.qualified_name(c) == want {
                        saw_ns = true;
                    }
                } else if s.kind.is_record() {
                    if !s.flags.contains(SymbolFlags::DEFINITION) {
                        continue;
                    }
                    if db.qualified_name(c) == want {
                        matched_recs.push(c);
                    }
                } else if matches!(s.kind, SymbolKind::TypeAlias | SymbolKind::Enum) {
                    if db.qualified_name(c) == want {
                        saw_other = true;
                        break;
                    }
                }
            }
            if saw_other {
                res = ResolvedQualPrefix::None;
                break;
            }
            if !matched_recs.is_empty() {
                res = if !saw_ns && matched_recs.len() == 1 && is_record_complete(q, fi, matched_recs[0]) {
                    ResolvedQualPrefix::Record(matched_recs[0])
                } else {
                    ResolvedQualPrefix::None
                };
                break;
            }
            if saw_ns {
                res = ResolvedQualPrefix::Namespace(want);
                break;
            }
        }
        qual_cache.insert(cache_key, res.clone());
        res
    };

    match resolved {
        ResolvedQualPrefix::None => None,
        ResolvedQualPrefix::Record(rec) => collect_record_callables(q, rec, callee),
        ResolvedQualPrefix::Namespace(target_ns) => {
            let mut out = Vec::new();
            for &c in db.lookup(callee) {
                let s = db.symbol(c);
                if s.flags.contains(SymbolFlags::DEAD) {
                    continue;
                }
                if !target_ns.is_empty() && s.parent.is_none() {
                    continue;
                }
                let parent_q = s.parent.map(|p| db.qualified_name(p)).unwrap_or_default();
                if parent_q != target_ns {
                    continue;
                }
                if !matches!(s.kind, SymbolKind::Function | SymbolKind::Method) {
                    return None;
                }
                out.push(c);
            }
            Some(out)
        }
    }
}

/// Collects unqualified free-function candidates named `callee` in enclosing namespaces (innermost first) or global scope.
fn collect_unqualified_free_callables(q: &Query, callee: &str, scopes: &[SymbolId]) -> Option<Vec<SymbolId>> {
    let db = &q.index().db;
    let mut ns_scopes: Vec<String> = scopes
        .iter()
        .copied()
        .filter(|&sc| db.symbol(sc).kind == SymbolKind::Namespace)
        .map(|sc| db.qualified_name(sc))
        .collect();
    ns_scopes.push(String::new());

    for target_ns in ns_scopes {
        let mut out = Vec::new();
        for &c in db.lookup(callee) {
            let s = db.symbol(c);
            if s.flags.contains(SymbolFlags::DEAD) {
                continue;
            }
            let parent_q = s.parent.map(|p| db.qualified_name(p)).unwrap_or_default();
            if parent_q != target_ns {
                continue;
            }
            if s.kind != SymbolKind::Function {
                return None;
            }
            out.push(c);
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

/// Returns true if `record` or any transitive base declares `name`, or if `name` matches
/// the injected-class-name of `record` or any transitive base.
fn record_has_qualified_member(q: &Query, record: SymbolId, name: &str) -> bool {
    if record_has_member(q, record, name) {
        return true;
    }
    let idx = q.index();
    let db = &idx.db;
    if db.name(record) == name {
        return true;
    }
    let mut bases = Vec::new();
    idx.hier.all_bases(record, &mut bases);
    bases.into_iter().any(|b| db.name(b) == name)
}

/// Returns true if any enclosing record in `scopes` has an unresolved base or inherits a nested
/// type/alias/enum named `first_seg` from a transitive base (which would shadow an outer/global `::first_seg`).
fn enclosing_record_inherits_name(q: &Query, scopes: &[SymbolId], first_seg: &str) -> bool {
    let idx = q.index();
    let db = &idx.db;
    let hier = &idx.hier;
    let mut bases = Vec::new();
    for &sc in scopes {
        if !db.symbol(sc).kind.is_record() {
            continue;
        }
        if db.children(sc).iter().any(|&c| !db.symbol(c).flags.contains(SymbolFlags::DEAD) && db.name(c) == first_seg) {
            return false;
        }
        if hier.has_unresolved_base(sc) {
            return true;
        }
        bases.clear();
        hier.all_bases(sc, &mut bases);
        for &b in &bases {
            if hier.has_unresolved_base(b) {
                return true;
            }
            if db.children(b).iter().any(|&c| {
                let cs = db.symbol(c);
                !cs.flags.contains(SymbolFlags::DEAD)
                    && db.name(c) == first_seg
                    && (cs.kind.is_record() || matches!(cs.kind, SymbolKind::TypeAlias | SymbolKind::Enum))
            }) {
                return true;
            }
        }
    }
    false
}

/// Tier 4a: qualified `Cls::Member` where `Cls` resolves uniquely to a complete, reachable record.
fn collect_qualified_unresolved_diags(
    q: &Query,
    text: &str,
    toks: &[Token],
    fi: Option<usize>,
    data: &FileDiagData,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let db = &q.index().db;
    let mut qual_rec_cache: FxHashMap<(Option<SymbolId>, bool, String), Option<SymbolId>> = FxHashMap::default();
    for i in 1..toks.len().saturating_sub(1) {
        if i & 63 == 0 && q.cancelled() {
            return None;
        }
        if toks[i].kind != K::ColonColon {
            continue;
        }
        let mem = toks[i + 1];
        if mem.kind != K::Ident || mem.keyword != Kw::None {
            continue;
        }
        if !data.has_main_tok(toks[i].start) || !data.has_main_tok(mem.start) {
            continue;
        }
        let member_name = mem.text(text);
        if is_known_macro(db, member_name) {
            continue;
        }
        if !q.in_callable_body(fi, toks[i].start) || !q.in_callable_body(fi, mem.start) || q.in_template_scope(fi, mem.start) {
            continue;
        }
        let Some(enclosing_fn) = q.enclosing_callable(fi, mem.start) else {
            continue;
        };

        // Collect `A::B::Cls` qualifier segments before `toks[i]`.
        let mut segs: Vec<&str> = Vec::new();
        let mut j = i;
        let mut rooted = false;
        let mut bad_qual = false;
        loop {
            if j == 0 {
                rooted = true;
                break;
            }
            let prev = toks[j - 1];
            if prev.kind == K::Ident && prev.keyword == Kw::None {
                if !data.has_main_tok(prev.start) {
                    bad_qual = true;
                    break;
                }
                segs.push(prev.text(text));
                if j >= 2 && toks[j - 2].kind == K::ColonColon {
                    j -= 2;
                    continue;
                }
                break;
            } else if matches!(prev.kind, K::Gt | K::RParen) {
                bad_qual = true;
                break;
            } else {
                rooted = true;
                break;
            }
        }
        if bad_qual || segs.is_empty() {
            continue;
        }
        segs.reverse();

        let fn_start = db.symbol(enclosing_fn).extent_start;
        let fn_prefix = &toks[toks.partition_point(|t| t.start < fn_start)..i];
        if !rooted && segs.len() == 1 && has_local_record_def(fn_prefix, text, segs[0]) {
            continue;
        }

        let scopes = q.scopes_at(fi, toks[i].start);
        if scopes.iter().any(|&sc| db.is_function_local(sc)) {
            continue;
        }
        if !rooted && enclosing_record_inherits_name(q, &scopes, segs[0]) {
            continue;
        }

        let qual_path = segs.join("::");
        let last_seg = *segs.last().unwrap();
        let scope_key = if rooted {
            None
        } else {
            scopes.iter().copied().find(|&sc| {
                let k = db.symbol(sc).kind;
                k == SymbolKind::Namespace || k.is_record()
            })
        };
        let cache_key = (scope_key, rooted, qual_path.clone());
        let resolved_rec = if let Some(&hit) = qual_rec_cache.get(&cache_key) {
            hit
        } else {
            let cands = db.lookup(last_seg);
            // Fast path: if no live record DEFINITION named `last_seg` exists at all (e.g. `std`, `UE`),
            // never compute qualified names for `Namespace` symbols.
            let has_any_rec_def = cands.iter().any(|&c| {
                let s = db.symbol(c);
                s.kind.is_record() && s.flags.contains(SymbolFlags::DEFINITION) && !s.flags.contains(SymbolFlags::DEAD)
            });
            let res = if !has_any_rec_def {
                None
            } else {
                let mut prefixes: Vec<String> = Vec::new();
                if !rooted {
                    for &sc in &scopes {
                        let s = db.symbol(sc);
                        if s.kind == SymbolKind::Namespace || s.kind.is_record() {
                            prefixes.push(db.qualified_name(sc));
                        }
                    }
                }
                prefixes.push(String::new());

                let mut matched_recs: Vec<SymbolId> = Vec::new();
                let mut saw_non_record = false;
                for prefix in prefixes {
                    let want = if prefix.is_empty() { qual_path.clone() } else { format!("{prefix}::{qual_path}") };
                    let mut found_any = false;
                    for &c in cands {
                        let s = db.symbol(c);
                        if s.flags.contains(SymbolFlags::DEAD) {
                            continue;
                        }
                        if s.kind.is_record() {
                            if !s.flags.contains(SymbolFlags::DEFINITION) {
                                continue;
                            }
                            if db.qualified_name(c) == want {
                                found_any = true;
                                matched_recs.push(c);
                            }
                        } else if matches!(s.kind, SymbolKind::Namespace | SymbolKind::TypeAlias | SymbolKind::Enum) {
                            if db.qualified_name(c) == want {
                                saw_non_record = true;
                                break;
                            }
                        }
                    }
                    if saw_non_record || found_any {
                        break;
                    }
                }
                if !saw_non_record && matched_recs.len() == 1 && is_record_complete(q, fi, matched_recs[0]) {
                    Some(matched_recs[0])
                } else {
                    None
                }
            };
            qual_rec_cache.insert(cache_key, res);
            res
        };
        let Some(rec) = resolved_rec else {
            continue;
        };
        if has_local_record_def(fn_prefix, text, db.name(rec)) {
            continue;
        }
        if !record_has_qualified_member(q, rec, member_name) {
            out.push(Diagnostic {
                code: DiagnosticCode::UnresolvedIdent,
                severity: DiagnosticSeverity::Error,
                start: mem.start,
                end: mem.end(),
                message: format!("no member named '{}' in '{}'", member_name, db.qualified_name(rec)),
            });
        }
    }
    Some(())
}

/// Locates `(param_open, param_close, body_open, body_close)` token indices for a callable definition.
fn find_callable_body(toks: &[Token], text: &str, s: &crate::symbols::Symbol) -> Option<(usize, usize, usize, usize)> {
    let end_idx = toks.partition_point(|t| t.start < s.extent_end);
    if end_idx == 0 || toks[end_idx - 1].kind != K::RBrace {
        return None;
    }
    let body_close = end_idx - 1;
    let body_open = matching_back(toks, body_close)?;
    // Skip function-try-blocks (`void f() try { ... } catch (...) { ... }`).
    if body_open > 0 && toks[body_open - 1].kind == K::RParen {
        if let Some(open_p) = matching_back(toks, body_open - 1)
            && open_p > 0
            && toks[open_p - 1].kind == K::Ident
            && toks[open_p - 1].text(text) == "catch"
        {
            return None;
        }
    }
    let name_idx = toks.partition_point(|t| t.start < s.name_offset);
    if name_idx >= body_open {
        return None;
    }
    let mut scan = name_idx;
    if toks[scan].keyword == Kw::Operator {
        scan += 1;
        if scan < body_open {
            if toks[scan].kind == K::LParen && toks.get(scan + 1).is_some_and(|t| t.kind == K::RParen) {
                scan += 2;
            } else if toks[scan].kind == K::LBracket && toks.get(scan + 1).is_some_and(|t| t.kind == K::RBracket) {
                scan += 2;
            } else {
                while scan < body_open && toks[scan].kind != K::LParen {
                    scan += 1;
                }
            }
        }
    }
    let mut param_open = None;
    while scan < body_open {
        if toks[scan].kind == K::LParen {
            param_open = Some(scan);
            break;
        }
        scan += 1;
    }
    let param_open = param_open?;
    let param_close = matching_fwd(toks, param_open)?;
    if param_close >= body_open {
        return None;
    }
    Some((param_open, param_close, body_open, body_close))
}

fn record_has_reflection_macro(q: &Query, rec: SymbolId) -> bool {
    let db = &q.index().db;
    let s = db.symbol(rec);
    let path = db.files.path(s.file);
    let Some(t) = q.texts.text(path) else { return false };
    let Some(slice) = t.as_str().get(s.extent_start as usize..s.extent_end as usize) else { return false };
    slice.contains("GENERATED_BODY")
        || slice.contains("GENERATED_UCLASS_BODY")
        || slice.contains("GENERATED_USTRUCT_BODY")
        || slice.contains("GENERATED_IINTERFACE_BODY")
        || slice.contains("Q_OBJECT")
        || slice.contains("Q_GADGET")
}

/// True if `ident` is a C/C++ keyword, contextual keyword, reserved implementation identifier,
/// compiler intrinsic, or standard C/C++ builtin name that Tier 4b must always skip.
fn is_ignored_ident_4b(ident: &str) -> bool {
    let b = ident.as_bytes();
    if b.is_empty() {
        return true;
    }
    if ident.starts_with("__") {
        return true;
    }
    if b[0] == b'_' && b.get(1).is_some_and(|c| c.is_ascii_uppercase()) {
        return true;
    }
    if ident.starts_with("_mm_") || ident.starts_with("_mm256_") || ident.starts_with("_mm512_") {
        return true;
    }
    matches!(
        ident,
        "override"
            | "final"
            | "import"
            | "module"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "true"
            | "false"
            | "nullptr"
            | "this"
            | "and"
            | "or"
            | "not"
            | "bitand"
            | "bitor"
            | "xor"
            | "compl"
            | "not_eq"
            | "and_eq"
            | "or_eq"
            | "xor_eq"
            | "asm"
            | "typeof"
            | "va_list"
            | "va_start"
            | "va_end"
            | "va_arg"
            | "va_copy"
            | "size_t"
            | "ssize_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
            | "nullptr_t"
            | "max_align_t"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
            | "FILE"
            | "NULL"
            | "EOF"
            | "stdin"
            | "stdout"
            | "stderr"
            | "errno"
            | "offsetof"
            | "assert"
            | "NDEBUG"
    )
}

/// Extracts parameter names from a parenthesized parameter list `toks[open + 1..close]`.
fn collect_param_names<'a>(toks: &[Token], text: &'a str, open: usize, close: usize, out: &mut FxHashSet<&'a str>) {
    if open + 1 >= close {
        return;
    }
    let slice = &toks[open + 1..close];
    let mut start = 0usize;
    let (mut paren, mut bracket, mut brace, mut angle) = (0i32, 0i32, 0i32, 0i32);
    for (idx, t) in slice.iter().enumerate() {
        let top = paren == 0 && bracket == 0 && brace == 0 && angle == 0;
        match t.kind {
            K::LParen => paren += 1,
            K::RParen => paren = (paren - 1).max(0),
            K::LBracket => bracket += 1,
            K::RBracket => bracket = (bracket - 1).max(0),
            K::LBrace => brace += 1,
            K::RBrace => brace = (brace - 1).max(0),
            K::Lt if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
            K::Gt if paren == 0 && bracket == 0 && brace == 0 => angle = (angle - 1).max(0),
            K::Comma if top => {
                extract_single_param_name(&slice[start..idx], text, out);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < slice.len() {
        extract_single_param_name(&slice[start..], text, out);
    }
}

fn extract_single_param_name<'a>(param: &[Token], text: &'a str, out: &mut FxHashSet<&'a str>) {
    // Trim default value `= ...`.
    let mut end = param.len();
    let (mut p, mut b, mut br, mut a) = (0i32, 0i32, 0i32, 0i32);
    for (idx, t) in param.iter().enumerate() {
        if p == 0 && b == 0 && br == 0 && a == 0 && t.kind == K::Eq {
            end = idx;
            break;
        }
        match t.kind {
            K::LParen => p += 1,
            K::RParen => p = (p - 1).max(0),
            K::LBracket => b += 1,
            K::RBracket => b = (b - 1).max(0),
            K::LBrace => br += 1,
            K::RBrace => br = (br - 1).max(0),
            K::Lt if p == 0 && b == 0 && br == 0 => a += 1,
            K::Gt if p == 0 && b == 0 && br == 0 => a = (a - 1).max(0),
            _ => {}
        }
    }
    let param = &param[..end];
    if param.len() < 2 {
        return;
    }
    // Function-pointer parameter `Ret (*name)(...)`, `Ret (CALLCONV *name)(...)`, or `Ret (&name)[N]`.
    for idx in 0..param.len().saturating_sub(2) {
        if param[idx].kind == K::LParen
            && let Some(close) = matching_fwd(param, idx)
            && param.get(close + 1).is_some_and(|n| matches!(n.kind, K::LParen | K::LBracket))
            && let Some(star) = (idx + 1..close).rposition(|x| matches!(param[x].kind, K::Star | K::Amp))
        {
            let star_i = idx + 1 + star;
            if let Some(n) = (star_i + 1..close).find(|&x| param[x].kind == K::Ident && param[x].keyword == Kw::None) {
                out.insert(param[n].text(text));
                return;
            }
        }
    }
    // Strip trailing array bounds `[N]`.
    let mut k = param.len();
    while k > 0 && param[k - 1].kind == K::RBracket {
        if let Some(open) = matching_back(param, k - 1) {
            k = open;
        } else {
            break;
        }
    }
    if k >= 2 && param[k - 1].kind == K::Ident && param[k - 1].keyword == Kw::None {
        let prev = param[k - 2];
        if !matches!(prev.kind, K::ColonColon) {
            out.insert(param[k - 1].text(text));
        }
    }
}

/// If `[` at `open_br` looks like a lambda introducer (not `[[...]]` and not an array subscript),
/// returns the token index of its matching `]`.
fn lambda_introducer_close(toks: &[Token], text: &str, open_br: usize, limit: usize) -> Option<usize> {
    if toks.get(open_br)?.kind != K::LBracket {
        return None;
    }
    // Skip C++ attributes `[[...]]`.
    if toks.get(open_br + 1).is_some_and(|t| t.kind == K::LBracket) {
        return None;
    }
    let close_br = matching_fwd(toks, open_br)?;
    if close_br >= limit {
        return None;
    }
    // Exclude array subscript `expr[idx]`: a lambda `[` is NOT preceded by an identifier, `)`, `]`, or `>`.
    if open_br > 0 {
        let prev = toks[open_br - 1];
        if matches!(prev.kind, K::RParen | K::RBracket | K::Gt) {
            return None;
        }
        if prev.kind == K::Ident
            && !matches!(
                prev.text(text),
                "return" | "co_return" | "co_await" | "co_yield" | "throw" | "else" | "do" | "case" | "auto"
            )
        {
            return None;
        }
    }
    Some(close_br)
}

/// Checks if `[` at `open_br` starts a lambda capture list; if so, returns the token index of
/// the lambda body's opening `{` (or `None` if not a lambda).
fn find_lambda_body_open(toks: &[Token], text: &str, open_br: usize, limit: usize) -> Option<usize> {
    let close_br = lambda_introducer_close(toks, text, open_br, limit)?;
    let mut k = close_br + 1;
    // Optional C++20 lambda template parameter list `<...>`.
    if k < limit && toks[k].kind == K::Lt {
        let close_lt = matching_fwd(toks, k)?;
        if close_lt >= limit {
            return None;
        }
        k = close_lt + 1;
    }
    // Optional parameter list `(...)`.
    if k < limit && toks[k].kind == K::LParen {
        let close_p = matching_fwd(toks, k)?;
        if close_p >= limit {
            return None;
        }
        k = close_p + 1;
    }
    // Optional specifiers, attributes, noexcept(...), throw(...), __attribute__((...)), __declspec(...),
    // trailing return type `-> ...`, requires ...
    while k < limit {
        let t = toks[k];
        if t.kind == K::LBrace {
            return Some(k);
        }
        if matches!(t.kind, K::Semi | K::RBrace | K::RParen | K::RBracket | K::Comma) {
            return None;
        }
        if t.kind == K::LParen || t.kind == K::LBracket {
            let c = matching_fwd(toks, k)?;
            if c >= limit {
                return None;
            }
            k = c + 1;
            continue;
        }
        if t.kind == K::Arrow {
            k += 1;
            // Scan trailing return type until `{` at depth 0.
            let (mut p, mut b, mut a) = (0i32, 0i32, 0i32);
            while k < limit {
                let rt = toks[k];
                if p == 0 && b == 0 && a == 0 && rt.kind == K::LBrace {
                    return Some(k);
                }
                if p == 0 && b == 0 && a == 0 && matches!(rt.kind, K::Semi | K::RBrace | K::RParen | K::Comma) {
                    return None;
                }
                match rt.kind {
                    K::LParen => p += 1,
                    K::RParen => p = (p - 1).max(0),
                    K::LBracket => b += 1,
                    K::RBracket => b = (b - 1).max(0),
                    K::Lt => a += 1,
                    K::Gt => a = (a - 1).max(0),
                    _ => {}
                }
                k += 1;
            }
            return None;
        }
        if matches!(t.keyword, Kw::Mutable | Kw::Constexpr | Kw::Consteval | Kw::Static | Kw::Noexcept | Kw::Requires) {
            k += 1;
            continue;
        }
        if t.kind == K::Ident && matches!(t.text(text), "throw" | "__attribute__" | "__declspec") {
            k += 1;
            if k < limit && toks[k].kind == K::LParen {
                let c = matching_fwd(toks, k)?;
                if c >= limit {
                    return None;
                }
                k = c + 1;
            }
            continue;
        }
        return None;
    }
    None
}

/// Collects all locally declared names (parameters, locals, `for`/`if`/`switch`/`catch` vars,
/// structured bindings, lambda captures & params, local types/enums/typedefs/usings) in a function.
fn collect_local_names<'a>(
    db: &crate::symbols::SymbolDb,
    data: &FileDiagData,
    toks: &[Token],
    text: &'a str,
    param_open: usize,
    param_close: usize,
    body_open: usize,
    body_close: usize,
) -> FxHashSet<&'a str> {
    let mut out = FxHashSet::default();
    collect_param_names(toks, text, param_open, param_close, &mut out);

    let mut i = body_open + 1;
    while i < body_close {
        let t = toks[i];

        // 1. Lambda captures, template params, and lambda parameters.
        if t.kind == K::LBracket
            && let Some(_lam_body) = find_lambda_body_open(toks, text, i, body_close)
            && let Some(close_br) = matching_fwd(toks, i)
        {
            // Collect init-captures `[x = expr]`, `[&x = expr]`, `[...x = expr]`, `[x(1)]`, `[x{1}]`.
            let cap = &toks[i + 1..close_br];
            let mut cstart = 0usize;
            let (mut p, mut b, mut br) = (0i32, 0i32, 0i32);
            let process_cap = |item: &[Token], out: &mut FxHashSet<&'a str>| {
                for (ci, ct) in item.iter().enumerate() {
                    if matches!(ct.kind, K::Eq | K::LParen | K::LBrace) {
                        if ci > 0 && item[ci - 1].kind == K::Ident && item[ci - 1].keyword == Kw::None {
                            out.insert(item[ci - 1].text(text));
                        }
                        break;
                    }
                }
            };
            for (ci, ct) in cap.iter().enumerate() {
                let top = p == 0 && b == 0 && br == 0;
                match ct.kind {
                    K::LParen => p += 1,
                    K::RParen => p = (p - 1).max(0),
                    K::LBracket => b += 1,
                    K::RBracket => b = (b - 1).max(0),
                    K::LBrace => br += 1,
                    K::RBrace => br = (br - 1).max(0),
                    K::Comma if top => {
                        process_cap(&cap[cstart..ci], &mut out);
                        cstart = ci + 1;
                    }
                    _ => {}
                }
            }
            if cstart < cap.len() {
                process_cap(&cap[cstart..], &mut out);
            }

            let mut k = close_br + 1;
            if k < body_close && toks[k].kind == K::Lt && let Some(clt) = matching_fwd(toks, k) {
                // Collect generic lambda template param names `<typename T, int N>`.
                for tk in &toks[k + 1..clt] {
                    if tk.kind == K::Ident && tk.keyword == Kw::None {
                        out.insert(tk.text(text));
                    }
                }
                k = clt + 1;
            }
            if k < body_close && toks[k].kind == K::LParen && let Some(cp) = matching_fwd(toks, k) {
                collect_param_names(toks, text, k, cp, &mut out);
            }
            i += 1;
            continue;
        }

        // 2. `catch (Type name)` parameter.
        if t.kind == K::Ident
            && t.text(text) == "catch"
            && toks.get(i + 1).is_some_and(|n| n.kind == K::LParen)
            && let Some(cp) = matching_fwd(toks, i + 1)
        {
            collect_param_names(toks, text, i + 1, cp, &mut out);
            i += 1;
            continue;
        }

        // 3. Local `struct` / `class` / `union` / `enum` definitions.
        if matches!(t.keyword, Kw::Struct | Kw::Class | Kw::Union) {
            let k = i + 1;
            if k < body_close && toks[k].kind == K::Ident && toks[k].keyword == Kw::None {
                out.insert(toks[k].text(text));
            }
        } else if t.keyword == Kw::Enum {
            let mut k = i + 1;
            if k < body_close && matches!(toks[k].keyword, Kw::Class | Kw::Struct) {
                k += 1;
            }
            if k < body_close && toks[k].kind == K::Ident && toks[k].keyword == Kw::None {
                out.insert(toks[k].text(text));
                k += 1;
            }
            while k < body_close && !matches!(toks[k].kind, K::LBrace | K::Semi) {
                k += 1;
            }
            if k < body_close && toks[k].kind == K::LBrace && let Some(cb) = matching_fwd(toks, k) {
                let mut expect_enum = true;
                let (mut p, mut b) = (0i32, 0i32);
                for ek in &toks[k + 1..cb] {
                    if expect_enum && p == 0 && b == 0 && ek.kind == K::Ident && ek.keyword == Kw::None {
                        out.insert(ek.text(text));
                        expect_enum = false;
                    }
                    match ek.kind {
                        K::LParen => p += 1,
                        K::RParen => p = (p - 1).max(0),
                        K::LBracket => b += 1,
                        K::RBracket => b = (b - 1).max(0),
                        K::Comma if p == 0 && b == 0 => expect_enum = true,
                        _ => {}
                    }
                }
            }
        } else if t.keyword == Kw::Typedef {
            // `typedef ... Name;`
            let mut k = i + 1;
            let (mut p, mut b, mut br) = (0i32, 0i32, 0i32);
            while k < body_close {
                if p == 0 && b == 0 && br == 0 && toks[k].kind == K::Semi {
                    break;
                }
                match toks[k].kind {
                    K::LParen => p += 1,
                    K::RParen => p = (p - 1).max(0),
                    K::LBracket => b += 1,
                    K::RBracket => b = (b - 1).max(0),
                    K::LBrace => br += 1,
                    K::RBrace => br = (br - 1).max(0),
                    _ => {}
                }
                k += 1;
            }
            extract_single_param_name(&toks[i + 1..k], text, &mut out);
        } else if t.keyword == Kw::Using {
            // `using Alias = ...;` or `using Ns::Name;`
            if let Some(n) = toks.get(i + 1)
                && n.kind == K::Ident
                && n.keyword == Kw::None
                && toks.get(i + 2).is_some_and(|eq| eq.kind == K::Eq)
            {
                out.insert(n.text(text));
            } else {
                let mut k = i + 1;
                while k < body_close && !matches!(toks[k].kind, K::Semi | K::LBrace) {
                    k += 1;
                }
                if k > i + 1 && toks[k - 1].kind == K::Ident && toks[k - 1].keyword == Kw::None {
                    out.insert(toks[k - 1].text(text));
                }
            }
        }

        // 4. Statement-start variable declarations & structured bindings.
        let prev = toks[i - 1];
        let is_stmt_start = matches!(prev.kind, K::Semi | K::LBrace | K::RBrace | K::Colon)
            || (prev.kind == K::Ident && matches!(prev.text(text), "else" | "do"))
            || (prev.kind == K::LParen
                && i >= 2
                && toks[i - 2].kind == K::Ident
                && matches!(toks[i - 2].text(text), "for" | "if" | "while" | "switch"));
        if is_stmt_start {
            collect_stmt_decl_names(db, data, toks, text, i, body_close, &mut out);
        }

        // 5. Function-like macro invocations `MACRO(...)` can declare variables named in their arguments
        //    (e.g. `DECLARE_VAR(int, foo);`, `MY_FOREACH(int el, arr)`).
        if t.kind == K::Ident
            && t.keyword == Kw::None
            && toks.get(i + 1).is_some_and(|n| n.kind == K::LParen)
            && (!data.has_main_tok(t.start) || is_known_macro(db, t.text(text)))
            && let Some(cp) = matching_fwd(toks, i + 1)
            && cp < body_close
        {
            for arg_t in &toks[i + 2..cp] {
                if arg_t.kind == K::Ident && arg_t.keyword == Kw::None {
                    out.insert(arg_t.text(text));
                }
            }
        }

        i += 1;
    }

    out
}

fn is_decl_spec_tok(t: Token, text: &str) -> bool {
    matches!(
        t.keyword,
        Kw::Const
            | Kw::Constexpr
            | Kw::Consteval
            | Kw::Constinit
            | Kw::Static
            | Kw::Inline
            | Kw::Volatile
            | Kw::Mutable
            | Kw::Extern
            | Kw::Typename
    ) || (t.kind == K::Ident && matches!(t.text(text), "thread_local" | "register"))
}

/// Skips zero or more `[[...]]`, `alignas(...)`, `__declspec(...)`, `__attribute__((...))`,
/// and (when `macro_ctx` is provided) leading macro-invocation prefixes such as
/// `MY_ALIGN(16)` or bare `MY_ALIGN` before a declaration's type/specifiers.
fn skip_decl_attrs(
    toks: &[Token],
    text: &str,
    mut i: usize,
    limit: usize,
    macro_ctx: Option<(&crate::symbols::SymbolDb, &FileDiagData)>,
) -> Option<usize> {
    while i < limit {
        if toks[i].kind == K::LBracket && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
            let c = matching_fwd(toks, i)?;
            if c >= limit {
                return None;
            }
            i = c + 1;
            continue;
        }
        if toks[i].kind == K::Ident
            && matches!(toks[i].text(text), "alignas" | "__declspec" | "__attribute__")
            && toks.get(i + 1).is_some_and(|n| n.kind == K::LParen)
        {
            let c = matching_fwd(toks, i + 1)?;
            if c >= limit {
                return None;
            }
            i = c + 1;
            continue;
        }
        if let Some((db, data)) = macro_ctx
            && toks[i].kind == K::Ident
            && toks[i].keyword == Kw::None
            && (!data.has_main_tok(toks[i].start) || is_known_macro(db, toks[i].text(text)))
        {
            if toks.get(i + 1).is_some_and(|n| n.kind == K::LParen) {
                let c = matching_fwd(toks, i + 1)?;
                if c >= limit {
                    return None;
                }
                if c + 1 < limit
                    && !matches!(toks[c + 1].kind, K::Semi | K::Comma | K::Eq | K::RParen | K::RBrace | K::RBracket)
                {
                    i = c + 1;
                    continue;
                }
            } else if i + 1 < limit {
                let next = toks[i + 1];
                let next_starts_decl = is_decl_spec_tok(next, text)
                    || matches!(next.keyword, Kw::Struct | Kw::Class | Kw::Union | Kw::Enum)
                    || next.kind == K::ColonColon
                    || (next.kind == K::LBracket && toks.get(i + 2).is_some_and(|n| n.kind == K::LBracket))
                    || (next.kind == K::Ident
                        && (BUILTIN_TYPE_WORDS.contains(&next.text(text))
                            || toks.get(i + 2).is_some_and(|n| {
                                matches!(n.kind, K::Ident | K::ColonColon | K::Lt | K::Star | K::Amp | K::AmpAmp)
                            })));
                if next_starts_decl {
                    i += 1;
                    continue;
                }
            }
        }
        break;
    }
    Some(i)
}

const NON_TYPE_STMT_KW: &[&str] = &[
    "return", "delete", "new", "case", "else", "do", "goto", "throw", "co_return", "co_yield", "co_await", "sizeof", "using", "namespace", "typedef",
    "default", "break", "continue", "not", "and", "or", "if", "for", "while", "switch", "try", "catch", "this", "asm", "__asm", "__asm__",
];

const BUILTIN_TYPE_WORDS: &[&str] = &[
    "unsigned", "signed", "long", "short", "int", "char", "double", "float", "bool", "void", "wchar_t", "char8_t", "char16_t", "char32_t",
];

/// Parses a local variable declaration or structured binding starting at `toks[start]` and inserts
/// all declared identifier names into `out`.
fn collect_stmt_decl_names<'a>(
    db: &crate::symbols::SymbolDb,
    data: &FileDiagData,
    toks: &[Token],
    text: &'a str,
    start: usize,
    limit: usize,
    out: &mut FxHashSet<&'a str>,
) {
    let mut i = start;
    while i < limit {
        let Some(after_attr) = skip_decl_attrs(toks, text, i, limit, Some((db, data))) else {
            return;
        };
        if after_attr != i {
            i = after_attr;
            continue;
        }
        if is_decl_spec_tok(toks[i], text) {
            i += 1;
            continue;
        }
        break;
    }
    if i >= limit {
        return;
    }

    if matches!(toks[i].keyword, Kw::Struct | Kw::Class | Kw::Union | Kw::Enum) {
        let tag_kw = toks[i].keyword;
        i += 1;
        if tag_kw == Kw::Enum && i < limit && matches!(toks[i].keyword, Kw::Class | Kw::Struct) {
            i += 1;
        }
        let Some(after_attr) = skip_decl_attrs(toks, text, i, limit, None) else {
            return;
        };
        i = after_attr;
        if i < limit && toks[i].kind == K::ColonColon {
            i += 1;
        }
        if i < limit && toks[i].kind == K::Ident && toks[i].keyword == Kw::None {
            i += 1;
            loop {
                if i < limit && toks[i].kind == K::Lt {
                    let Some(c) = matching_fwd(toks, i) else { return };
                    if c >= limit {
                        return;
                    }
                    i = c + 1;
                }
                if i + 1 < limit && toks[i].kind == K::ColonColon && toks[i + 1].kind == K::Ident {
                    i += 2;
                } else {
                    break;
                }
            }
            if tag_kw != Kw::Enum && i < limit && toks[i].keyword == Kw::Final {
                i += 1;
            }
        }
        // Skip optional `: base-clause` / `: underlying-type` and `{ ... }` body before declarators.
        let mut k = i;
        if k < limit && toks[k].kind == K::Colon {
            k += 1;
            let (mut p, mut b, mut a) = (0i32, 0i32, 0i32);
            while k < limit {
                if p == 0 && b == 0 && a == 0 && matches!(toks[k].kind, K::LBrace | K::Semi | K::Eq) {
                    break;
                }
                match toks[k].kind {
                    K::LParen => p += 1,
                    K::RParen => p = (p - 1).max(0),
                    K::LBracket => b += 1,
                    K::RBracket => b = (b - 1).max(0),
                    K::Lt => a += 1,
                    K::Gt => a = (a - 1).max(0),
                    _ => {}
                }
                k += 1;
            }
        }
        if k < limit && toks[k].kind == K::LBrace {
            let Some(close) = matching_fwd(toks, k) else { return };
            if close >= limit {
                return;
            }
            i = close + 1;
        }
    } else {
        if toks[i].kind == K::ColonColon {
            i += 1;
        }
        if i >= limit || toks[i].kind != K::Ident {
            return;
        }
        let first = toks[i].text(text);
        if NON_TYPE_STMT_KW.contains(&first) {
            return;
        }
        if matches!(first, "decltype" | "typeof" | "__typeof" | "__typeof__") {
            if toks.get(i + 1).is_some_and(|t| t.kind == K::LParen)
                && let Some(c) = matching_fwd(toks, i + 1)
            {
                i = c + 1;
            } else {
                return;
            }
        } else if BUILTIN_TYPE_WORDS.contains(&first) {
            i += 1;
            while i < limit && (toks[i].kind == K::Ident && BUILTIN_TYPE_WORDS.contains(&toks[i].text(text)) || matches!(toks[i].keyword, Kw::Const | Kw::Volatile)) {
                i += 1;
            }
        } else {
            i += 1;
            loop {
                if i < limit && toks[i].kind == K::Lt {
                    let Some(c) = matching_fwd(toks, i) else { return };
                    if c >= limit
                        || toks[i..c].iter().any(|t| matches!(t.kind, K::Semi | K::LBrace | K::EqEq | K::NotEq | K::Le | K::Question))
                    {
                        return;
                    }
                    i = c + 1;
                }
                if i + 1 < limit && toks[i].kind == K::ColonColon && toks[i + 1].kind == K::Ident {
                    i += 2;
                } else {
                    break;
                }
            }
        }

        // Structured binding: `auto [a, b, ...] = ...` or `const auto& [a, b] : range`.
        if first == "auto" {
            let mut j = i;
            while j < limit && (matches!(toks[j].kind, K::Star | K::Amp | K::AmpAmp) || matches!(toks[j].keyword, Kw::Const | Kw::Volatile)) {
                j += 1;
            }
            if j < limit && toks[j].kind == K::LBracket && let Some(cb) = matching_fwd(toks, j) {
                for bt in &toks[j + 1..cb] {
                    if bt.kind == K::Ident && bt.keyword == Kw::None {
                        out.insert(bt.text(text));
                    }
                }
                return;
            }
        }
    }

    // Comma-separated declarators: `[*|&|&&|const]* name [= init | (args) | {init} | [N] | : bits]`.
    while i < limit {
        while i < limit {
            if let Some(after_attr) = skip_decl_attrs(toks, text, i, limit, None)
                && after_attr != i
            {
                i = after_attr;
                continue;
            }
            if matches!(toks[i].kind, K::Star | K::Amp | K::AmpAmp | K::Ellipsis)
                || matches!(toks[i].keyword, Kw::Const | Kw::Volatile)
                || (toks[i].kind == K::Ident && matches!(toks[i].text(text), "restrict" | "__restrict" | "__restrict__"))
            {
                i += 1;
                continue;
            }
            break;
        }
        if i >= limit {
            break;
        }
        // Function pointer declarator `(*name)(...)`.
        if toks[i].kind == K::LParen && toks.get(i + 1).is_some_and(|t| matches!(t.kind, K::Star | K::Amp)) {
            let mut k = i + 2;
            while k < limit && (matches!(toks[k].kind, K::Star | K::Amp) || matches!(toks[k].keyword, Kw::Const | Kw::Volatile)) {
                k += 1;
            }
            if k < limit && toks[k].kind == K::Ident && toks[k].keyword == Kw::None {
                out.insert(toks[k].text(text));
            }
            let Some(cp) = matching_fwd(toks, i) else { break };
            i = cp + 1;
        } else if toks[i].kind == K::Ident && toks[i].keyword == Kw::None {
            let name_tok = toks[i];
            let next_ok = toks.get(i + 1).is_some_and(|n| {
                matches!(
                    n.kind,
                    K::Semi | K::Comma | K::Eq | K::LParen | K::LBrace | K::LBracket | K::Colon | K::RParen
                )
            });
            if !next_ok {
                break;
            }
            out.insert(name_tok.text(text));
            i += 1;
        } else {
            break;
        }

        // Advance to next top-level `,` or terminate at `;` / `)` / `}` / `:`.
        let (mut p, mut b, mut br) = (0i32, 0i32, 0i32);
        let mut saw_comma = false;
        while i < limit {
            let top = p == 0 && b == 0 && br == 0;
            if top {
                if toks[i].kind == K::Comma {
                    i += 1;
                    saw_comma = true;
                    break;
                }
                if matches!(toks[i].kind, K::Semi | K::RParen | K::RBrace | K::Colon) {
                    break;
                }
            }
            match toks[i].kind {
                K::LParen => p += 1,
                K::RParen => p = (p - 1).max(0),
                K::LBracket => b += 1,
                K::RBracket => b = (b - 1).max(0),
                K::LBrace => br += 1,
                K::RBrace => br = (br - 1).max(0),
                _ => {}
            }
            i += 1;
        }
        if !saw_comma {
            break;
        }
    }
}

/// Tier 4b: narrow unqualified "name exists nowhere" inside non-template function/method bodies.
/// Requires `data.unresolved_includes == 0` and all included headers indexed (non-system).
fn collect_unqualified_unresolved_diags(
    q: &Query,
    text: &str,
    toks: &[Token],
    fi: Option<usize>,
    data: &FileDiagData,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let Some(fi) = fi else { return Some(()) };
    let idx = q.index();
    let Some(entered_file_indices) = idx.entered_header_indices(fi, &data.entered_headers) else {
        return Some(());
    };
    let db = &idx.db;

    for (n, fn_id) in idx.file_symbols(fi).enumerate() {
        if n & 31 == 0 && q.cancelled() {
            return None;
        }
        let s = db.symbol(fn_id);
        if !s.kind.is_callable()
            || !s.flags.contains(SymbolFlags::DEFINITION)
            || s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::SPECIALIZATION)
            || db.is_function_local(fn_id)
        {
            continue;
        }
        if q.in_template_scope(Some(fi), s.name_offset) {
            continue;
        }
        let Some((param_open, param_close, body_open, body_close)) = find_callable_body(toks, text, s) else {
            continue;
        };
        let scopes = q.scopes_at(Some(fi), toks[body_open].start);
        let enclosing_rec = scopes.iter().copied().find(|&sc| db.symbol(sc).kind.is_record());
        if let Some(rec) = enclosing_rec
            && !is_record_complete(q, Some(fi), rec)
        {
            continue;
        }

        let local_names = collect_local_names(db, data, toks, text, param_open, param_close, body_open, body_close);

        let mut i = body_open + 1;
        while i < body_close {
            if i & 127 == 0 && q.cancelled() {
                return None;
            }
            let t = toks[i];

            // Skip local struct/class/union definitions (their methods have their own parameters/locals).
            if let Some(rec_close) = skip_local_record_if_present(toks, text, i, body_close) {
                i = rec_close + 1;
                continue;
            }

            // Skip `[[...]]` C++ attributes.
            if t.kind == K::LBracket
                && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket)
                && let Some(close) = matching_fwd(toks, i)
            {
                i = close + 1;
                continue;
            }

            if t.kind == K::Ident {
                let name = t.text(text);
                // Skip `__asm { ... }` / `asm(...)` / `__asm__(...)` blocks.
                if matches!(name, "asm" | "__asm" | "__asm__") {
                    let mut k = i + 1;
                    while k < body_close
                        && (matches!(toks[k].keyword, Kw::Volatile | Kw::Inline)
                            || (toks[k].kind == K::Ident && matches!(toks[k].text(text), "__volatile__" | "goto")))
                    {
                        k += 1;
                    }
                    if k < body_close && matches!(toks[k].kind, K::LParen | K::LBrace) {
                        if let Some(close) = matching_fwd(toks, k) {
                            i = close + 1;
                            continue;
                        }
                    } else {
                        while k < body_close && !toks[k].flags.contains(TokenFlags::BOL) && toks[k].kind != K::Semi {
                            k += 1;
                        }
                        i = k;
                        continue;
                    }
                }

                // Skip `decltype(...)`, `sizeof(...)`, `typeof(...)`, `offsetof(...)`, `alignof(...)`,
                // `__attribute__(...)`, `__declspec(...)`.
                if matches!(
                    name,
                    "decltype"
                        | "sizeof"
                        | "typeof"
                        | "__typeof"
                        | "__typeof__"
                        | "offsetof"
                        | "alignof"
                        | "_Alignof"
                        | "__alignof"
                        | "__alignof__"
                        | "__attribute__"
                        | "__declspec"
                ) && toks.get(i + 1).is_some_and(|n| n.kind == K::LParen)
                    && let Some(close) = matching_fwd(toks, i + 1)
                {
                    i = close + 1;
                    continue;
                }
            }

            if t.kind != K::Ident || t.keyword != Kw::None || !data.has_main_tok(t.start) {
                i += 1;
                continue;
            }

            let prev = toks[i - 1];
            // Skip qualified / member / destructor / directive / elaborated / goto / case names.
            if matches!(prev.kind, K::Dot | K::Arrow | K::ColonColon | K::Tilde | K::Hash)
                || matches!(
                    prev.keyword,
                    Kw::Struct | Kw::Class | Kw::Union | Kw::Enum | Kw::Typename | Kw::Namespace | Kw::Using | Kw::Typedef
                )
                || (prev.kind == K::Ident
                    && matches!(prev.text(text), "goto" | "case" | "sizeof" | "alignof" | "typeof" | "__typeof" | "__typeof__"))
            {
                i += 1;
                continue;
            }

            // Skip user-defined literal suffixes (`"hi"_s`, `'a'_c`, `100_ms`).
            if matches!(prev.kind, K::String | K::Char | K::Number) && prev.end() == t.start {
                i += 1;
                continue;
            }

            // Skip goto labels (`done:`).
            if toks.get(i + 1).is_some_and(|n| n.kind == K::Colon)
                && (matches!(prev.kind, K::LBrace | K::RBrace | K::Semi | K::Colon | K::RParen)
                    || (prev.kind == K::Ident && matches!(prev.text(text), "else" | "do")))
            {
                i += 1;
                continue;
            }

            let ident = t.text(text);
            if is_ignored_ident_4b(ident) || local_names.contains(ident) {
                i += 1;
                continue;
            }

            if let Some(rec) = enclosing_rec {
                if record_has_member(q, rec, ident)
                    || (matches!(ident, "Super" | "ThisClass" | "StaticClass") && record_has_reflection_macro(q, rec))
                {
                    i += 1;
                    continue;
                }
            }

            if db.lookup(ident).iter().any(|&c| !db.symbol(c).flags.contains(SymbolFlags::DEAD)) {
                i += 1;
                continue;
            }

            if idx.ident_in_any_file(&entered_file_indices, ident) {
                i += 1;
                continue;
            }

            out.push(Diagnostic {
                code: DiagnosticCode::UnresolvedIdent,
                severity: DiagnosticSeverity::Error,
                start: t.start,
                end: t.end(),
                message: format!("use of undeclared identifier '{ident}'"),
            });
            i += 1;
        }
    }
    Some(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExplicitReturnKind {
    Void,
    NonVoid,
    Unknown,
}

/// Classifies the explicit return type of callable `s` in proof mode.
fn classify_return_type(
    q: &Query,
    text: &str,
    toks: &[Token],
    s: &crate::symbols::Symbol,
    param_open: usize,
    param_close: usize,
    body_open: usize,
    data: &FileDiagData,
) -> ExplicitReturnKind {
    // Trailing return type (`auto f() -> T`): bail out.
    let mut k = param_close + 1;
    let (mut p, mut b) = (0i32, 0i32);
    while k < body_open {
        if p == 0 && b == 0 && toks[k].kind == K::Arrow {
            return ExplicitReturnKind::Unknown;
        }
        match toks[k].kind {
            K::LParen => p += 1,
            K::RParen => p = (p - 1).max(0),
            K::LBracket => b += 1,
            K::RBracket => b = (b - 1).max(0),
            _ => {}
        }
        k += 1;
    }

    let fn_start_idx = toks.partition_point(|t| t.start < s.extent_start);
    let name_idx = toks.partition_point(|t| t.start < s.name_offset);
    if name_idx <= fn_start_idx || name_idx >= param_open {
        return ExplicitReturnKind::Unknown;
    }
    if !data.has_main_tok(toks[name_idx].start) {
        return ExplicitReturnKind::Unknown;
    }

    // Walk backwards from `name_idx` past any `Qual::` segments (`Foo::bar`, `Ns::Foo<T>::bar`).
    let mut ret_end = name_idx;
    while ret_end >= fn_start_idx + 2 && toks[ret_end - 1].kind == K::ColonColon {
        let mut qpos = ret_end - 2;
        if toks[qpos].kind == K::Gt {
            let Some(lt) = matching_back(toks, qpos) else {
                return ExplicitReturnKind::Unknown;
            };
            if lt <= fn_start_idx {
                return ExplicitReturnKind::Unknown;
            }
            qpos = lt - 1;
        }
        if toks[qpos].kind == K::Ident {
            ret_end = qpos;
        } else {
            break;
        }
    }
    if ret_end > fn_start_idx && toks[ret_end - 1].kind == K::ColonColon {
        ret_end -= 1;
    }

    let raw = &toks[fn_start_idx..ret_end];
    if raw.is_empty() {
        return ExplicitReturnKind::Unknown;
    }
    // Any macro-expanded token in the return type -> bail out.
    if raw.iter().any(|t| !data.has_main_tok(t.start)) {
        return ExplicitReturnKind::Unknown;
    }

    // Strip leading specifiers and attributes (`static`, `inline`, `virtual`, `constexpr`, `[[...]]`, etc.).
    let mut idx = 0usize;
    while idx < raw.len() {
        let t = raw[idx];
        if t.kind == K::LBracket && raw.get(idx + 1).is_some_and(|n| n.kind == K::LBracket) {
            if let Some(c) = matching_fwd(raw, idx) {
                idx = c + 1;
                continue;
            }
            return ExplicitReturnKind::Unknown;
        }
        if t.kind == K::Ident
            && matches!(t.text(text), "__declspec" | "__attribute__")
            && raw.get(idx + 1).is_some_and(|n| n.kind == K::LParen)
        {
            if let Some(c) = matching_fwd(raw, idx + 1) {
                idx = c + 1;
                continue;
            }
            return ExplicitReturnKind::Unknown;
        }
        if matches!(
            t.keyword,
            Kw::Static
                | Kw::Inline
                | Kw::Virtual
                | Kw::Extern
                | Kw::Constexpr
                | Kw::Consteval
                | Kw::Friend
                | Kw::Explicit
                | Kw::Const
                | Kw::Volatile
        ) {
            idx += 1;
            continue;
        }
        break;
    }
    let ty_toks = &raw[idx..];
    if ty_toks.is_empty() {
        return ExplicitReturnKind::Unknown;
    }

    // Bail out on `auto`, `decltype`, `typeof`, function-pointer declarators `(`, or template args `<`.
    if ty_toks.iter().any(|t| {
        matches!(t.kind, K::LParen | K::RParen | K::Lt | K::Gt)
            || (t.kind == K::Ident && matches!(t.text(text), "auto" | "decltype" | "typeof" | "__typeof" | "__typeof__"))
    }) {
        return ExplicitReturnKind::Unknown;
    }

    // Pointer or reference (`T*`, `void*`, `T&`, `T&&`) is always non-void.
    if ty_toks.iter().any(|t| matches!(t.kind, K::Star | K::Amp | K::AmpAmp)) {
        return ExplicitReturnKind::NonVoid;
    }

    // Drop trailing `const` / `volatile`.
    let mut end = ty_toks.len();
    while end > 0 && matches!(ty_toks[end - 1].keyword, Kw::Const | Kw::Volatile) {
        end -= 1;
    }
    let ty_toks = &ty_toks[..end];
    if ty_toks.is_empty() {
        return ExplicitReturnKind::Unknown;
    }

    if ty_toks.len() == 1 && ty_toks[0].kind == K::Ident && ty_toks[0].text(text) == "void" {
        return ExplicitReturnKind::Void;
    }

    // Known built-in non-void scalar types (`int`, `unsigned long`, `bool`, `double`, ...).
    let all_builtin_nonvoid = ty_toks.iter().all(|t| {
        matches!(t.keyword, Kw::Const | Kw::Volatile)
            || (t.kind == K::Ident && BUILTIN_TYPE_WORDS.contains(&t.text(text)) && t.text(text) != "void")
    });
    if all_builtin_nonvoid {
        return ExplicitReturnKind::NonVoid;
    }

    // Resolved record or enum type (never a typedef/using alias that might alias `void`).
    let mut tstart = 0usize;
    if matches!(ty_toks[tstart].keyword, Kw::Struct | Kw::Class | Kw::Union | Kw::Enum) {
        tstart += 1;
    }
    if tstart < ty_toks.len() && ty_toks[tstart].kind == K::ColonColon {
        tstart += 1;
    }
    let name_slice = &ty_toks[tstart..];
    if name_slice.is_empty() {
        return ExplicitReturnKind::Unknown;
    }
    // Expect `Ident (:: Ident)*`.
    let mut valid_path = true;
    for (pi, pt) in name_slice.iter().enumerate() {
        if pi % 2 == 0 {
            if pt.kind != K::Ident || pt.keyword != Kw::None {
                valid_path = false;
                break;
            }
        } else if pt.kind != K::ColonColon {
            valid_path = false;
            break;
        }
    }
    if !valid_path || name_slice.len() % 2 == 0 {
        return ExplicitReturnKind::Unknown;
    }

    let db = &q.index().db;
    let last = name_slice.last().unwrap().text(text);
    let mut saw_record_or_enum = false;
    for &c in db.lookup(last) {
        let cs = db.symbol(c);
        if cs.flags.contains(SymbolFlags::DEAD) {
            continue;
        }
        if cs.kind.is_record() || cs.kind == SymbolKind::Enum {
            saw_record_or_enum = true;
        } else if cs.kind == SymbolKind::TypeAlias || cs.kind == SymbolKind::Macro {
            return ExplicitReturnKind::Unknown;
        }
    }
    if saw_record_or_enum {
        ExplicitReturnKind::NonVoid
    } else {
        ExplicitReturnKind::Unknown
    }
}

/// If `toks[i]` starts a local `struct`/`class`/`union` definition (`struct X { ... }`),
/// returns the token index of its closing `}` so Tier 4b/Tier 5 do not inspect methods inside it.
fn skip_local_record_if_present(toks: &[Token], text: &str, i: usize, limit: usize) -> Option<usize> {
    if !matches!(toks[i].keyword, Kw::Struct | Kw::Class | Kw::Union) {
        return None;
    }
    let mut k = i + 1;
    let mut saw_ident = false;
    let mut saw_colon = false;
    while k < limit {
        if let Some(after_attr) = skip_decl_attrs(toks, text, k, limit, None)
            && after_attr != k
        {
            k = after_attr;
            continue;
        }
        match toks[k].kind {
            K::LBrace => {
                let close = matching_fwd(toks, k)?;
                return (close < limit).then_some(close);
            }
            K::Semi | K::LParen | K::Eq | K::Comma => return None,
            K::Colon => {
                saw_colon = true;
                k += 1;
            }
            K::Ident if !saw_colon && toks[k].keyword != Kw::Final => {
                if saw_ident {
                    // Two identifiers before `{` with no `:` (e.g. `struct Foo s{1};`) -> variable init, not record body.
                    return None;
                }
                saw_ident = true;
                k += 1;
            }
            _ => k += 1,
        }
    }
    None
}

/// Tier 5: narrow return mismatches (`return;` in non-void function; `return <literal>;` in void function).
fn collect_return_mismatch_diags(
    q: &Query,
    text: &str,
    toks: &[Token],
    fi: Option<usize>,
    data: &FileDiagData,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let Some(fi) = fi else { return Some(()) };
    let idx = q.index();
    let db = &idx.db;

    for (n, fn_id) in idx.file_symbols(fi).enumerate() {
        if n & 31 == 0 && q.cancelled() {
            return None;
        }
        let s = db.symbol(fn_id);
        if !s.kind.is_callable()
            || !s.flags.contains(SymbolFlags::DEFINITION)
            || matches!(s.kind, SymbolKind::Constructor | SymbolKind::Destructor)
            || s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::SPECIALIZATION)
            || db.is_function_local(fn_id)
        {
            continue;
        }
        if db.name(fn_id) == "main" || q.in_template_scope(Some(fi), s.name_offset) {
            continue;
        }
        let Some((param_open, param_close, body_open, body_close)) = find_callable_body(toks, text, s) else {
            continue;
        };
        let ret_kind = classify_return_type(q, text, toks, s, param_open, param_close, body_open, data);
        if ret_kind == ExplicitReturnKind::Unknown {
            continue;
        }

        let fn_out_start = out.len();
        let mut i = body_open + 1;
        while i < body_close {
            if i & 127 == 0 && q.cancelled() {
                return None;
            }
            let t = toks[i];

            // CRITICAL: skip lambda bodies completely so lambda `return` statements are never
            // checked against the outer function's return type.
            if t.kind == K::LBracket
                && let Some(close_br) = lambda_introducer_close(toks, text, i, body_close)
            {
                if let Some(lam_open) = find_lambda_body_open(toks, text, i, body_close)
                    && let Some(lam_close) = matching_fwd(toks, lam_open)
                {
                    i = lam_close + 1;
                    continue;
                }
                // If `[...]` followed by `(` (or `<...>(...)`) cannot be classified as a lambda,
                // bail out on the enclosing function rather than checking its `return` against the outer fn.
                let after_cap = if toks.get(close_br + 1).is_some_and(|n| n.kind == K::Lt)
                    && let Some(close_lt) = matching_fwd(toks, close_br + 1)
                {
                    close_lt + 1
                } else {
                    close_br + 1
                };
                if toks.get(after_cap).is_some_and(|n| n.kind == K::LParen) {
                    out.truncate(fn_out_start);
                    break;
                }
            }

            // Skip local struct/class/union definitions (their methods have their own return types).
            if let Some(rec_close) = skip_local_record_if_present(toks, text, i, body_close) {
                i = rec_close + 1;
                continue;
            }

            if t.kind == K::Ident && t.text(text) == "return" && data.has_main_tok(t.start) {
                match ret_kind {
                    ExplicitReturnKind::NonVoid => {
                        if let Some(&semi) = toks.get(i + 1)
                            && semi.kind == K::Semi
                            && data.has_main_tok(semi.start)
                            && !data.has_skipped_overlap(t.start, semi.end())
                            && !has_pp_directive_between(text, t.start, semi.end())
                        {
                            out.push(Diagnostic {
                                code: DiagnosticCode::ReturnMismatch,
                                severity: DiagnosticSeverity::Error,
                                start: t.start,
                                end: semi.end(),
                                message: "non-void function should return a value".into(),
                            });
                        }
                    }
                    ExplicitReturnKind::Void => {
                        // Rule 2: `return <literal>;` (single numeric/string/char/bool/nullptr literal,
                        // or unary +/- numeric literal, followed immediately by `;`).
                        let lit_semi = if let Some(&lit) = toks.get(i + 1)
                            && let Some(&semi) = toks.get(i + 2)
                            && semi.kind == K::Semi
                            && (matches!(lit.kind, K::Number | K::String | K::Char)
                                || (lit.kind == K::Ident && matches!(lit.text(text), "true" | "false" | "nullptr")))
                            && data.has_main_tok(lit.start)
                            && data.has_main_tok(semi.start)
                        {
                            Some(semi)
                        } else if let Some(&sign) = toks.get(i + 1)
                            && matches!(sign.kind, K::Minus | K::Plus)
                            && let Some(&lit) = toks.get(i + 2)
                            && lit.kind == K::Number
                            && let Some(&semi) = toks.get(i + 3)
                            && semi.kind == K::Semi
                            && data.has_main_tok(sign.start)
                            && data.has_main_tok(lit.start)
                            && data.has_main_tok(semi.start)
                        {
                            Some(semi)
                        } else {
                            None
                        };
                        if let Some(semi) = lit_semi
                            && !data.has_skipped_overlap(t.start, semi.end())
                            && !has_pp_directive_between(text, t.start, semi.end())
                        {
                            out.push(Diagnostic {
                                code: DiagnosticCode::ReturnMismatch,
                                severity: DiagnosticSeverity::Error,
                                start: t.start,
                                end: semi.end(),
                                message: "void function should not return a value".into(),
                            });
                        }
                    }
                    ExplicitReturnKind::Unknown => {}
                }
            }
            i += 1;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use crate::pp::vfs::MemFs;
    use crate::pp::{PpConfig, PpOutput, Preprocessor};
    use crate::symbols::SymbolDb;

    fn run_diag_with(
        src: &str,
        files: &[(&str, &str)],
        flags: Option<&crate::workspace::compile_commands::FlagSet>,
        is_exact_tu: bool,
        has_system_includes: bool,
        profile: Profile,
    ) -> FileDiagData {
        let mut fs = MemFs::default();
        for &(p, text) in files {
            fs.add(p, text);
        }
        let mut pp = Preprocessor::new(&fs, PpConfig { follow_includes: true, profile, ..PpConfig::default() });
        if let Some(f) = flags {
            pp.set_flags(f);
        }
        let mut out = PpOutput::default();
        pp.run("/main.cpp", src, &mut out);
        let mut db = SymbolDb::new();
        let file = db.files.intern("/main.cpp");
        let mut pres = ParseOutput::default();
        parse(&out, src, &mut db, file, &mut pres);
        analyze_file(
            &out,
            &pres,
            src,
            FileDiagContext { is_exact_tu, has_system_includes, profile, mode: DiagnosticsMode::All },
        )
    }

    fn run_diag(src: &str, files: &[(&str, &str)], is_exact_tu: bool, profile: Profile) -> FileDiagData {
        run_diag_with(src, files, None, is_exact_tu, false, profile)
    }

    fn codes(d: &FileDiagData) -> Vec<DiagnosticCode> {
        d.diagnostics.iter().map(|x| x.code).collect()
    }

    #[test]
    fn pp_cond_unclosed_and_mismatched() {
        let d = run_diag("#ifdef FOO\nint x;\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpCond]);

        let d = run_diag("#endif\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpCond]);

        let d = run_diag("#else\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpCond]);

        let d = run_diag("#if 0\n#else\n#else\n#endif\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpCond]);
    }

    #[test]
    fn pp_expr_gated_on_profile_unresolved_and_has_builtin() {
        // Real error with known profile and 0 unresolved includes.
        let d = run_diag("#if 1 / 0\n#endif\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpExpr]);

        let d = run_diag("#if 1 +\n#endif\n", &[], true, Profile::Gcc);
        assert_eq!(codes(&d), vec![DiagnosticCode::PpExpr]);

        // Suppressed when profile is None.
        let d = run_diag("#if 1 / 0\n#endif\n", &[], true, Profile::None);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // Suppressed when an include is unresolved.
        let d = run_diag("#include \"missing.h\"\n#if 1 / 0\n#endif\n", &[], false, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // Suppressed when __has_* is involved.
        let d = run_diag("#if __has_feature(cxx_rtti) +\n#endif\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn include_not_found_gating_and_generated_headers() {
        // Fires on exact TU for real missing header.
        let d = run_diag("#include \"does_not_exist.h\"\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::IncludeNotFound]);
        assert!(d.diagnostics[0].message.contains("does_not_exist.h"));

        // Suppressed on non-TU (header with guessed flags).
        let d = run_diag("#include \"does_not_exist.h\"\n", &[], false, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // Suppressed for generated headers.
        let generated = [
            "#include \"Actor.generated.h\"\n",
            "#include \"proto/msg.pb.h\"\n",
            "#include \"com.tlh\"\n",
            "#include \"winrt.g.h\"\n",
            "#include \"table.gen.h\"\n",
            "#include \"moc_widget.cpp\"\n",
            "#include \"ui_mainwindow.h\"\n",
        ];
        for src in generated {
            let d = run_diag(src, &[], true, Profile::Clang);
            assert!(d.diagnostics.is_empty(), "false positive on {src:?}: {:?}", d.diagnostics);
        }
    }

    #[test]
    fn never_publish_user_error() {
        let d = run_diag("#error Can't compile on this platform\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn unterminated_literal_active_only() {
        // Active code: fires.
        let d = run_diag("const char* s = \"hello;\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::UnterminatedLiteral]);

        let d = run_diag("char c = 'a;\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::UnterminatedLiteral]);

        // Inside #if 0: must NOT fire.
        let d = run_diag("#if 0\nconst char* s = \"hello;\nchar c = 'a;\n#endif\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // Inside #error: must NOT fire.
        let d = run_diag("#error Don't do this\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn brackets_balanced_across_conditionals_and_macros() {
        // Conditional opening brace balanced by single closing brace.
        let d = run_diag("#define A 1\n#if A\nvoid f() {\n#else\nvoid g() {\n#endif\n}\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // NS_BEGIN / NS_END macros balance.
        let d = run_diag("#define NS_BEGIN namespace foo {\n#define NS_END }\nNS_BEGIN\nint x;\nNS_END\n", &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);

        // Unclosed `(` inside `{ ... }` reports BracketUnclosed at `(`, not BracketMismatch at `}`.
        let src = "void f() {\n    foo(1, 2\n    return;\n}\n";
        let d = run_diag(src, &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::BracketUnclosed]);
        assert_eq!(&src[d.diagnostics[0].start as usize..d.diagnostics[0].end as usize], "(");

        // Wrong closer with no matching opener deeper on stack reports BracketMismatch at the closer.
        let src2 = "void f() { foo(1, 2]; }\n";
        let d = run_diag(src2, &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::BracketUnclosed, DiagnosticCode::BracketMismatch]);
        assert_eq!(&src2[d.diagnostics[1].start as usize..d.diagnostics[1].end as usize], "]");

        // Stray closing paren.
        let d = run_diag("int x = 1);\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::BracketMismatch]);

        // Unclosed brace at EOF with unresolved == 0.
        let d = run_diag("void f() {\n    int x = 1;\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::BracketUnclosed]);

        // Unclosed brace at EOF with unresolved > 0: suppressed!
        let d = run_diag("#include \"missing.h\"\nvoid f() {\n    int x = 1;\n", &[], false, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn missing_semicolon_rules_and_guards() {
        // Real errors: missing `;` before next declaration keyword on a new line.
        let d = run_diag("struct Foo {\n    int x;\n}\nclass Bar {};\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::MissingSemicolon]);

        let d = run_diag("enum Color {\n    Red\n}\nnamespace N {}\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::MissingSemicolon]);

        // Real error: missing `;` at EOF.
        let d = run_diag("struct Foo {\n    int x;\n}\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::MissingSemicolon]);

        // False-positive guards: NONE of these may fire.
        let valid_cases = [
            "struct Foo { int x; } x;\n",
            "struct Foo { int x; } *p;\n",
            "struct Foo { int x; } a, b;\n",
            "struct Foo { int x; } __attribute__((packed)) x;\n",
            "#define GCC_ALIGN(n)\nstruct Foo { int x; } GCC_ALIGN(16);\n",
            "class Foo;\n",
            "enum class E : int { A };\n",
            "struct Foo { int x; } func() { return {1}; }\n",
            "typedef struct { int x; } MyStruct;\n",
            "void f() {\n    if (true) {\n    }\n}\n",
        ];
        for src in valid_cases {
            let d = run_diag(src, &[], true, Profile::Clang);
            assert!(d.diagnostics.is_empty(), "false positive on {src:?}: {:?}", d.diagnostics);
        }

        // Unclosed struct with inner function must NOT fire missing-semicolon on the inner function's `}`.
        let d = run_diag("struct Foo {\n    void f() {}\n", &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::BracketUnclosed]);
    }

    #[test]
    fn missing_stmt_semicolon_spans_trimmed_line() {
        let src = "void f() {\n    int x = 1\n    return;\n}\n";
        let d = run_diag(src, &[], true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::MissingStmtSemicolon]);
        let diag = &d.diagnostics[0];
        assert_eq!(&src[diag.start as usize..diag.end as usize], "int x = 1");
    }

    #[test]
    fn main_tok_offsets_captured_sorted() {
        let d = run_diag("#define M 42\nint x = M;\n", &[], true, Profile::Clang);
        assert!(!d.main_tok_offsets.is_empty());
        assert!(d.main_tok_offsets.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn angled_include_suppressed_without_system_includes() {
        // Without discovered system include dirs, angled <...> is suppressed,
        // while quoted "..." is still reported on an exact TU.
        let src = "#include <nonexistent_sys_hdr>\n#include \"nonexistent_local.h\"\n";
        let d = run_diag_with(src, &[], None, true, false, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::IncludeNotFound]);
        assert!(d.diagnostics[0].message.contains("nonexistent_local.h"), "{:?}", d.diagnostics);

        // With reliable system include dirs, both are reported on an exact TU.
        let d = run_diag_with(src, &[], None, true, true, Profile::Clang);
        assert_eq!(codes(&d), vec![DiagnosticCode::IncludeNotFound, DiagnosticCode::IncludeNotFound]);
    }

    #[test]
    fn pp_expr_alternative_operators_no_false_positive() {
        let src = "\
#define A 1
#if defined(A) and not defined(B)
int ok1 = 1;
#endif
#if 1 or 0
int ok2 = 2;
#endif
#if (3 bitand 1) not_eq 0 and (compl 0 == -1)
int ok3 = 3;
#endif
";
        let d = run_diag(src, &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn pp_expr_clang_builtins_no_false_positive() {
        let src = "\
#if defined(__clang__) && __is_identifier(_Float16)
typedef float my_f16;
#endif
#if __building_module(std) || __is_target_os(linux) || __is_target_arch(x86_64)
int x = 0;
#endif
";
        let d = run_diag(src, &[], true, Profile::Clang);
        assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    }

    #[test]
    fn missing_force_include_suppresses_unresolved_gated_diags() {
        use crate::workspace::compile_commands::{FlagSet, ForceInclude};

        let flags = FlagSet {
            force_includes: vec![ForceInclude::new("missing_pch.h", "")],
            ..FlagSet::default()
        };
        // Both EOF bracket-unclosed and pp-expr are gated on stats.unresolved == 0.
        let d_brace = run_diag_with("void f() {\n    int x = 1;\n", &[], Some(&flags), true, false, Profile::Clang);
        assert!(d_brace.diagnostics.is_empty(), "{:?}", d_brace.diagnostics);

        let d_expr = run_diag_with("#if 1 / 0\n#endif\n", &[], Some(&flags), true, false, Profile::Clang);
        assert!(d_expr.diagnostics.is_empty(), "{:?}", d_expr.diagnostics);
    }
}
