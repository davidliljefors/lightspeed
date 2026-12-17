//! Moving a member function's definition between its class and a source file.

use super::implement::{EditFocus, Replacement, body_bounds_split, first_non_ws, is_header, line_start, reindent};
use super::{Implementation, Query, sig_tokens};
use crate::lexer::{Token, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId};

/// True when `offset` lies on the callable's qualified name (e.g. `Foo::bar`, `~Foo`, `operator==`)
/// rather than inside its parameter list or function body.
pub(super) fn offset_on_callable_name(text: &str, name0: u32, name1: u32, extent_start: u32, offset: u32) -> bool {
    if offset > name1 {
        return false;
    }
    if offset >= name0 {
        return true;
    }
    let prefix = match text.get(extent_start as usize..name0 as usize) {
        Some(p) => p,
        None => return false,
    };
    let toks = sig_tokens(prefix);
    let mut start = name0;
    let mut i = toks.len();
    // Include leading `~` on destructors (`~Foo`) and `operator` keyword if outside `name0`.
    if i > 0 && matches!(toks[i - 1].kind, K::Tilde) {
        i -= 1;
        start = extent_start + toks[i].start;
    }
    // Walk backwards over `Qual::` / `Qual<...>::` qualifier chains.
    while i >= 2 && toks[i - 1].kind == K::ColonColon {
        i -= 1; // step onto `::`
        start = extent_start + toks[i].start;
        // Skip optional template argument list `<...>` before `::`.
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
            start = extent_start + toks[i].start;
        }
        if i > 0 && toks[i - 1].kind == K::Ident {
            i -= 1;
            start = extent_start + toks[i].start;
        } else {
            break;
        }
    }
    offset >= start && offset <= name1
}

