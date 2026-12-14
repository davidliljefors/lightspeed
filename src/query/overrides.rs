//! "Implement pure virtual methods": declares, inside a class, the inherited pure virtuals nothing implements yet.

use super::implement::{EditFocus, Emitter, dir, first_non_ws, is_header, line_start, matching, stem, template_headers};
use super::{Implementation, Insertion, Query, sig_tokens};
use crate::base::ids::Idx;
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// Preview metadata for a single non-pure virtual override action.
pub struct VirtualOverridePreview {
    pub title: String,
    pub method_id: u32,
    pub inline: bool,
}

/// Computes the insertion point at the end of a class definition body, along with indentation and
/// whether the insertion point is already inside a `public:` section.
pub(super) fn class_public_insertion(text: &str, extent_start: u32) -> Option<(usize, String, String, bool, bool)> {
    let toks = sig_tokens(text);
    let first = toks.partition_point(|t| t.start < extent_start);
    let open = (first..toks.len()).find(|&i| toks[i].kind == K::LBrace)?;
    let close = toks[matching(&toks, open)?].start as usize;

    let mut public = toks[first..open].iter().any(|t| t.text(text) == "struct");
    let mut depth = 0i32;
    for i in open..toks.len() {
        let t = &toks[i];
        if t.start as usize >= close {
            break;
        }
        match t.kind {
            K::LBrace | K::LParen | K::LBracket => depth += 1,
            K::RBrace | K::RParen | K::RBracket => depth -= 1,
            K::Colon if depth == 1 && i > 0 && matches!(toks[i - 1].text(text), "public" | "private" | "protected") => {
                public = toks[i - 1].text(text) == "public";
            }
            _ => {}
        }
    }
    let close_line = line_start(text, close as u32) as usize;
    let own_line = text[close_line..close].trim().is_empty();
    let brace_indent = if own_line { &text[close_line..close] } else { "" };
    let member_indent = text[toks[open].start as usize..close]
        .lines()
        .skip(1)
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('}'))
        .map(|l| &l[..l.len() - l.trim_start().len()])
        .unwrap_or("    ");
    let member_indent = if member_indent.len() > brace_indent.len() {
        member_indent.to_string()
    } else {
        format!("{brace_indent}    ")
    };
    let offset = if own_line { close_line } else { close };
    Some((offset, brace_indent.to_string(), member_indent, public, own_line))
}

/// Formats `lines` into a class-body insertion block (adding `public:` when needed).
pub(super) fn format_class_public_block(lines: &[String], brace_indent: &str, member_indent: &str, public: bool, own_line: bool) -> String {
    let mut block = String::new();
    if !public {
        block.push_str(&format!("{brace_indent}public:\n"));
    }
    for line in lines {
        for sub in line.split('\n') {
            if sub.is_empty() {
                block.push('\n');
            } else {
                block.push_str(&format!("{member_indent}{sub}\n"));
            }
        }
    }
    if own_line { block } else { format!("\n{block}") }
}

/// True if the return type tokens before `name_tok` represent plain `void` (not `void*`).
fn is_void_return(toks: &[Token], slice: &str, name_tok: usize) -> bool {
    let ret: Vec<&Token> = toks[..name_tok]
        .iter()
        .filter(|t| !matches!(t.text(slice), "virtual" | "inline" | "constexpr" | "consteval" | "static" | "extern" | "friend"))
        .collect();
    ret.len() == 1 && ret[0].text(slice) == "void"
}

/// Token ranges `[a, b)` inside `toks[from..to]` split at top-level commas.
fn split_top(toks: &[Token], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if from >= to {
        return out;
    }
    let (mut depth, mut angle, mut a) = (0i32, 0i32, from);
    for i in from..to {
        match toks[i].kind {
            K::LParen | K::LBracket | K::LBrace => depth += 1,
            K::RParen | K::RBracket | K::RBrace => depth -= 1,
            K::Lt if depth == 0 && super::implement::opens_angle(toks, i, to) => angle += 1,
            K::Gt if depth == 0 && angle > 0 => angle -= 1,
            K::Comma if depth == 0 && angle == 0 => {
                out.push((a, i));
                a = i + 1;
            }
            _ => {}
        }
    }
    out.push((a, to));
    out
}

