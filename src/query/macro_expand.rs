//! Inline macro expansion code action (`Expand macro 'FOO' inline`).

use super::{Implementation, Query, Replacement};
use crate::lexer::{TokenKind as K, lex_into};
use crate::pp::{DiskFs, PpConfig, PpOutput, Preprocessor, TOK_SPACE};
use crate::symbols::SymbolKind;

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn ident_span_at(text: &str, off: u32) -> Option<(u32, u32)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = (off as usize).min(bytes.len());
    if pos == bytes.len() || !is_ident_byte(bytes[pos]) {
        if pos > 0 && is_ident_byte(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    if bytes[start].is_ascii_digit() {
        return None;
    }
    Some((start as u32, end as u32))
}

/// True when `id_start` is on a preprocessor directive line (including `\`-continued directive lines).
fn is_in_preprocessor_directive(text: &str, id_start: u32) -> bool {
    let bytes = text.as_bytes();
    let mut ls = text[..id_start as usize].rfind('\n').map_or(0, |i| i + 1);
    // Walk up across trailing backslash line continuations.
    while ls > 0 {
        let prev_end = if ls >= 2 && bytes[ls - 2] == b'\r' { ls - 2 } else { ls - 1 };
        if prev_end > 0 && bytes[prev_end - 1] == b'\\' {
            ls = text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
        } else {
            break;
        }
    }
    let trimmed = text[ls..id_start as usize].trim_start_matches([' ', '\t']);
    trimmed.starts_with('#')
}

/// Compiler-predefined or trivial sentinel macros that should never be expanded inline.
fn is_non_expandable_macro_name(name: &str) -> bool {
    if name.starts_with("__") {
        return true;
    }
    matches!(
        name,
        "_MSC_VER"
            | "_MSC_FULL_VER"
            | "_WIN32"
            | "_WIN64"
            | "_M_X64"
            | "_M_AMD64"
            | "_M_IX86"
            | "_M_ARM64"
            | "_DEBUG"
            | "NDEBUG"
            | "NULL"
            | "TRUE"
            | "FALSE"
    )
}

/// True when the expanded token stream is empty or just an annotation/export/qualifier wrapper
/// (e.g. `__declspec(...)`, `__attribute__(...)`, `[[nodiscard]]`, `__forceinline`).
fn is_non_expandable_expansion(tokens: &[(&str, u8)]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    if tokens.len() == 1 {
        return matches!(
            tokens[0].0,
            "__forceinline"
                | "__inline"
                | "inline"
                | "__restrict"
                | "__cdecl"
                | "__stdcall"
                | "__fastcall"
                | "__vectorcall"
                | "constexpr"
                | "consteval"
                | "constinit"
                | "noexcept"
                | "override"
                | "final"
                | "static"
                | "extern"
                | "const"
                | "volatile"
                | "mutable"
                | "virtual"
                | "explicit"
                | "thread_local"
                | "nullptr"
                | "true"
                | "false"
        );
    }
    // Single `__declspec(...)`, `__attribute__((...))`, `__pragma(...)`, `_Pragma(...)`, or `alignas(...)`.
    if matches!(tokens[0].0, "__declspec" | "__attribute__" | "__pragma" | "_Pragma" | "alignas")
        && tokens.get(1).map(|&(s, _)| s) == Some("(")
    {
        let mut depth = 0i32;
        for (i, &(s, _)) in tokens.iter().enumerate().skip(1) {
            if s == "(" {
                depth += 1;
            } else if s == ")" {
                depth -= 1;
                if depth == 0 {
                    return i + 1 == tokens.len();
                }
            }
        }
    }
    // Single C++11 attribute `[[...]]`.
    if tokens.len() >= 4
        && tokens[0].0 == "["
        && tokens[1].0 == "["
        && tokens[tokens.len() - 2].0 == "]"
        && tokens[tokens.len() - 1].0 == "]"
    {
        let mut depth = 0i32;
        for (i, &(s, _)) in tokens.iter().enumerate() {
            if s == "[" {
                depth += 1;
            } else if s == "]" {
                depth -= 1;
                if depth == 0 {
                    return i + 1 == tokens.len();
                }
            }
        }
    }
    false
}

/// Quick lexical check for `#define <name>` earlier in the current buffer (handles unsaved local macros).
fn has_local_define(text: &str, name: &str, before_off: u32) -> bool {
    let prefix = &text[..before_off as usize];
    for line in prefix.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        let Some(after_hash) = trimmed.strip_prefix('#') else { continue };
        let after_hash = after_hash.trim_start_matches([' ', '\t']);
        let Some(after_def) = after_hash.strip_prefix("define") else { continue };
        if !after_def.starts_with([' ', '\t']) {
            continue;
        }
        let rest = after_def.trim_start_matches([' ', '\t']);
        if let Some(after_name) = rest.strip_prefix(name)
            && after_name.as_bytes().first().is_none_or(|&b| !is_ident_byte(b))
        {
            return true;
        }
    }
    false
}