impl Query<'_> {
    /// Title of the move-definition action at `offset`, without reading the target `.cpp` for `move_out`
    /// or lexing full headers for `move_in`.
    pub fn move_definition_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let text = self.texts.text(path)?;
        let id = idx
            .file_symbols(fi)
            .filter(|&id| {
                let s = db.symbol(id);
                if !s.kind.is_callable() || offset < s.extent_start || offset >= s.extent_end {
                    return false;
                }
                let (name0, name1) = db.name_range(id);
                offset_on_callable_name(text.as_str(), name0, name1, s.extent_start, offset)
            })
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        if db.is_function_local(id) {
            return None;
        }
        let s = db.symbol(id);
        let decl = idx.hier.canonical(id);
        let class = db.symbol(decl).parent.filter(|&p| db.symbol(p).kind.is_record())?;
        if !s.flags.contains(SymbolFlags::DEFINITION) || s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::INLINE) || db.symbol(class).flags.contains(SymbolFlags::TEMPLATE) {
            return None;
        }
        if decl == id {
            if !is_header(path) || idx.files[fi].is_tu {
                return None;
            }
            let target = self.target_file(id, &self.siblings(id)).filter(|&t| t != fi)?;
            self.movable_body_slice(id, text.as_str(), true)?;
            Some(format!("Move '{}' definition to {}", db.qualified_name(id), idx.files[target].path.rsplit('/').next().unwrap_or("")))
        } else {
            let d = db.symbol(decl);
            if d.flags.intersects(SymbolFlags::DEFINITION | SymbolFlags::PURE | SymbolFlags::DELETED | SymbolFlags::DEFAULTED | SymbolFlags::TEMPLATE) {
                return None;
            }
            let dfile = idx.file_index(db.file_path(decl))?;
            let (slice, toks, lparen, rparen) = self.movable_body_slice(id, text.as_str(), false)?;
            let dtext = self.texts.text(&idx.files[dfile].path)?;
            let dslice = dtext.as_str().get(d.extent_start as usize..d.extent_end as usize)?;
            let dtoks = sig_tokens(dslice);
            let semi = dtoks.iter().rposition(|t| t.kind == K::Semi)?;
            let (dname0, dname1) = db.name_range(decl);
            let (drel0, drel1) = (dname0.checked_sub(d.extent_start)?, dname1.checked_sub(d.extent_start)?);
            let dname_tok = dtoks.iter().position(|t| t.start == drel0)?;
            let dlparen = (dname_tok..semi).find(|&i| dtoks[i].kind == K::LParen && dtoks[i].start >= drel1)?;
            let drparen = super::implement::matching(&dtoks, dlparen).filter(|&r| r < semi)?;
            merge_param_names(dslice, &dtoks, (dlparen, drparen), slice, &toks, (lparen, rparen))?;
            Some(format!("Move '{}' definition into the class", db.qualified_name(id)))
        }
    }

    fn movable_body_slice<'a>(&self, id: SymbolId, text: &'a str, moving_out: bool) -> Option<(&'a str, Vec<Token>, usize, usize)> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        let slice = text.get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(slice);
        let (name0, name1) = db.name_range(id);
        let (rel0, rel1) = (name0.checked_sub(s.extent_start)?, name1.checked_sub(s.extent_start)?);
        let name_tok = toks.iter().position(|t| t.start == rel0)?;
        let lparen = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= rel1)?;
        let rparen = super::implement::matching(&toks, lparen)?;
        let (tail, main_end, end) = body_bounds_split(&toks, slice, rparen)?;
        if moving_out {
            if toks[..tail].iter().any(|t| matches!(t.text(slice), "constexpr" | "consteval" | "inline" | "friend")) {
                return None;
            }
        } else if toks[..tail].iter().any(|t| t.text(slice) == "template") {
            return None;
        }
        // Function-try-blocks end `s.extent_end` before trailing `catch` handlers; validate them consistently with `body_of`.
        if toks[tail].text(slice) == "try" && main_end == end {
            let after_off = s.extent_start as usize + toks[end].end() as usize;
            let after = text.get(after_off..)?;
            let after_toks = sig_tokens(after);
            let mut i = 0usize;
            while after_toks.get(i).is_some_and(|t| t.text(after) == "catch") {
                if after_toks.get(i + 1)?.kind != K::LParen {
                    return None;
                }
                let rp = super::implement::matching(&after_toks, i + 1)?;
                if after_toks.get(rp + 1)?.kind != K::LBrace {
                    return None;
                }
                i = super::implement::matching(&after_toks, rp + 1)? + 1;
            }
        }
        Some((slice, toks, lparen, rparen))
    }

    /// A member function under the cursor that is defined in the class body, or defined outside it.
    pub fn move_definition_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let text = self.texts.text(path)?;
        let id = idx
            .file_symbols(fi)
            .filter(|&id| {
                let s = db.symbol(id);
                if !s.kind.is_callable() || offset < s.extent_start || offset >= s.extent_end {
                    return false;
                }
                let (name0, name1) = db.name_range(id);
                offset_on_callable_name(text.as_str(), name0, name1, s.extent_start, offset)
            })
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        if db.is_function_local(id) {
            return None;
        }
        let s = db.symbol(id);
        // An out-of-line definition hangs off its namespace; the class is the declaration's parent.
        let decl = idx.hier.canonical(id);
        let class = db.symbol(decl).parent.filter(|&p| db.symbol(p).kind.is_record())?;
        if !s.flags.contains(SymbolFlags::DEFINITION) || s.flags.intersects(SymbolFlags::TEMPLATE | SymbolFlags::INLINE) || db.symbol(class).flags.contains(SymbolFlags::TEMPLATE) {
            return None;
        }
        if decl == id { self.move_out(id, fi) } else { self.move_in(id, decl, fi) }
    }
    /// Bounds in `toks` of the signature's closing parenthesis and the body that follows it.
    fn body_of(&self, id: SymbolId, text: &str) -> Option<(Vec<crate::lexer::Token>, usize, (usize, usize))> {
        let db = &self.idx.db;
        let s = db.symbol(id);
        let toks = sig_tokens(text);
        let first = toks.partition_point(|t| t.start < s.extent_start);
        let last = toks.partition_point(|t| t.start < s.extent_end);
        let (name0, name1) = db.name_range(id);
        let name_tok = (first..last).find(|&i| toks[i].start == name0)?;
        let lparen = (name_tok..last).find(|&i| toks[i].kind == K::LParen && toks[i].start >= name1)?;
        let rparen = super::implement::matching(&toks, lparen).filter(|&r| r < last)?;
        let (tail, main_end, end) = body_bounds_split(&toks, text, rparen)?;
        if main_end >= toks.len() || toks[main_end].end() > s.extent_end {
            return None;
        }
        Some((toks, rparen, (tail, end)))
    }

    fn move_out(&self, id: SymbolId, fi: usize) -> Option<Implementation> {
        let (db, idx) = (&self.idx.db, self.idx);
        let path = &idx.files[fi].path;
        if !is_header(path) || idx.files[fi].is_tu {
            return None;
        }
        let text = self.texts.text(path)?;
        let text = text.as_str();
        let (toks, _, (tail, end)) = self.body_of(id, text)?;
        let s = db.symbol(id);
        let first = toks.partition_point(|t| t.start < s.extent_start);
        if toks[first..tail].iter().any(|t| matches!(t.text(text), "constexpr" | "consteval" | "inline" | "friend")) {
            return None;
        }
        let planned = self.plan(id, true)?;
        let inserts = self.emit(vec![planned]);
        if inserts.iter().any(|i| i.file == fi) {
            return None;
        }
        let first = inserts.first()?;
        let target = first.file;
        let focus = Some(EditFocus { file: target, edit_index: 0, utf8_offset: first_non_ws(&first.text) });
        let mut stop = toks[end].end();
        if text[stop as usize..].trim_start().starts_with(';') {
            stop += text[stop as usize..].find(';')? as u32 + 1;
        }
        let replaces = vec![Replacement { file: fi, start: toks[tail - 1].end(), end: stop, text: ";".into() }];
        let title = format!("Move '{}' definition to {}", db.qualified_name(id), idx.files[target].path.rsplit('/').next().unwrap_or(""));
        Some(Implementation { title, inserts, replaces, focus })
    }

    fn move_in(&self, id: SymbolId, decl: SymbolId, fi: usize) -> Option<Implementation> {
        let (db, idx) = (&self.idx.db, self.idx);
        let d = db.symbol(decl);
        if d.flags.intersects(SymbolFlags::DEFINITION | SymbolFlags::PURE | SymbolFlags::DELETED | SymbolFlags::DEFAULTED | SymbolFlags::TEMPLATE) {
            return None;
        }
        let dfile = idx.file_index(db.file_path(decl))?;
        let (dpath, path) = (&idx.files[dfile].path, &idx.files[fi].path);
        let (dtext, text) = (self.texts.text(dpath)?, self.texts.text(path)?);
        let (dtext, text) = (dtext.as_str(), text.as_str());
        let (toks, _, (tail, end)) = self.body_of(id, text)?;
        let s = db.symbol(id);
        let first = toks.partition_point(|t| t.start < s.extent_start);
        if toks[first..tail].iter().any(|t| t.text(text) == "template") {
            return None;
        }
        let dtoks = sig_tokens(dtext);
        let dlast = dtoks.partition_point(|t| t.start < d.extent_end);
        let semi = dtoks[..dlast].iter().rposition(|t| t.start >= d.extent_start && t.kind == K::Semi)?;

        // The body was written against the definition's parameter names; the declaration may omit or rename them.
        let (name0, name1) = db.name_range(id);
        let name_tok = (first..toks.len()).find(|&i| toks[i].start == name0)?;
        let lparen = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= name1)?;
        let rparen = super::implement::matching(&toks, lparen)?;
        let (dname0, dname1) = db.name_range(decl);
        let dname_tok = (0..dlast).find(|&i| dtoks[i].start == dname0)?;
        let dlparen = (dname_tok..semi).find(|&i| dtoks[i].kind == K::LParen && dtoks[i].start >= dname1)?;
        let drparen = super::implement::matching(&dtoks, dlparen).filter(|&r| r < semi)?;
        let params = merge_param_names(dtext, &dtoks, (dlparen, drparen), text, &toks, (lparen, rparen))?;
        let mut quals = String::new();
        for (k, t) in dtoks[drparen + 1..semi].iter().enumerate() {
            if k > 0 && dtoks[drparen + k].end() != t.start {
                quals.push(' ');
            }
            quals.push_str(t.text(dtext));
        }
        let quals = if quals.is_empty() { quals } else { format!(" {quals}") };

        let ls0 = line_start(text, s.extent_start) as usize;
        let def_indent: String = text[ls0..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let def_indent = def_indent.as_str();
        let member_indent: String = dtext[line_start(dtext, d.extent_start) as usize..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let body = reindent(&text[toks[tail].start as usize..toks[end].end() as usize], def_indent, &member_indent);

        // Drop the definition, and with it the blank line that separated it from the next one, unless other code shares its lines.
        let ls = line_start(text, s.extent_start) as usize;
        let mut from = s.extent_start as usize;
        let mut to = toks[end].end() as usize;
        let eol = text[to..].find('\n').map_or(text.len(), |n| to + n + 1);
        if text[ls..from].trim().is_empty() && text[to..eol].trim().is_empty() {
            from = ls;
            to = eol;
            let next_line = text[to..].find('\n').map_or(text.len() - to, |n| n + 1);
            if !text[to..].trim().is_empty() && text[to..to + next_line].trim().is_empty() {
                to += next_line;
            } else if from > 0 && text[line_start(text, from as u32 - 1) as usize..from].trim().is_empty() {
                from = line_start(text, from as u32 - 1) as usize;
            }
        } else {
            while from > ls && matches!(text.as_bytes()[from - 1], b' ' | b'\t') {
                from -= 1;
            }
        }
        let new_decl = format!("({params}){quals} {body}");
        let focus_off = new_decl.find('{').unwrap_or(0) as u32;
        let replaces = vec![
            Replacement { file: dfile, start: dtoks[dlparen].start, end: dtoks[semi].end(), text: new_decl },
            Replacement { file: fi, start: from as u32, end: to as u32, text: String::new() },
        ];
        let title = format!("Move '{}' definition into the class", db.qualified_name(id));
        let focus = Some(EditFocus { file: dfile, edit_index: 0, utf8_offset: focus_off });
        Some(Implementation { title, inserts: Vec::new(), replaces, focus })
    }
}

