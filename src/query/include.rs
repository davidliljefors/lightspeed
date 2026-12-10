//! "Add #include": finds the header that declares a name the file cannot see, and where its directive goes.

use super::{Query, drop_forward_declarations, ident_at, is_forward_decl_kind, is_ident_byte, sig_tokens};
use crate::lexer::TokenKind as K;
use crate::symbols::{SymbolFlags, SymbolId};
use crate::workspace::compile_commands::IncludeKind;

/// Lightweight preview of an `#include` fix before computing its insertion point.
pub struct IncludePreview {
    pub header: String,
    pub spelling: String,
    /// Written with <> rather than quotes.
    pub angle: bool,
}

/// One way to make a name visible: the directive to insert, and where.
pub struct IncludeFix {
    pub header: String,
    pub spelling: String,
    /// Written with <> rather than quotes.
    pub angle: bool,
    pub file: usize,
    pub offset: u32,
    pub text: String,
}

/// Fast byte-level pre-check before lexing the file: returns true only if `offset` touches an identifier or `'~'`.
fn cursor_near_ident(text: &str, offset: u32) -> bool {
    let bytes = text.as_bytes();
    let off = offset as usize;
    let ok = |b: u8| is_ident_byte(b) || b == b'~';
    bytes.get(off).is_some_and(|&b| ok(b)) || off.checked_sub(1).and_then(|i| bytes.get(i)).is_some_and(|&b| ok(b))
}

const MAX_HEADERS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Quote,
    Angle,
}

struct Directive<'a> {
    style: Style,
    name: &'a str,
    /// Byte offsets of the line start, the end of its text, and the start of the next line.
    start: usize,
    end: usize,
    next: usize,
    /// Directly follows another include line (same block).
    group: usize,
}

fn lines(text: &str) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let nl = text[start..].find('\n').map(|i| start + i);
        let end = nl.unwrap_or(text.len());
        out.push((start, end, nl.map_or(text.len(), |n| n + 1)));
        start = nl.map_or(text.len(), |n| n + 1);
    }
    out
}

/// The `#` directive on `line`: its keyword and the text after it.
fn directive(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim().strip_prefix('#')?.trim_start();
    let word = rest.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    Some((word, &rest[word.len()..]))
}

/// The first line at or after `i` that is neither blank nor part of a comment.
fn skip_trivia(text: &str, ls: &[(usize, usize, usize)], mut i: usize) -> usize {
    while i < ls.len() {
        let t = text[ls[i].0..ls[i].1].trim();
        if t.is_empty() || t.starts_with("//") {
            i += 1;
        } else if t.starts_with("/*") {
            let Some(j) = (i..ls.len()).find(|&j| text[ls[j].0..ls[j].1].contains("*/")) else { return ls.len() };
            let line = &text[ls[j].0..ls[j].1];
            if !line[line.rfind("*/").unwrap() + 2..].trim().is_empty() {
                return j;
            }
            i = j + 1;
        } else {
            break;
        }
    }
    i
}

/// The line after a leading file banner (license or description comment) and the blank line that follows it, or 0.
fn banner_end(text: &str, ls: &[(usize, usize, usize)]) -> usize {
    let (mut i, mut block) = (0, false);
    while i < ls.len() {
        let t = text[ls[i].0..ls[i].1].trim();
        if t.starts_with("//") {
            i += 1;
        } else if t.starts_with("/*") {
            let Some(j) = (i..ls.len()).find(|&j| text[ls[j].0..ls[j].1].contains("*/")) else { return 0 };
            let line = &text[ls[j].0..ls[j].1];
            if !line[line.rfind("*/").unwrap() + 2..].trim().is_empty() {
                break;
            }
            block = true;
            i = j + 1;
        } else {
            break;
        }
    }
    if i == 0 {
        return 0;
    }
    let blank_after = ls.get(i).is_none_or(|&(s, e, _)| text[s..e].trim().is_empty());
    let legal = text[..ls.get(i).map_or(text.len(), |l| l.0)].to_ascii_lowercase();
    if !(block || blank_after || legal.contains("copyright") || legal.contains("spdx") || legal.contains("license")) {
        return 0;
    }
    if ls.get(i).is_some_and(|&(s, e, _)| text[s..e].trim().is_empty()) { i + 1 } else { i }
}

/// Line indices of an include guard: `#ifndef X`, `#define X`, and the `#endif` that closes the whole file.
struct Guard {
    ifndef: usize,
    define: usize,
    endif: usize,
}