/// Find the matching `)` for an invocation starting at `lparen_off` using the lexer so strings/comments are respected.
fn matching_rparen_end(text: &str, lparen_off: u32) -> Option<u32> {
    let tail = &text[lparen_off as usize..];
    let mut toks = Vec::new();
    lex_into(tail, &mut toks);
    if toks.first().map(|t| t.kind) != Some(K::LParen) {
        return None;
    }
    let mut depth = 0i32;
    for t in &toks {
        match t.kind {
            K::LParen => depth += 1,
            K::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(lparen_off + t.end());
                }
            }
            _ => {}
        }
    }
    None
}

fn next_non_ws_non_comment(text: &str, mut off: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    while off < bytes.len() {
        match bytes[off] {
            b' ' | b'\t' | b'\r' | b'\n' => off += 1,
            b'/' if off + 1 < bytes.len() && bytes[off + 1] == b'/' => {
                off += 2;
                while off < bytes.len() && bytes[off] != b'\n' {
                    off += 1;
                }
            }
            b'/' if off + 1 < bytes.len() && bytes[off + 1] == b'*' => {
                off += 2;
                while off + 1 < bytes.len() && !(bytes[off] == b'*' && bytes[off + 1] == b'/') {
                    off += 1;
                }
                off = (off + 2).min(bytes.len());
            }
            _ => return Some(off),
        }
    }
    None
}

fn needs_glue_space(prev: &str, next: &str) -> bool {
    let (Some(&a), Some(&b)) = (prev.as_bytes().last(), next.as_bytes().first()) else {
        return false;
    };
    is_ident_byte(a) && is_ident_byte(b)
}

fn line_indent_at(text: &str, off: u32) -> &str {
    let before = &text[..off as usize];
    let ls = before.rfind('\n').map_or(0, |i| i + 1);
    let line = &text[ls..off as usize];
    let n = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    &line[..n]
}

fn push_indent(out: &mut String, base_indent: &str, depth: usize, indent_unit: &str) {
    out.push_str(base_indent);
    for _ in 0..depth {
        out.push_str(indent_unit);
    }
}