/// Token ranges `[a, b)` of the parameters between `toks[lparen]` and `toks[rparen]`, split at top-level commas.
fn param_ranges(toks: &[Token], (lparen, rparen): (usize, usize)) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if rparen == lparen + 1 {
        return out;
    }
    let (mut depth, mut angle, mut a) = (0i32, 0i32, lparen + 1);
    for i in lparen + 1..rparen {
        match toks[i].kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            K::Lt if depth == 0 && super::implement::opens_angle(toks, i, rparen) => angle += 1,
            K::Gt if depth == 0 && angle > 0 => angle -= 1,
            K::Comma if depth == 0 && angle == 0 => {
                out.push((a, i));
                a = i + 1;
            }
            _ => {}
        }
    }
    out.push((a, rparen));
    out
}

/// Index of the declarator name in the parameter `toks[a..e]` (its type and name, no default); `Err` when the
/// shape (function pointers, arrays, ...) is too involved to tell.
fn param_name(toks: &[Token], a: usize, e: usize) -> Result<Option<usize>, ()> {
    let mut angle = 0i32;
    for i in a..e {
        match toks[i].kind {
            K::Lt if super::implement::opens_angle(toks, i, e) => angle += 1,
            K::Gt if angle > 0 => angle -= 1,
            K::LParen | K::LBracket if angle == 0 => return Err(()),
            _ => {}
        }
    }
    let last = e - 1;
    let t = &toks[last];
    if t.kind != K::Ident || t.keyword != crate::lexer::Keyword::None || last == a || toks[last - 1].kind == K::ColonColon {
        return Ok(None);
    }
    Ok(toks[a..last].iter().any(|t| t.kind == K::Ident).then_some(last))
}