fn header_guard(text: &str, ls: &[(usize, usize, usize)]) -> Option<Guard> {
    let ifndef = skip_trivia(text, ls, 0);
    let line = |i: usize| ls.get(i).map(|&(s, e, _)| &text[s..e]);
    let (word, rest) = directive(line(ifndef)?)?;
    let name = match word {
        "ifndef" => rest.split_whitespace().next()?,
        "if" => {
            let r = rest.trim().strip_prefix('!')?.trim_start().strip_prefix("defined")?.trim_start();
            let r = r.strip_prefix('(').map_or(r, |x| x.trim_start());
            let end = r.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(r.len());
            (end > 0).then(|| &r[..end])?
        }
        _ => return None,
    };
    let define = skip_trivia(text, ls, ifndef + 1);
    let (word, rest) = directive(line(define)?)?;
    if word != "define" || rest.split_whitespace().next() != Some(name) {
        return None;
    }
    let mut depth = 0usize;
    for i in ifndef..ls.len() {
        match directive(line(i)?) {
            Some(("if" | "ifdef" | "ifndef", _)) => depth += 1,
            Some(("else" | "elif" | "elifdef" | "elifndef", _)) if depth == 1 => return None,
            Some(("endif", _)) => {
                depth -= 1;
                if depth == 0 {
                    return (skip_trivia(text, ls, i + 1) >= ls.len()).then_some(Guard { ifndef, define, endif: i });
                }
            }
            _ => {}
        }
    }
    None
}

/// The `#include` lines outside conditional blocks (an include guard does not count as one).
fn directives<'a>(text: &'a str, ls: &[(usize, usize, usize)], guard: Option<&Guard>) -> Vec<Directive<'a>> {
    let mut out: Vec<Directive> = Vec::new();
    let mut depth = 0usize;
    let mut group = 0usize;
    let mut previous_was_include = false;
    let mut in_comment = false;
    for (n, &(start, end, next)) in ls.iter().enumerate() {
        let line = &text[start..end];
        if in_comment {
            in_comment = !line.contains("*/");
            previous_was_include = false;
            continue;
        }
        let t = line.trim_start();
        if t.starts_with("/*") && !t[2..].contains("*/") {
            in_comment = true;
            previous_was_include = false;
            continue;
        }
        let Some((word, rest)) = directive(&text[start..end]) else {
            previous_was_include = false;
            continue;
        };
        match word {
            "if" | "ifdef" | "ifndef" if guard.is_some_and(|g| g.ifndef == n) => {}
            "endif" if guard.is_some_and(|g| g.endif == n) => {}
            "if" | "ifdef" | "ifndef" => depth += 1,
            "endif" => depth = depth.saturating_sub(1),
            "include" if depth == 0 => {
                let arg = rest.trim();
                let (style, close) = match arg.chars().next() {
                    Some('"') => (Style::Quote, '"'),
                    Some('<') => (Style::Angle, '>'),
                    _ => {
                        previous_was_include = false;
                        continue;
                    }
                };
                let Some(len) = arg[1..].find(close) else { continue };
                if !previous_was_include {
                    group += 1;
                }
                previous_was_include = true;
                let name_start = text[start..end].find(&arg[1..1 + len]).map_or(start, |i| start + i);
                out.push(Directive { style, name: &text[name_start..name_start + len], start, end, next, group });
                continue;
            }
            _ => {}
        }
        previous_was_include = false;
    }
    out
}