/// Format multi-statement / braced macro expansions onto readable indented lines while leaving simple expressions single-line.
fn format_expanded_tokens(tokens: &[(&str, u8)], base_indent: &str) -> String {
    let mut top_semis = 0usize;
    let mut paren_depth = 0usize;
    let mut has_brace = false;
    for &(s, _) in tokens {
        match s {
            "(" => paren_depth += 1,
            ")" => paren_depth = paren_depth.saturating_sub(1),
            "{" => has_brace = true,
            ";" if paren_depth == 0 => top_semis += 1,
            _ => {}
        }
    }
    let multiline = top_semis >= 2 || (has_brace && top_semis >= 1 && tokens.len() > 16);
    if !multiline {
        let mut out = String::new();
        let mut prev: Option<&str> = None;
        for &(s, flags) in tokens {
            if let Some(p) = prev
                && ((flags & TOK_SPACE) != 0 || needs_glue_space(p, s))
            {
                out.push(' ');
            }
            out.push_str(s);
            prev = Some(s);
        }
        return out;
    }

    let indent_unit = if base_indent.contains('\t') { "\t" } else { "    " };
    let mut out = String::new();
    let mut depth = 0usize;
    let mut pdepth = 0usize;
    let mut at_line_start = true;
    let mut prev: Option<&str> = None;

    for (i, &(s, flags)) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).map(|&(ns, _)| ns);
        match s {
            "(" => {
                if !at_line_start && let Some(p) = prev && ((flags & TOK_SPACE) != 0 || needs_glue_space(p, s)) {
                    out.push(' ');
                }
                if at_line_start && depth > 0 {
                    push_indent(&mut out, base_indent, depth, indent_unit);
                }
                out.push('(');
                pdepth += 1;
                at_line_start = false;
                prev = Some(s);
            }
            ")" => {
                pdepth = pdepth.saturating_sub(1);
                if !at_line_start && let Some(p) = prev && (flags & TOK_SPACE) != 0 && p != "(" {
                    out.push(' ');
                }
                out.push(')');
                at_line_start = false;
                prev = Some(s);
            }
            "{" if pdepth == 0 => {
                // Keep very short inline blocks like `{ return "X"; }` on one line.
                let short_inline = tokens[i + 1..]
                    .iter()
                    .take(8)
                    .position(|&(ts, _)| ts == "}")
                    .is_some_and(|pos| !tokens[i + 1..i + 1 + pos].iter().any(|&(ts, _)| ts == "{"));
                if short_inline {
                    if !at_line_start {
                        out.push(' ');
                    } else if depth > 0 {
                        push_indent(&mut out, base_indent, depth, indent_unit);
                    }
                    out.push('{');
                    at_line_start = false;
                    prev = Some(s);
                } else {
                    if !at_line_start {
                        out.push(' ');
                    } else if depth > 0 {
                        push_indent(&mut out, base_indent, depth, indent_unit);
                    }
                    out.push('{');
                    depth += 1;
                    if next.is_some() {
                        out.push('\n');
                        at_line_start = true;
                    } else {
                        at_line_start = false;
                    }
                    prev = Some(s);
                }
            }
            "}" if pdepth == 0 => {
                // Check if this closes a short inline block (still on the same line as `{`).
                if !at_line_start && prev != Some(";") && depth == 0 {
                    out.push_str(" }");
                    prev = Some(s);
                    continue;
                }
                if !at_line_start && let Some(ls) = out.rfind('\n') && out[ls + 1..].contains('{') {
                    // Closing a short inline block like `{ return "X"; }`
                    out.push_str(" }");
                    if next.is_some_and(|n| n != ";" && n != "," && n != ")" && n != "}") {
                        out.push('\n');
                        at_line_start = true;
                    }
                    prev = Some(s);
                    continue;
                }
                depth = depth.saturating_sub(1);
                if !at_line_start {
                    out.push('\n');
                }
                push_indent(&mut out, base_indent, depth, indent_unit);
                out.push('}');
                if next.is_some_and(|n| n != ";" && n != "," && n != ")" && n != "}") {
                    out.push('\n');
                    at_line_start = true;
                } else {
                    at_line_start = false;
                }
                prev = Some(s);
            }
            ";" if pdepth == 0 => {
                out.push(';');
                let in_short_inline = out.rfind('\n').is_some_and(|ls| out[ls + 1..].contains('{'))
                    && next == Some("}");
                if !in_short_inline && next.is_some() {
                    out.push('\n');
                    at_line_start = true;
                } else {
                    at_line_start = false;
                }
                prev = Some(s);
            }
            _ => {
                if at_line_start {
                    if !out.is_empty() {
                        push_indent(&mut out, base_indent, depth, indent_unit);
                    }
                    at_line_start = false;
                } else if let Some(p) = prev
                    && ((flags & TOK_SPACE) != 0 || needs_glue_space(p, s))
                {
                    out.push(' ');
                }
                out.push_str(s);
                prev = Some(s);
            }
        }
    }
    out
}