impl Query<'_> {
    /// The pure virtual methods `class` inherits and leaves unimplemented, nearest base first.
    fn missing_pure_virtuals(&self, class: SymbolId) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let mut chain = vec![class];
        hier.all_bases(class, &mut chain);
        let mut out = Vec::new();
        for &base in &chain[1..] {
            let mut members: Vec<SymbolId> = db.children(base).iter().copied().filter(|&m| db.symbol(m).kind == SymbolKind::Method && db.symbol(m).flags.contains(SymbolFlags::VIRTUAL | SymbolFlags::PURE)).collect();
            members.sort_by_key(|&m| db.symbol(m).extent_start);
            for m in members {
                // Something satisfies `m` if a non-pure member of its family sits in a class derived from `m`'s own.
                let implemented = db.symbol(m).family.is_some_and(|family| {
                    hier.family(family).iter().map(|&x| hier.canonical(x)).any(|x| {
                        let Some(p) = db.symbol(x).parent.filter(|p| chain.contains(p)) else { return false };
                        x != m && !db.symbol(x).flags.contains(SymbolFlags::PURE) && (p == class || hier.is_a(p, base))
                    })
                });
                if !implemented {
                    out.push(m);
                }
            }
        }
        out
    }

    /// The template arguments `class` (or one of its bases) gives the template `base` it names in a base clause,
    /// as (parameter, argument text). Empty for a plain class; `None` when they can't be told reliably.
    fn base_arguments(&self, class: SymbolId, base: SymbolId) -> Option<Vec<(String, String)>> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let chain_of_base = self.record_chain(base);
        if chain_of_base.iter().rev().skip(1).any(|&r| db.symbol(r).flags.contains(SymbolFlags::TEMPLATE)) {
            return None;
        }
        if !db.symbol(base).flags.contains(SymbolFlags::TEMPLATE) {
            return Some(Vec::new());
        }
        let mut chain = vec![class];
        hier.all_bases(class, &mut chain);
        let named_by = chain.into_iter().find(|&x| hier.bases(x).contains(&base))?;
        if named_by != class && db.symbol(named_by).flags.contains(SymbolFlags::TEMPLATE) {
            return None;
        }

        let ctext = self.texts.text(db.file_path(named_by))?;
        let ctext = ctext.as_str();
        let ctoks = sig_tokens(ctext);
        let first = ctoks.partition_point(|t| t.start < db.symbol(named_by).extent_start);
        let brace = (first..ctoks.len()).find(|&i| ctoks[i].kind == K::LBrace)?;
        let colon = (first..brace).find(|&i| ctoks[i].kind == K::Colon)?;
        let name = db.name(base);
        let (a, b) = split_top(&ctoks, colon + 1, brace).into_iter().find(|&(a, b)| {
            let lt = (a..b).find(|&i| ctoks[i].kind == K::Lt).unwrap_or(b);
            lt > a && ctoks[lt - 1].text(ctext) == name
        })?;
        let lt = (a..b).find(|&i| ctoks[i].kind == K::Lt)?;
        let gt = (lt + 1..b).rfind(|&i| ctoks[i].kind == K::Gt)?;
        let args: Vec<String> = split_top(&ctoks, lt + 1, gt).into_iter().map(|(x, y)| (x < y).then(|| ctext[ctoks[x].start as usize..ctoks[y - 1].end() as usize].to_string())).collect::<Option<_>>()?;

        let btext = self.texts.text(db.file_path(base))?;
        let btext = btext.as_str();
        let btoks = sig_tokens(btext);
        let bfirst = btoks.partition_point(|t| t.start < db.symbol(base).extent_start);
        let &(ta, tb) = template_headers(&btoks, btext, bfirst).last()?;
        let open = (ta..tb).find(|&i| btoks[i].kind == K::Lt)?;
        let mut map = Vec::new();
        let params = split_top(&btoks, open + 1, tb);
        if params.len() < args.len() {
            return None;
        }
        for (n, (x, y)) in params.into_iter().enumerate() {
            if btoks[x..y].iter().any(|t| t.kind == K::Ellipsis) {
                return None;
            }
            let eq = (x..y).find(|&i| btoks[i].kind == K::Eq);
            let name_tok = btoks[x..eq.unwrap_or(y)].iter().rfind(|t| t.kind == K::Ident && t.keyword == Keyword::None)?;
            let arg = match (args.get(n), eq) {
                (Some(a), _) => a.clone(),
                (None, Some(eq)) => {
                    let mut s = String::new();
                    for k in eq + 1..y {
                        let t = &btoks[k];
                        if k > eq + 1 && btoks[k - 1].end() != t.start {
                            s.push(' ');
                        }
                        let word = t.text(btext);
                        match map.iter().find(|(p, _): &&(String, String)| t.kind == K::Ident && p == word) {
                            Some((_, a)) => s.push_str(a),
                            None => s.push_str(word),
                        }
                    }
                    s
                }
                (None, None) => return None,
            };
            map.push((name_tok.text(btext).to_string(), arg));
        }
        Some(map)
    }

    /// `int f(int a) const override;` for the virtual declaration `m` as seen from `class`, or `None` if its text
    /// can't be read or still depends on template parameters it can't name.
    fn override_declaration(&self, class: SymbolId, m: SymbolId) -> Option<String> {
        let db = &self.idx.db;
        let s = *db.symbol(m);
        let text = self.texts.text(db.file_path(m))?;
        let slice = text.as_str().get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(slice);
        let (name0, name1) = db.name_range(m);
        let (rel0, rel1) = (name0.checked_sub(s.extent_start)?, name1.checked_sub(s.extent_start)?);
        let name_tok = toks.iter().position(|t| t.start == rel0)?;
        let lparen = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= rel1)?;
        let rparen = matching(&toks, lparen)?;
        let subst = self.base_arguments(class, s.parent?)?;
        let compound: Vec<bool> = subst.iter().map(|(_, a)| a.contains(['*', '&', '(', '[']) || a.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| matches!(w, "const" | "volatile"))).collect();
        let bad = std::cell::Cell::new(false);
        let mut e = Emitter::new(slice);
        let emit = |e: &mut Emitter, i: usize| {
            let t = &toks[i];
            let scoped = i > 0 && matches!(toks[i - 1].kind, K::ColonColon | K::Dot | K::Arrow);
            match subst.iter().position(|(p, _)| t.kind == K::Ident && !scoped && t.text(slice) == p) {
                Some(n) => {
                    // A compound argument spliced beside a qualifier, pointer or array/function declarator changes meaning.
                    let touches = |k: Option<&Token>, paren: bool| k.is_some_and(|k| matches!(k.kind, K::Star | K::Amp | K::AmpAmp | K::LBracket) || (paren && k.kind == K::LParen) || matches!(k.text(slice), "const" | "volatile"));
                    if compound[n] && (touches(toks.get(i.wrapping_sub(1)).filter(|_| i > 0), false) || touches(toks.get(i + 1), true)) {
                        bad.set(true);
                    }
                    e.tok_as(t, &subst[n].1)
                }
                None => e.tok(t),
            }
        };
        let last = toks.len();
        let mut i = 0usize;
        while i <= rparen {
            let t: &Token = &toks[i];
            if i < name_tok {
                if t.kind == K::LBracket && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
                    i = (i + 2..last).find(|&j| toks[j].kind == K::RBracket && toks.get(j + 1).is_some_and(|n| n.kind == K::RBracket)).map_or(last, |j| j + 2);
                    continue;
                }
                if t.text(slice) == "virtual" {
                    i += 1;
                    continue;
                }
            }
            emit(&mut e, i);
            i += 1;
        }
        for i in rparen + 1..last {
            let t = &toks[i];
            if matches!(t.kind, K::Semi | K::Eq | K::LBrace) {
                break;
            }
            if !matches!(t.text(slice), "override" | "final") {
                emit(&mut e, i);
            }
        }
        if bad.get() {
            return None;
        }
        Some(format!("{} override;", e.out))
    }

    fn override_target_class(&self, path: &str, offset: u32) -> Option<(usize, SymbolId, super::Text)> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let class = idx
            .file_symbols(fi)
            .filter(|&id| db.symbol(id).kind.is_record() && db.symbol(id).extent_start <= offset && offset < db.symbol(id).extent_end)
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        // Only inside the class body itself, not within one of its member bodies.
        if idx.file_symbols(fi).any(|id| db.symbol(id).kind.is_callable() && db.symbol(id).flags.contains(SymbolFlags::DEFINITION) && db.symbol(id).extent_start <= offset && offset < db.symbol(id).extent_end) {
            return None;
        }
        let cs = db.symbol(class);
        if !cs.flags.contains(SymbolFlags::DEFINITION) {
            return None;
        }
        let text = self.texts.text(path)?;
        if text.as_str().as_bytes().get(cs.extent_end.saturating_sub(1) as usize) != Some(&b'}') {
            return None;
        }
        Some((fi, class, text))
    }

    fn collect_override_decls(&self, class: SymbolId) -> Vec<String> {
        let db = &self.idx.db;
        let missing = self.missing_pure_virtuals(class);
        if missing.is_empty() {
            return Vec::new();
        }
        // A same-named member of the class may already override a template base's method without saying so.
        let named_here: Vec<&str> = db.children(class).iter().filter(|&&c| db.symbol(c).kind == SymbolKind::Method).map(|&c| db.name(c)).collect();
        let mut decls: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for m in missing {
            let templated = db.symbol(m).parent.is_some_and(|p| db.symbol(p).flags.contains(SymbolFlags::TEMPLATE));
            if templated && named_here.contains(&db.name(m)) {
                continue;
            }
            if let Some(d) = self.override_declaration(class, m)
                && seen.insert(d.clone())
            {
                decls.push(d);
            }
        }
        decls
    }

    /// Title of the pure-virtual override action at `offset`, without scanning the class body for insertion indentation.
    pub fn override_pure_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (_, class, _) = self.override_target_class(path, offset)?;
        let decls = self.collect_override_decls(class);
        match decls.len() {
            0 => None,
            1 => Some("Implement 1 pure virtual method".to_string()),
            n => Some(format!("Implement {n} pure virtual methods")),
        }
    }

    /// Declares the missing pure virtuals at the end of the class the cursor is in.
    pub fn override_pure_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, text) = self.override_target_class(path, offset)?;
        let decls = self.collect_override_decls(class);
        if decls.is_empty() {
            return None;
        }
        let text = text.as_str();
        let cs = *db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text, cs.extent_start)?;
        let block = format_class_public_block(&decls, &brace_indent, &member_indent, public, own_line);
        let title = match decls.len() {
            1 => "Implement 1 pure virtual method".to_string(),
            n => format!("Implement {n} pure virtual methods"),
        };
        let focus = Some(EditFocus { file: fi, edit_index: 0, utf8_offset: first_non_ws(&block) });
        Some(Implementation { title, inserts: vec![Insertion { file: fi, offset: ins_off as u32, text: block }], replaces: Vec::new(), focus })
    }

    /// Formats `m` as an inline override (`void foo() override {}` or `int bar() const override { return {}; }`).
    fn override_inline_declaration(&self, class: SymbolId, m: SymbolId) -> Option<String> {
        let decl = self.override_declaration(class, m)?;
        let sig = decl.strip_suffix(';')?;
        let db = &self.idx.db;
        let s = *db.symbol(m);
        let text = self.texts.text(db.file_path(m))?;
        let slice = text.as_str().get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(slice);
        let (name0, _) = db.name_range(m);
        let rel0 = name0.checked_sub(s.extent_start)?;
        let name_tok = toks.iter().position(|t| t.start == rel0)?;
        let body = if is_void_return(&toks, slice, name_tok) { "{}" } else { "{ return {}; }" };
        Some(format!("{sig} {body}"))
    }

    /// Formats `m` as an out-of-line `.cpp` definition stub (`Ret Class::foo(params) const {\n}`).
    fn override_cpp_definition(&self, class: SymbolId, m: SymbolId, target: usize, offset: u32) -> Option<String> {
        let db = &self.idx.db;
        let s = *db.symbol(m);
        let text = self.texts.text(db.file_path(m))?;
        let slice = text.as_str().get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(slice);
        let (name0, name1) = db.name_range(m);
        let (rel0, rel1) = (name0.checked_sub(s.extent_start)?, name1.checked_sub(s.extent_start)?);
        let name_tok = toks.iter().position(|t| t.start == rel0)?;
        let lparen = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= rel1)?;
        let rparen = matching(&toks, lparen)?;
        let subst = self.base_arguments(class, s.parent?)?;
        let compound: Vec<bool> = subst
            .iter()
            .map(|(_, a)| a.contains(['*', '&', '(', '[']) || a.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| matches!(w, "const" | "volatile")))
            .collect();
        let bad = std::cell::Cell::new(false);
        let mut e = Emitter::new(slice);
        let emit = |e: &mut Emitter, i: usize| {
            let t = &toks[i];
            let scoped = i > 0 && matches!(toks[i - 1].kind, K::ColonColon | K::Dot | K::Arrow);
            match subst.iter().position(|(p, _)| t.kind == K::Ident && !scoped && t.text(slice) == p) {
                Some(n) => {
                    let touches = |k: Option<&Token>, paren: bool| {
                        k.is_some_and(|k| matches!(k.kind, K::Star | K::Amp | K::AmpAmp | K::LBracket) || (paren && k.kind == K::LParen) || matches!(k.text(slice), "const" | "volatile"))
                    };
                    if compound[n] && (touches(toks.get(i.wrapping_sub(1)).filter(|_| i > 0), false) || touches(toks.get(i + 1), true)) {
                        bad.set(true);
                    }
                    e.tok_as(t, &subst[n].1)
                }
                None => e.tok(t),
            }
        };

        // Determine class qualifier needed at `offset` in `target`.
        let open_ns: Vec<String> = self
            .idx
            .file_symbols(target)
            .filter(|&n| db.symbol(n).kind == SymbolKind::Namespace && db.symbol(n).extent_start <= offset && offset < db.symbol(n).extent_end)
            .map(|n| db.qualified_name(n))
            .collect();
        let mut chain: Vec<SymbolId> = std::iter::successors(Some(class), |&c| db.symbol(c).parent).collect();
        chain.reverse();
        let mut parts: Vec<&str> = Vec::new();
        for &anc in &chain {
            let ak = db.symbol(anc).kind;
            if ak == SymbolKind::Namespace {
                let qn = db.qualified_name(anc);
                if open_ns.iter().any(|o| o == &qn || o.starts_with(&format!("{qn}::"))) {
                    continue;
                }
            }
            parts.push(db.name(anc));
        }
        let qual = format!("{}::", parts.join("::"));

        let last = toks.len();
        let mut i = 0usize;
        while i < name_tok {
            let t = &toks[i];
            if t.kind == K::LBracket && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
                i = (i + 2..last)
                    .find(|&j| toks[j].kind == K::RBracket && toks.get(j + 1).is_some_and(|n| n.kind == K::RBracket))
                    .map_or(last, |j| j + 2);
                continue;
            }
            if t.text(slice) == "virtual" {
                i += 1;
                continue;
            }
            emit(&mut e, i);
            i += 1;
        }
        let qual_name = format!("{qual}{}", toks[name_tok].text(slice));
        e.tok_as(&toks[name_tok], &qual_name);
        // Emit parameter list, stripping default arguments (`= ...`).
        e.tok(&toks[lparen]);
        let mut p = lparen + 1;
        let mut nest = 0i32;
        let mut angle = 0i32;
        let mut skipped_default = false;
        while p < rparen {
            let t = &toks[p];
            if t.kind == K::Eq && nest == 0 && angle == 0 {
                skipped_default = true;
                p += 1;
                while p < rparen {
                    match toks[p].kind {
                        K::LParen | K::LBracket | K::LBrace => nest += 1,
                        K::RParen | K::RBracket | K::RBrace => nest -= 1,
                        K::Lt if nest == 0 && super::implement::opens_angle(&toks, p, rparen) => angle += 1,
                        K::Gt if nest == 0 && angle > 0 => angle -= 1,
                        K::Comma if nest == 0 && angle == 0 => break,
                        _ => {}
                    }
                    p += 1;
                }
                continue;
            }
            match t.kind {
                K::LParen | K::LBracket | K::LBrace => nest += 1,
                K::RParen | K::RBracket | K::RBrace => nest -= 1,
                K::Lt if nest == 0 && super::implement::opens_angle(&toks, p, rparen) => angle += 1,
                K::Gt if nest == 0 && angle > 0 => angle -= 1,
                _ => {}
            }
            if skipped_default && t.kind == K::Comma {
                e.out.push(',');
                e.rejoin(t);
                skipped_default = false;
            } else {
                skipped_default = false;
                emit(&mut e, p);
            }
            p += 1;
        }
        if skipped_default {
            e.out.push(')');
            e.rejoin(&toks[rparen]);
        } else {
            e.tok(&toks[rparen]);
        }
        for k in rparen + 1..last {
            let t = &toks[k];
            if matches!(t.kind, K::Semi | K::Eq | K::LBrace) {
                break;
            }
            if !matches!(t.text(slice), "override" | "final") {
                emit(&mut e, k);
            }
        }
        if bad.get() {
            return None;
        }
        let body = if is_void_return(&toks, slice, name_tok) {
            "{\n}"
        } else {
            "{\n    return {};\n}"
        };
        Some(format!("{} {body}", e.out))
    }

    /// Counterpart `.cpp` file for a non-template class in a header, if one exists in the index.
    pub(super) fn class_target_cpp(&self, class: SymbolId) -> Option<usize> {
        let (db, idx) = (&self.idx.db, self.idx);
        let header = idx.file_index(db.file_path(class))?;
        if !is_header(&idx.files[header].path) || idx.files[header].is_tu {
            return None;
        }
        if self.record_chain(class).iter().any(|&r| db.symbol(r).flags.contains(SymbolFlags::TEMPLATE)) {
            return None;
        }
        let mut count: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        for &c in db.children(class) {
            if db.symbol(c).kind.is_callable() {
                for &d in self.idx.hier.out_of_line_defs(c) {
                    if let Some(f) = idx.file_index(db.file_path(d)).filter(|&f| f != header) {
                        *count.entry(f).or_default() += 1;
                    }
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

    /// Insertion offset at the end of `class`'s namespace (or EOF) in `target`.
    fn cpp_tail_offset(&self, class: SymbolId, target: usize, target_text: &str) -> u32 {
        let (db, idx) = (&self.idx.db, self.idx);
        let ns = std::iter::successors(Some(class), |&p| db.symbol(p).parent)
            .find(|&p| db.symbol(p).kind == SymbolKind::Namespace)
            .map(|p| db.qualified_name(p));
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
        block.unwrap_or(target_text.len() as u32)
    }

    fn collect_override_methods(&self, class: SymbolId) -> Vec<(SymbolId, String)> {
        let db = &self.idx.db;
        let missing = self.missing_pure_virtuals(class);
        if missing.is_empty() {
            return Vec::new();
        }
        let named_here: Vec<&str> = db.children(class).iter().filter(|&&c| db.symbol(c).kind == SymbolKind::Method).map(|&c| db.name(c)).collect();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for m in missing {
            let templated = db.symbol(m).parent.is_some_and(|p| db.symbol(p).flags.contains(SymbolFlags::TEMPLATE));
            if templated && named_here.contains(&db.name(m)) {
                continue;
            }
            if let Some(d) = self.override_declaration(class, m)
                && seen.insert(d.clone())
            {
                out.push((m, d));
            }
        }
        out
    }

    /// Title for overriding missing pure virtuals with inline empty bodies.
    pub fn override_pure_inline_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (_, class, _) = self.override_target_class(path, offset)?;
        let items = self.collect_override_methods(class);
        match items.len() {
            0 => None,
            1 => Some("Override 1 pure virtual method inline".to_string()),
            n => Some(format!("Override {n} pure virtual methods inline")),
        }
    }

    /// Overrides missing pure virtuals inline (`override {}` / `{ return {}; }`).
    pub fn override_pure_inline_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, text) = self.override_target_class(path, offset)?;
        let items = self.collect_override_methods(class);
        let decls: Vec<String> = items.iter().filter_map(|&(m, _)| self.override_inline_declaration(class, m)).collect();
        if decls.is_empty() {
            return None;
        }
        let cs = *db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text.as_str(), cs.extent_start)?;
        let block = format_class_public_block(&decls, &brace_indent, &member_indent, public, own_line);
        let title = match decls.len() {
            1 => "Override 1 pure virtual method inline".to_string(),
            n => format!("Override {n} pure virtual methods inline"),
        };
        let focus = Some(EditFocus { file: fi, edit_index: 0, utf8_offset: first_non_ws(&block) });
        Some(Implementation { title, inserts: vec![Insertion { file: fi, offset: ins_off as u32, text: block }], replaces: Vec::new(), focus })
    }

    /// Title for overriding missing pure virtuals out-of-line (declaration in `.h` + stubs in `.cpp`).
    pub fn override_pure_out_of_line_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (_, class, _) = self.override_target_class(path, offset)?;
        let target = self.class_target_cpp(class)?;
        let items = self.collect_override_methods(class);
        let fname = self.idx.files[target].path.rsplit('/').next().unwrap_or("");
        match items.len() {
            0 => None,
            1 => Some(format!("Override 1 pure virtual method in {fname}")),
            n => Some(format!("Override {n} pure virtual methods in {fname}")),
        }
    }

    /// Overrides missing pure virtuals out-of-line (declares in `.h` + defines empty stubs in `.cpp`).
    pub fn override_pure_out_of_line_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, text) = self.override_target_class(path, offset)?;
        let target = self.class_target_cpp(class)?;
        let items = self.collect_override_methods(class);
        if items.is_empty() {
            return None;
        }
        let target_text = self.texts.text(&self.idx.files[target].path)?;
        let target_str = target_text.as_str();
        let tail_off = self.cpp_tail_offset(class, target, target_str);
        let mut decls = Vec::new();
        let mut defs = Vec::new();
        for &(m, ref d) in &items {
            if let Some(def) = self.override_cpp_definition(class, m, target, tail_off) {
                decls.push(d.clone());
                defs.push(def);
            }
        }
        if decls.is_empty() {
            return None;
        }
        let cs = *db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text.as_str(), cs.extent_start)?;
        let h_block = format_class_public_block(&decls, &brace_indent, &member_indent, public, own_line);

        let before = &target_str[..tail_off as usize];
        let newlines = before.bytes().rev().take_while(|&b| b == b'\n').count();
        let opens_block = before.trim_end().ends_with('{');
        let pre = if tail_off == 0 || opens_block { 0 } else { 2usize.saturating_sub(newlines) };
        let cpp_block = format!("{}{}\n", "\n".repeat(pre), defs.join("\n\n"));

        let fname = self.idx.files[target].path.rsplit('/').next().unwrap_or("");
        let title = match decls.len() {
            1 => format!("Override 1 pure virtual method in {fname}"),
            n => format!("Override {n} pure virtual methods in {fname}"),
        };
        let focus = Some(EditFocus { file: target, edit_index: 0, utf8_offset: first_non_ws(&cpp_block) });
        Some(Implementation {
            title,
            inserts: vec![
                Insertion { file: fi, offset: ins_off as u32, text: h_block },
                Insertion { file: target, offset: tail_off, text: cpp_block },
            ],
            replaces: Vec::new(),
            focus,
        })
    }

    /// True if `offset` sits on `class`'s header (between `class`/`struct` and `{`), not inside its body.
    fn on_class_header(&self, class: SymbolId, text: &str, offset: u32) -> bool {
        let cs = self.idx.db.symbol(class);
        if offset < cs.extent_start || offset >= cs.extent_end {
            return false;
        }
        let toks = sig_tokens(text);
        let first = toks.partition_point(|t| t.start < cs.extent_start);
        let Some(open) = (first..toks.len()).find(|&i| toks[i].kind == K::LBrace) else { return false };
        offset <= toks[open].start
    }

    /// Inherited non-pure, non-final virtual methods not yet overridden in `class`, nearest base first (capped).
    fn overridable_virtuals(&self, class: SymbolId) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let mut chain = vec![class];
        hier.all_bases(class, &mut chain);
        if chain.len() <= 1 {
            return Vec::new();
        }
        let named_here: Vec<&str> = db.children(class).iter().filter(|&&c| db.symbol(c).kind == SymbolKind::Method).map(|&c| db.name(c)).collect();
        let mut out = Vec::new();
        let mut seen_sigs = std::collections::HashSet::new();
        for &base in &chain[1..] {
            let mut members: Vec<SymbolId> = db
                .children(base)
                .iter()
                .copied()
                .filter(|&m| {
                    let s = db.symbol(m);
                    s.kind == SymbolKind::Method
                        && s.flags.contains(SymbolFlags::VIRTUAL)
                        && !s.flags.contains(SymbolFlags::PURE)
                        && !s.flags.contains(SymbolFlags::DELETED)
                })
                .collect();
            members.sort_by_key(|&m| db.symbol(m).extent_start);
            for m in members {
                // Skip if already overridden directly in `class` or marked `final` in an intermediate base.
                let already_in_class = db.symbol(m).family.is_some_and(|fam| {
                    hier.family(fam).iter().map(|&x| hier.canonical(x)).any(|x| db.symbol(x).parent == Some(class))
                });
                if already_in_class {
                    continue;
                }
                let templated = db.symbol(m).parent.is_some_and(|p| db.symbol(p).flags.contains(SymbolFlags::TEMPLATE));
                if templated && named_here.contains(&db.name(m)) {
                    continue;
                }
                // Check for `final` in declaration text.
                if let Some(mtext) = self.texts.text(db.file_path(m)) {
                    let ms = db.symbol(m);
                    if let Some(mslice) = mtext.as_str().get(ms.extent_start as usize..ms.extent_end as usize) {
                        if sig_tokens(mslice).iter().any(|t| t.text(mslice) == "final") {
                            continue;
                        }
                    }
                }
                if let Some(decl) = self.override_declaration(class, m)
                    && seen_sigs.insert(decl)
                {
                    out.push(m);
                    if out.len() >= 6 {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Previews for overriding inherited non-pure virtual methods when standing on a derived class header.
    pub fn override_virtuals_preview_at(&self, path: &str, offset: u32) -> Vec<VirtualOverridePreview> {
        let Some((_, class, text)) = self.override_target_class(path, offset) else { return Vec::new() };
        if !self.on_class_header(class, text.as_str(), offset) {
            return Vec::new();
        }
        let target = self.class_target_cpp(class);
        let fname = target.map(|t| self.idx.files[t].path.rsplit('/').next().unwrap_or(""));
        let db = &self.idx.db;
        let mut out = Vec::new();
        for m in self.overridable_virtuals(class) {
            let qname = db.qualified_name(m);
            out.push(VirtualOverridePreview {
                title: format!("Override '{qname}' inline"),
                method_id: m.index() as u32,
                inline: true,
            });
            if let Some(fname) = fname {
                out.push(VirtualOverridePreview {
                    title: format!("Override '{qname}' in {fname}"),
                    method_id: m.index() as u32,
                    inline: false,
                });
            }
        }
        out
    }

    /// Single non-pure virtual override action (inline or out-of-line) for `method_id`.
    pub fn override_virtual_by_id(&self, path: &str, offset: u32, method_id: u32, inline: bool) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, text) = self.override_target_class(path, offset)?;
        if !self.on_class_header(class, text.as_str(), offset) {
            return None;
        }
        let m = self.overridable_virtuals(class).into_iter().find(|m| m.index() as u32 == method_id)?;
        let cs = *db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text.as_str(), cs.extent_start)?;
        let qname = db.qualified_name(m);
        if inline {
            let decl = self.override_inline_declaration(class, m)?;
            let block = format_class_public_block(&[decl], &brace_indent, &member_indent, public, own_line);
            let focus = Some(EditFocus { file: fi, edit_index: 0, utf8_offset: first_non_ws(&block) });
            Some(Implementation {
                title: format!("Override '{qname}' inline"),
                inserts: vec![Insertion { file: fi, offset: ins_off as u32, text: block }],
                replaces: Vec::new(),
                focus,
            })
        } else {
            let target = self.class_target_cpp(class)?;
            let decl = self.override_declaration(class, m)?;
            let target_text = self.texts.text(&self.idx.files[target].path)?;
            let target_str = target_text.as_str();
            let tail_off = self.cpp_tail_offset(class, target, target_str);
            let def = self.override_cpp_definition(class, m, target, tail_off)?;
            let h_block = format_class_public_block(&[decl], &brace_indent, &member_indent, public, own_line);

            let before = &target_str[..tail_off as usize];
            let newlines = before.bytes().rev().take_while(|&b| b == b'\n').count();
            let opens_block = before.trim_end().ends_with('{');
            let pre = if tail_off == 0 || opens_block { 0 } else { 2usize.saturating_sub(newlines) };
            let cpp_block = format!("{}{def}\n", "\n".repeat(pre));

            let fname = self.idx.files[target].path.rsplit('/').next().unwrap_or("");
            let focus = Some(EditFocus { file: target, edit_index: 0, utf8_offset: first_non_ws(&cpp_block) });
            Some(Implementation {
                title: format!("Override '{qname}' in {fname}"),
                inserts: vec![
                    Insertion { file: fi, offset: ins_off as u32, text: h_block },
                    Insertion { file: target, offset: tail_off, text: cpp_block },
                ],
                replaces: Vec::new(),
                focus,
            })
        }
    }

    /// All non-pure virtual override actions at `offset` (eager mode).
    pub fn override_virtuals_at(&self, path: &str, offset: u32) -> Vec<Implementation> {
        self.override_virtuals_preview_at(path, offset)
            .into_iter()
            .filter_map(|p| self.override_virtual_by_id(path, offset, p.method_id, p.inline))
            .collect()
    }
}