/// Where the line `#include <new>` goes among the includes already in `text`.
fn insertion_point(text: &str, ls: &[(usize, usize, usize)], style: Style, spelling: &str) -> (usize, String) {
    let line = match style {
        Style::Quote => format!("#include \"{spelling}\""),
        Style::Angle => format!("#include <{spelling}>"),
    };
    let guard = header_guard(text, ls);
    let dirs = directives(text, ls, guard.as_ref());
    let key = |s: &str| s.to_ascii_lowercase();
    if dirs.is_empty() {
        let after = ls.iter().position(|&(s, e, _)| directive(&text[s..e]).is_some_and(|(w, r)| w == "pragma" && r.split_whitespace().next() == Some("once"))).or(guard.as_ref().map(|g| g.define));
        if let Some(i) = after {
            return (ls[i].2, format!("\n{line}\n"));
        }
        // Below a leading banner, and below the `#define`s (or a block of them) that must precede any include.
        let mut at = banner_end(text, ls);
        let mut i = at;
        while i < ls.len() {
            i = skip_trivia(text, ls, i);
            let Some((word, _)) = ls.get(i).and_then(|&(s, e, _)| directive(&text[s..e])) else { break };
            let skip_to = match word {
            "define" | "undef" => {
                    let mut j = i;
                    while text[ls[j].0..ls[j].1].trim_end().ends_with('\\') && j + 1 < ls.len() {
                        j += 1;
                    }
                    j + 1
                }
                "if" | "ifdef" | "ifndef" => {
                    let mut depth = 0usize;
                    let mut end = None;
                    for (j, &(s, e, _)) in ls.iter().enumerate().skip(i) {
                        match directive(&text[s..e]) {
                            Some(("if" | "ifdef" | "ifndef", _)) => depth += 1,
                            Some(("endif", _)) => {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(j);
                                    break;
                                }
                            }
                            Some(("define" | "undef" | "else" | "elif", _)) => {}
                            Some(_) => break,
                            None if text[s..e].trim().is_empty() => {}
                            None => break,
                        }
                    }
                    match end {
                        Some(j) => j + 1,
                        None => break,
                    }
                }
                _ => break,
            };
            i = skip_to;
            at = i;
        }
        let offset = ls.get(at).map_or(text.len(), |l| l.0);
        if offset == 0 {
            return (0, if text.is_empty() { format!("{line}\n") } else { format!("{line}\n\n") });
        }
        let head = if text[..offset].ends_with("\n\n") { "" } else if text[..offset].ends_with('\n') { "\n" } else { "\n\n" };
        let tail = if offset < text.len() && !text[offset..].starts_with('\n') { "\n\n" } else { "\n" };
        return (offset, format!("{head}{line}{tail}"));
    }
    let groups: Vec<usize> = {
        let mut g: Vec<usize> = dirs.iter().map(|d| d.group).collect();
        g.dedup();
        g
    };
    let same: Vec<usize> = groups.iter().copied().filter(|&g| dirs.iter().any(|d| d.group == g && d.style == style)).collect();
    let members = |g: usize| dirs.iter().filter(move |d| d.group == g && d.style == style).collect::<Vec<_>>();
    // A group in which the new line sorts strictly between two others, else the first group it sorts into, else the last of its style.
    let pick = same.iter().find_map(|&g| {
        let m = members(g);
        let pos = m.iter().position(|d| key(d.name) > key(spelling))?;
        (pos > 0).then(|| (g, pos))
    });
    let pick = pick.or_else(|| same.iter().find_map(|&g| members(g).iter().position(|d| key(d.name) > key(spelling)).map(|p| (g, p))));
    if let Some((g, pos)) = pick {
        return (members(g)[pos].start, format!("{line}\n"));
    }
    if let Some(&g) = same.last() {
        let last = *members(g).last().unwrap();
        return if last.end == text.len() { (last.end, format!("\n{line}")) } else { (last.next, format!("{line}\n")) };
    }
    let last = dirs.last().unwrap();
    if last.end == text.len() { (last.end, format!("\n\n{line}")) } else { (last.next, format!("\n{line}\n")) }
}

impl Query<'_> {
    /// Lightweight previews for `#include` fixes at `offset` (skips line scanning and insertion-point computation).
    pub fn include_fix_previews_at(&self, path: &str, text: &str, offset: u32) -> Vec<IncludePreview> {
        if !cursor_near_ident(text, offset) {
            return Vec::new();
        }
        let (db, idx) = (&self.idx.db, self.idx);
        let Some(fi) = idx.file_index(path) else { return Vec::new() };
        let toks = sig_tokens(text);
        let Some(hit) = ident_at(&toks, text, offset) else { return Vec::new() };
        if hit > 0 && matches!(toks[hit - 1].kind, K::Dot | K::Arrow | K::Hash) {
            return Vec::new();
        }
        if self.local_in(&toks, path, text, hit).is_some() {
            return Vec::new();
        }
        let mut cands: Vec<SymbolId> = self.definition_in(&toks, path, text, hit).into_iter().map(|c| self.idx.hier.canonical(c)).collect();
        if cands.is_empty() {
            return Vec::new();
        }
        cands.sort_unstable();
        cands.dedup();
        drop_forward_declarations(db, &mut cands);
        let reach = idx.reachable_files(fi);
        let visible = |c: SymbolId| {
            let s = db.symbol(c);
            let forward_only = is_forward_decl_kind(db, c) && !s.flags.contains(SymbolFlags::DEFINITION);
            !forward_only && idx.file_index(db.file_path(c)).is_some_and(|f| reach.contains(&(f as u32)))
        };
        if cands.iter().any(|&c| visible(c)) {
            return Vec::new();
        }
        let mut headers: Vec<usize> = cands.iter().filter_map(|&c| idx.file_index(db.file_path(c))).filter(|&f| f != fi && !idx.files[f].is_tu).collect();
        headers.sort_unstable();
        headers.dedup();
        let flags = idx.files[fi].flag_entry.map(|e| idx.cdb.flags(&idx.cdb.entries[e as usize]));
        let mut previews: Vec<IncludePreview> = headers
            .into_iter()
            .filter_map(|h| {
                let header = idx.files[h].path.clone();
                let (style, spelling) = spell(&header, path, flags.map_or(&[][..], |f| f.include_dirs.as_slice()))?;
                Some(IncludePreview { header, spelling, angle: style == Style::Angle })
            })
            .collect();
        previews.sort_by_key(|f| (f.spelling.len(), f.spelling.clone()));
        previews.truncate(MAX_HEADERS);
        previews
    }

    /// Computes the insertion edit for a previously previewed `#include` fix.
    pub fn resolve_include_fix(&self, path: &str, text: &str, header: &str, spelling: &str, angle: bool) -> Option<IncludeFix> {
        if spelling.is_empty() || header.is_empty() {
            return None;
        }
        let fi = self.idx.file_index(path)?;
        let hfi = self.idx.file_index(header)?;
        if self.idx.reachable_files(fi).contains(&(hfi as u32)) {
            return None;
        }
        let ls = lines(text);
        let style = if angle { Style::Angle } else { Style::Quote };
        let (at, new_text) = insertion_point(text, &ls, style, spelling);
        Some(IncludeFix { header: header.to_owned(), spelling: spelling.to_owned(), angle, file: fi, offset: at as u32, text: new_text })
    }

    /// Fixes for an identifier at `offset` that names something declared only in headers this file does not include.
    pub fn include_fixes_at(&self, path: &str, text: &str, offset: u32) -> Vec<IncludeFix> {
        let previews = self.include_fix_previews_at(path, text, offset);
        if previews.is_empty() {
            return Vec::new();
        }
        let Some(fi) = self.idx.file_index(path) else { return Vec::new() };
        let ls = lines(text);
        previews
            .into_iter()
            .map(|p| {
                let style = if p.angle { Style::Angle } else { Style::Quote };
                let (at, new_text) = insertion_point(text, &ls, style, &p.spelling);
                IncludeFix { header: p.header, spelling: p.spelling, angle: p.angle, file: fi, offset: at as u32, text: new_text }
            })
            .collect()
    }
}