/// The declaration's parameter list text with the parameter names of the definition, which its body refers to.
/// `None` when the lists don't line up or a parameter is too involved to rename safely.
fn merge_param_names(dtext: &str, dtoks: &[Token], dparens: (usize, usize), text: &str, toks: &[Token], parens: (usize, usize)) -> Option<String> {
    let (hp, cp) = (param_ranges(dtoks, dparens), param_ranges(toks, parens));
    if hp.len() != cp.len() {
        return None;
    }
    let decl_end = |toks: &[Token], (a, b): (usize, usize)| {
        let mut depth = 0i32;
        (a..b).find(|&i| {
            match toks[i].kind {
                K::LParen | K::LBracket | K::LBrace => depth += 1,
                K::RParen | K::RBracket | K::RBrace => depth -= 1,
                K::Eq if depth == 0 => return true,
                _ => {}
            }
            false
        })
        .unwrap_or(b)
    };
    let list_start = dtoks[dparens.0].end() as usize;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (&h, &c) in hp.iter().zip(&cp) {
        let (he, ce) = (decl_end(dtoks, h), decl_end(toks, c));
        if he == h.0 || ce == c.0 {
            return None;
        }
        let same = he - h.0 == ce - c.0 && (0..he - h.0).all(|k| dtoks[h.0 + k].text(dtext) == toks[c.0 + k].text(text));
        if same {
            continue;
        }
        let eq_without = |ts: &[Token], tx: &str, (a, e): (usize, usize), skip: Option<usize>, other: &[Token], otx: &str, (oa, oe): (usize, usize)| {
            let l: Vec<&str> = (a..e).filter(|&i| Some(i) != skip).map(|i| ts[i].text(tx)).collect();
            let r: Vec<&str> = (oa..oe).map(|i| other[i].text(otx)).collect();
            l == r
        };
        let (hr, cr) = ((h.0, he), (c.0, ce));
        let cn_opt = param_name(toks, c.0, ce).ok().flatten();
        let hn_opt = param_name(dtoks, h.0, he).ok().flatten();
        if cn_opt.is_some() && eq_without(toks, text, cr, cn_opt, dtoks, dtext, hr) {
            let name = toks[cn_opt.unwrap()].text(text);
            let at = dtoks[he - 1].end() as usize;
            edits.push((at, at, format!(" {name}")));
            continue;
        }
        if hn_opt.is_some() && eq_without(dtoks, dtext, hr, hn_opt, toks, text, cr) {
            continue;
        }
        let Some(ci) = param_name(toks, c.0, ce).ok()? else { continue };
        let name = toks[ci].text(text);
        match param_name(dtoks, h.0, he).ok()? {
            Some(hi) if dtoks[hi].text(dtext) == name => {}
            Some(hi) => {
                // A rename is only right when the rest of the declarations agree; otherwise `hi` may be part of the type.
                let rest = |ts: &[Token], tx: &str, (a, e): (usize, usize), skip: usize| -> Vec<String> { (a..e).filter(|&i| i != skip).map(|i| ts[i].text(tx).to_string()).collect() };
                if rest(dtoks, dtext, (h.0, he), hi) != rest(toks, text, (c.0, ce), ci) {
                    return None;
                }
                edits.push((dtoks[hi].start as usize, dtoks[hi].end() as usize, name.to_string()))
            }
            None => {
                let at = dtoks[he - 1].end() as usize;
                edits.push((at, at, format!(" {name}")));
            }
        }
    }
    let mut out = dtext[list_start..dtoks[dparens.1].start as usize].to_string();
    for (a, b, t) in edits.into_iter().rev() {
        out.replace_range(a - list_start..b - list_start, &t);
    }
    Some(out)
}