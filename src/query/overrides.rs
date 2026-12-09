//! "Implement pure virtual methods": declares, inside a class, the inherited pure virtuals nothing implements yet.

use super::implement::{Emitter, line_start, matching, template_headers};
use super::{Implementation, Insertion, Query, sig_tokens};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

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
        let toks = sig_tokens(text);
        let first = toks.partition_point(|t| t.start < cs.extent_start);
        let open = (first..toks.len()).find(|&i| toks[i].kind == K::LBrace)?;
        let close = toks[matching(&toks, open)?].start as usize;

        // Access in force at the end of the body, and a member's indentation.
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
                K::Colon if depth == 1 && i > 0 && matches!(toks[i - 1].text(text), "public" | "private" | "protected") => public = toks[i - 1].text(text) == "public",
                _ => {}
            }
        }
        let close_line = line_start(text, close as u32) as usize;
        let own_line = text[close_line..close].trim().is_empty();
        let brace_indent = if own_line { &text[close_line..close] } else { "" };
        let member_indent = text[toks[open].start as usize..close].lines().skip(1).find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('}')).map(|l| &l[..l.len() - l.trim_start().len()]).unwrap_or("    ");
        let member_indent = if member_indent.len() > brace_indent.len() { member_indent.to_string() } else { format!("{brace_indent}    ") };

        let mut block = String::new();
        if !public {
            block.push_str(&format!("{brace_indent}public:\n"));
        }
        for d in &decls {
            block.push_str(&format!("{member_indent}{d}\n"));
        }
        let (offset, text) = if own_line { (close_line, block) } else { (close, format!("\n{block}")) };
        let title = match decls.len() {
            1 => "Implement 1 pure virtual method".to_string(),
            n => format!("Implement {n} pure virtual methods"),
        };
        Some(Implementation { title, inserts: vec![Insertion { file: fi, offset: offset as u32, text }], replaces: Vec::new() })
    }
}