/// How `header` is written in an `#include` in `from`: through the include directories, or relative to `from`.
fn spell(header: &str, from: &str, dirs: &[crate::workspace::compile_commands::IncludeDir]) -> Option<(Style, String)> {
    let mut best: Option<(Style, String)> = None;
    fn consider(best: &mut Option<(Style, String)>, style: Style, s: String) {
        if best.as_ref().is_none_or(|(_, b)| s.len() < b.len()) {
            *best = Some((style, s));
        }
    }
    let under = |base: &str| -> Option<String> {
        let base = base.trim_end_matches('/');
        let rest = header.get(base.len()..)?;
        (header.get(..base.len())?.eq_ignore_ascii_case(base) && rest.starts_with('/')).then(|| rest[1..].to_string())
    };
    for d in dirs {
        let mut dir = d.path.clone();
        crate::pp::vfs::normalize_path(&mut dir);
        if let Some(rel) = under(&dir) {
            consider(&mut best, if d.kind == IncludeKind::System { Style::Angle } else { Style::Quote }, rel);
        }
    }
    let from_dir = from.rsplit_once('/').map_or("", |(d, _)| d);
    if let Some(rel) = under(from_dir) {
        consider(&mut best, Style::Quote, rel);
    }
    if best.is_none() {
        // Up to two levels above the including file.
        let mut up = String::new();
        let mut base = from_dir.to_string();
        for _ in 0..2 {
            base = base.rsplit_once('/').map(|(d, _)| d.to_string())?;
            up.push_str("../");
            if let Some(rel) = under(&base) {
                consider(&mut best, Style::Quote, format!("{up}{rel}"));
                break;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::cursor_near_ident;

    #[test]
    fn cursor_near_ident_handles_end_eof_utf8_and_tilde() {
        let s = "/* café */ ~Widget";
        let tilde = s.find('~').unwrap() as u32;
        let end = s.len() as u32;
        // Start, middle, right after `Widget` (EOF), and on/after `~`.
        assert!(cursor_near_ident(s, tilde));
        assert!(cursor_near_ident(s, tilde + 1));
        assert!(cursor_near_ident(s, end - 1));
        assert!(cursor_near_ident(s, end));
        // Past EOF returns false without panicking.
        assert!(!cursor_near_ident(s, end + 1));
        // Non-ASCII UTF-8 bytes (`é`) count as ident bytes safely; pure punctuation/space returns false.
        let e_acute = s.find('é').unwrap() as u32;
        assert!(cursor_near_ident(s, e_acute));
        assert!(!cursor_near_ident("   ;  ()  ", 4));
        assert!(!cursor_near_ident("", 0));
    }
}