impl Query<'_> {
    /// Fast preview check for `textDocument/codeAction`: returns the action title if `off` sits on a known macro.
    pub fn expand_macro_preview_at(&self, path: &str, text: &str, off: u32) -> Option<String> {
        let _ = self.idx.file_index(path)?;
        let (id_start, id_end) = ident_span_at(text, off)?;
        if is_in_preprocessor_directive(text, id_start) {
            return None;
        }
        let name = &text[id_start as usize..id_end as usize];
        if is_non_expandable_macro_name(name) {
            return None;
        }
        let known_in_db = self
            .idx
            .db
            .lookup(name)
            .iter()
            .any(|&s| self.idx.db.symbol(s).kind == SymbolKind::Macro);
        if !known_in_db && !has_local_define(text, name, id_start) {
            return None;
        }
        Some(format!("Expand macro '{name}' inline"))
    }

    /// Expand the macro invocation at `off` in `path`/`text` and return a single-span replacement edit.
    pub fn expand_macro_at(&self, path: &str, text: &str, off: u32) -> Option<Implementation> {
        let file = self.idx.file_index(path)?;
        let (id_start, id_end) = ident_span_at(text, off)?;
        if is_in_preprocessor_directive(text, id_start) {
            return None;
        }
        let name = &text[id_start as usize..id_end as usize];
        if is_non_expandable_macro_name(name) {
            return None;
        }

        let mut pp = Preprocessor::new(&DiskFs, PpConfig::default());
        pp.set_shared(self.idx.shared.clone());
        if let Some(flags) = self.idx.files[file]
            .flag_entry
            .and_then(|e| self.idx.cdb.entries.get(e as usize))
            .or_else(|| self.idx.cdb.get(path))
            .map(|e| self.idx.cdb.flags(e))
        {
            pp.set_flags(flags);
        }
        let mut out = PpOutput::default();
        pp.run(path, text, &mut out);

        // Ignore identifiers inside inactive `#if` branches.
        if out.skipped.iter().any(|&(s, e)| id_start >= s && id_start < e) {
            return None;
        }
        // If the identifier survived preprocessing unexpanded, it is not an active macro invocation here.
        if out.tokens.iter().any(|t| !t.from_macro() && t.loc == id_start) {
            return None;
        }

        // Determine invocation span: object-like `[id_start, id_end)` or function-like `[id_start, rparen + 1)`.
        let mut inv_end = id_end;
        if let Some(next_off) = next_non_ws_non_comment(text, id_end as usize)
            && text.as_bytes()[next_off] == b'('
        {
            let lparen_off = next_off as u32;
            let lparen_survived = out
                .tokens
                .iter()
                .any(|t| !t.from_macro() && t.kind == K::LParen && t.loc == lparen_off);
            if !lparen_survived
                && let Some(rparen_end) = matching_rparen_end(text, lparen_off)
            {
                inv_end = rparen_end;
            }
        }

        // Reconstruct expanded text from all macro-generated tokens attributed to `[id_start, inv_end)`.
        let mut tok_texts: Vec<(&str, u8)> = Vec::new();
        for t in &out.tokens {
            if !t.from_macro() || t.loc < id_start || t.loc >= inv_end {
                continue;
            }
            let s = out.text(t, text);
            if !s.is_empty() {
                tok_texts.push((s, t.flags));
            }
        }
        if is_non_expandable_expansion(&tok_texts) {
            return None;
        }
        let expanded = format_expanded_tokens(&tok_texts, line_indent_at(text, id_start));

        // Avoid offering a no-op replacement (e.g. self-referential macro expanding to itself).
        if expanded.trim().is_empty() || expanded == text[id_start as usize..inv_end as usize] {
            return None;
        }

        Some(Implementation {
            title: format!("Expand macro '{name}' inline"),
            inserts: Vec::new(),
            replaces: vec![Replacement {
                file,
                start: id_start,
                end: inv_end,
                text: expanded,
            }],
            focus: None,
        })
    }
}
