//! Code-generation refactorings:
//! - Fill missing `switch` cases for an enum
//! - Generate constructor from fields
//! - Generate getter and setter for a private/protected field
//! - Add missing declaration to header from an out-of-line `.cpp` definition
//! - Replace `auto` with its deduced explicit type

use std::collections::HashSet;

use super::implement::{Replacement, is_header, line_start, matching};
use super::overrides::{class_public_insertion, format_class_public_block};
use super::{Implementation, Insertion, Query, sig_tokens};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

/// Strip common C++ member prefixes/suffixes (`m_foo`, `mFoo`, `_foo`, `foo_`) to form a parameter name.
fn field_param_name(raw: &str) -> String {
    let s = raw
        .strip_prefix("m_")
        .or_else(|| raw.strip_prefix("s_"))
        .or_else(|| raw.strip_prefix('_'))
        .or_else(|| raw.strip_suffix('_'))
        .unwrap_or(raw);
    if s.is_empty() || s == raw {
        if raw.starts_with('m') && raw.len() > 1 && raw.as_bytes()[1].is_ascii_uppercase() {
            let mut chars = raw[1..].chars();
            if let Some(first) = chars.next() {
                return format!("{}{}", first.to_ascii_lowercase(), chars.as_str());
            }
        }
        format!("{raw}_")
    } else {
        s.to_string()
    }
}

/// Capitalize the first ASCII letter of a cleaned field name (`m_count` -> `Count`).
fn accessor_stem(raw: &str) -> String {
    let s = raw
        .strip_prefix("m_")
        .or_else(|| raw.strip_prefix("s_"))
        .or_else(|| raw.strip_prefix('_'))
        .or_else(|| raw.strip_suffix('_'))
        .unwrap_or(raw);
    let s = if s == raw && raw.starts_with('m') && raw.len() > 1 && raw.as_bytes()[1].is_ascii_uppercase() {
        &raw[1..]
    } else {
        s
    };
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => raw.to_string(),
    }
}

/// True for scalar/pointer types that are normally passed by value in C++.
fn pass_by_value(ty: &str) -> bool {
    let t = ty.trim();
    if t.ends_with('*') || t.ends_with('&') {
        return true;
    }
    let last = t.split_whitespace().last().unwrap_or("");
    matches!(
        last,
        "bool"
            | "char"
            | "signed"
            | "unsigned"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "size_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "f32"
            | "f64"
    )
}

/// Extracts the type string of a field symbol from its declaration text, or `None` if static/complex.
fn field_type_text(text: &str, extent_start: u32, name0: u32) -> Option<String> {
    let prefix = text.get(extent_start as usize..name0 as usize)?;
    let toks = sig_tokens(prefix);
    if toks.is_empty() {
        return None;
    }
    if toks.iter().any(|t| matches!(t.text(prefix), "static" | "constexpr" | "friend" | "typedef" | "using")) {
        return None;
    }
    let mut out = String::new();
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if t.kind == K::LBracket && toks.get(i + 1).is_some_and(|n| n.kind == K::LBracket) {
            i = (i + 2..toks.len())
                .find(|&j| toks[j].kind == K::RBracket && toks.get(j + 1).is_some_and(|n| n.kind == K::RBracket))
                .map_or(toks.len(), |j| j + 2);
            continue;
        }
        if matches!(t.text(prefix), "mutable" | "inline") {
            i += 1;
            continue;
        }
        let w = t.text(prefix);
        if !out.is_empty() && !matches!(t.kind, K::ColonColon | K::Lt | K::Gt | K::Comma) && !out.ends_with([':', '<', '(']) {
            out.push(' ');
        }
        out.push_str(w);
        i += 1;
    }
    let ty = out.trim().to_string();
    if ty.is_empty() { None } else { Some(ty) }
}

/// Access specifier in force at `target_offset` inside `class`'s body.
fn access_at(text: &str, class_extent_start: u32, target_offset: u32) -> &'static str {
    let toks = sig_tokens(text);
    let first = toks.partition_point(|t| t.start < class_extent_start);
    let Some(open) = (first..toks.len()).find(|&i| toks[i].kind == K::LBrace) else { return "private" };
    let mut access = if toks[first..open].iter().any(|t| t.text(text) == "struct") {
        "public"
    } else {
        "private"
    };
    let mut depth = 0i32;
    for i in open..toks.len() {
        let t = &toks[i];
        if t.start >= target_offset {
            break;
        }
        match t.kind {
            K::LBrace | K::LParen | K::LBracket => depth += 1,
            K::RBrace | K::RParen | K::RBracket => depth -= 1,
            K::Colon if depth == 1 && i > 0 => match toks[i - 1].text(text) {
                "public" => access = "public",
                "protected" => access = "protected",
                "private" => access = "private",
                _ => {}
            },
            _ => {}
        }
    }
    access
}

/// Returns `(switch_tok, lparen, rparen, lbrace, rbrace)` if `offset` sits on `switch` or inside `switch (...)`.
fn switch_header_at(toks: &[Token], text: &str, offset: u32) -> Option<(usize, usize, usize, usize, usize)> {
    // Find the nearest `switch` token at or before `offset`.
    let idx = toks.partition_point(|t| t.start <= offset);
    for i in (0..idx).rev() {
        let t = &toks[i];
        if t.text(text) == "switch" {
            let lparen = i + 1;
            if toks.get(lparen).map(|t| t.kind) != Some(K::LParen) {
                continue;
            }
            let rparen = matching(toks, lparen)?;
            let lbrace = rparen + 1;
            if toks.get(lbrace).map(|t| t.kind) != Some(K::LBrace) {
                continue;
            }
            let rbrace = matching(toks, lbrace)?;
            if offset >= t.start && offset <= toks[rparen].end() {
                return Some((i, lparen, rparen, lbrace, rbrace));
            }
            return None;
        }
        if matches!(t.kind, K::Semi | K::LBrace | K::RBrace) {
            break;
        }
    }
    None
}

impl Query<'_> {
    // -------------------------------------------------------------------------
    // 1. Fill missing `switch` cases for an enum
    // -------------------------------------------------------------------------

    fn missing_switch_cases(&self, path: &str, text: &str, offset: u32) -> Option<(usize, SymbolId, Vec<String>, usize, String, bool)> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let toks = sig_tokens(text);
        let (sw, lparen, rparen, lbrace, rbrace) = switch_header_at(&toks, text, offset)?;
        if lparen + 1 >= rparen {
            return None;
        }
        let scopes = self.scopes_at(Some(fi), offset);
        let enums = self.expr_enums_in(path, text, &toks, lparen + 1, rparen, &scopes);
        let enum_id = *enums.first()?;
        let mut enumerators: Vec<SymbolId> = db
            .children(enum_id)
            .iter()
            .copied()
            .filter(|&c| db.symbol(c).kind == SymbolKind::EnumConstant)
            .collect();
        enumerators.sort_by_key(|&c| db.symbol(c).extent_start);
        if enumerators.is_empty() {
            return None;
        }

        // Collect existing `case ...:` names at switch body depth 1, and locate `default:` if any.
        let mut handled: HashSet<String> = HashSet::new();
        let mut default_tok: Option<usize> = None;
        let mut depth = 0i32;
        let mut i = lbrace + 1;
        while i < rbrace {
            match toks[i].kind {
                K::LBrace => depth += 1,
                K::RBrace => depth -= 1,
                _ if depth == 0 && toks[i].text(text) == "case" => {
                    let mut j = i + 1;
                    let mut last_ident: Option<&str> = None;
                    while j < rbrace && toks[j].kind != K::Colon && toks[j].kind != K::Semi {
                        if toks[j].kind == K::Ident {
                            last_ident = Some(toks[j].text(text));
                        }
                        j += 1;
                    }
                    if let Some(name) = last_ident {
                        handled.insert(name.to_string());
                    }
                    i = j;
                }
                _ if depth == 0 && toks[i].text(text) == "default" && toks.get(i + 1).is_some_and(|n| n.kind == K::Colon) => {
                    if default_tok.is_none() {
                        default_tok = Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }

        let enum_name = db.name(enum_id);
        let is_scoped = self.texts.text(db.file_path(enum_id)).is_some_and(|et| {
            let es = db.symbol(enum_id);
            let slice = et.as_str().get(es.extent_start as usize..es.extent_end as usize).unwrap_or("");
            let etoks = sig_tokens(slice);
            etoks.windows(2).any(|w| w[0].text(slice) == "enum" && matches!(w[1].text(slice), "class" | "struct"))
        });

        let missing: Vec<String> = enumerators
            .into_iter()
            .map(|c| db.name(c))
            .filter(|n| !handled.contains(*n))
            .map(|n| if is_scoped { format!("{enum_name}::{n}") } else { n.to_string() })
            .collect();
        if missing.is_empty() {
            return None;
        }

        let sw_line = line_start(text, toks[sw].start) as usize;
        let sw_indent = &text[sw_line..toks[sw].start as usize];
        let sw_indent = if sw_indent.trim().is_empty() { sw_indent } else { "" };
        let anchor_tok = default_tok.unwrap_or(rbrace);
        let anchor_pos = toks[anchor_tok].start as usize;
        let anchor_line = line_start(text, anchor_pos as u32) as usize;
        let own_line = text[anchor_line..anchor_pos].trim().is_empty();
        let insert_off = if own_line { anchor_line } else { anchor_pos };
        Some((fi, enum_id, missing, insert_off, sw_indent.to_string(), own_line))
    }

    pub fn fill_switch_cases_preview_at(&self, path: &str, text: &str, offset: u32) -> Option<String> {
        let (_, _, missing, _, _, _) = self.missing_switch_cases(path, text, offset)?;
        Some(match missing.len() {
            1 => "Add 1 missing switch case".to_string(),
            n => format!("Add {n} missing switch cases"),
        })
    }

    pub fn fill_switch_cases_at(&self, path: &str, text: &str, offset: u32) -> Option<Implementation> {
        let (fi, _, missing, insert_off, sw_indent, own_line) = self.missing_switch_cases(path, text, offset)?;
        let case_indent = format!("{sw_indent}    ");
        let body_indent = format!("{sw_indent}        ");
        let mut block = String::new();
        for m in &missing {
            block.push_str(&format!("{case_indent}case {m}:\n{body_indent}break;\n"));
        }
        let ins_text = if own_line { block } else { format!("\n{block}") };
        let title = match missing.len() {
            1 => "Add 1 missing switch case".to_string(),
            n => format!("Add {n} missing switch cases"),
        };
        Some(Implementation {
            title,
            inserts: vec![Insertion { file: fi, offset: insert_off as u32, text: ins_text }],
            replaces: Vec::new(),
            focus: None,
        })
    }

    // -------------------------------------------------------------------------
    // 2. Generate constructor from fields
    // -------------------------------------------------------------------------

    fn ctor_candidate(&self, path: &str, offset: u32) -> Option<(usize, SymbolId, super::Text, Vec<(String, String)>)> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let class = idx
            .file_symbols(fi)
            .filter(|&id| {
                let s = db.symbol(id);
                if !s.kind.is_record() || !s.flags.contains(SymbolFlags::DEFINITION) {
                    return false;
                }
                let (n0, n1) = db.name_range(id);
                offset >= n0 && offset <= n1
            })
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        let text = self.texts.text(path)?;
        let text_str = text.as_str();
        let cs = db.symbol(class);
        if text_str.as_bytes().get(cs.extent_end.saturating_sub(1) as usize) != Some(&b'}') {
            return None;
        }
        // Skip if class already has a user-declared constructor taking parameters.
        let has_param_ctor = db.children(class).iter().any(|&c| {
            let s = db.symbol(c);
            if s.kind != SymbolKind::Constructor || s.flags.contains(SymbolFlags::DELETED) {
                return false;
            }
            let Some(slice) = text_str.get(s.extent_start as usize..s.extent_end as usize) else { return false };
            let toks = sig_tokens(slice);
            let Some(lp) = toks.iter().position(|t| t.kind == K::LParen) else { return false };
            let Some(rp) = matching(&toks, lp) else { return false };
            rp > lp + 1
        });
        if has_param_ctor {
            return None;
        }

        let mut fields: Vec<SymbolId> = db
            .children(class)
            .iter()
            .copied()
            .filter(|&c| db.symbol(c).kind == SymbolKind::Field && db.symbol(c).file == cs.file)
            .collect();
        fields.sort_by_key(|&c| db.symbol(c).extent_start);
        let mut out = Vec::new();
        for f in fields {
            let fs = db.symbol(f);
            let (fn0, _) = db.name_range(f);
            if let Some(ty) = field_type_text(text_str, fs.extent_start, fn0) {
                out.push((ty, db.name(f).to_string()));
            }
        }
        if out.is_empty() {
            return None;
        }
        Some((fi, class, text, out))
    }

    pub fn generate_ctor_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (_, class, _, _) = self.ctor_candidate(path, offset)?;
        Some(format!("Generate constructor for '{}'", self.idx.db.name(class)))
    }

    pub fn generate_ctor_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, text, fields) = self.ctor_candidate(path, offset)?;
        let class_name = db.name(class);
        let mut params = Vec::with_capacity(fields.len());
        let mut inits = Vec::with_capacity(fields.len());
        for (ty, fname) in &fields {
            let pname = field_param_name(fname);
            let param = if pass_by_value(ty) {
                format!("{ty} {pname}")
            } else {
                format!("const {ty}& {pname}")
            };
            params.push(param);
            inits.push(format!("{fname}({pname})"));
        }
        let ctor = format!("{class_name}({}) : {} {{}}", params.join(", "), inits.join(", "));
        let cs = db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text.as_str(), cs.extent_start)?;
        let block = format_class_public_block(&[ctor], &brace_indent, &member_indent, public, own_line);
        Some(Implementation {
            title: format!("Generate constructor for '{class_name}'"),
            inserts: vec![Insertion { file: fi, offset: ins_off as u32, text: block }],
            replaces: Vec::new(),
            focus: None,
        })
    }

    // -------------------------------------------------------------------------
    // 3. Generate getter and setter for a private/protected field
    // -------------------------------------------------------------------------

    fn accessor_candidate(&self, path: &str, offset: u32) -> Option<(usize, SymbolId, SymbolId, super::Text, String, String)> {
        let (db, idx) = (&self.idx.db, self.idx);
        let fi = idx.file_index(path)?;
        let field = idx
            .file_symbols(fi)
            .filter(|&id| {
                let s = db.symbol(id);
                if s.kind != SymbolKind::Field {
                    return false;
                }
                let (n0, n1) = db.name_range(id);
                offset >= n0 && offset <= n1
            })
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;
        let fs = db.symbol(field);
        let class = fs.parent.filter(|&p| db.symbol(p).kind.is_record())?;
        let cs = db.symbol(class);
        if !cs.flags.contains(SymbolFlags::DEFINITION) || cs.file != fs.file {
            return None;
        }
        let text = self.texts.text(path)?;
        let text_str = text.as_str();
        if text_str.as_bytes().get(cs.extent_end.saturating_sub(1) as usize) != Some(&b'}') {
            return None;
        }
        // Only offer getters/setters on private or protected fields.
        if access_at(text_str, cs.extent_start, fs.extent_start) == "public" {
            return None;
        }
        let (fn0, _) = db.name_range(field);
        let ty = field_type_text(text_str, fs.extent_start, fn0)?;
        let fname = db.name(field).to_string();
        let stem = accessor_stem(&fname);
        let getter = format!("get{stem}");
        let setter = format!("set{stem}");
        let already_exists = db.children(class).iter().any(|&c| {
            let n = db.name(c);
            db.symbol(c).kind == SymbolKind::Method && (n == getter || n == setter)
        });
        if already_exists {
            return None;
        }
        Some((fi, class, field, text, ty, fname))
    }

    pub fn generate_accessors_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (_, _, _, _, _, fname) = self.accessor_candidate(path, offset)?;
        Some(format!("Generate getter and setter for '{fname}'"))
    }

    pub fn generate_accessors_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (fi, class, _, text, ty, fname) = self.accessor_candidate(path, offset)?;
        let stem = accessor_stem(&fname);
        let by_val = pass_by_value(&ty);
        let getter = if by_val {
            format!("{ty} get{stem}() const {{ return {fname}; }}")
        } else {
            format!("const {ty}& get{stem}() const {{ return {fname}; }}")
        };
        let setter = if by_val {
            format!("void set{stem}({ty} value) {{ {fname} = value; }}")
        } else {
            format!("void set{stem}(const {ty}& value) {{ {fname} = value; }}")
        };
        let cs = db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(text.as_str(), cs.extent_start)?;
        let block = format_class_public_block(&[getter, setter], &brace_indent, &member_indent, public, own_line);
        Some(Implementation {
            title: format!("Generate getter and setter for '{fname}'"),
            inserts: vec![Insertion { file: fi, offset: ins_off as u32, text: block }],
            replaces: Vec::new(),
            focus: None,
        })
    }

    // -------------------------------------------------------------------------
    // 4. Add missing declaration to header from an out-of-line `.cpp` definition
    // -------------------------------------------------------------------------

    fn missing_header_decl(&self, path: &str, offset: u32) -> Option<(SymbolId, SymbolId, usize, String)> {
        let (db, idx) = (&self.idx.db, self.idx);
        if is_header(path) {
            return None;
        }
        let fi = idx.file_index(path)?;
        let text = self.texts.text(path)?;
        let text_str = text.as_str();
        let id = idx
            .file_symbols(fi)
            .filter(|&id| {
                let s = db.symbol(id);
                if !s.kind.is_callable()
                    || !s.flags.contains(SymbolFlags::DEFINITION)
                    || s.flags.contains(SymbolFlags::TEMPLATE)
                {
                    return false;
                }
                if idx.hier.canonical(id) != id {
                    return false;
                }
                let (_, n1) = db.name_range(id);
                offset >= s.extent_start && offset <= n1
            })
            .min_by_key(|&id| db.symbol(id).extent_end - db.symbol(id).extent_start)?;

        let s = db.symbol(id);
        let slice = text_str.get(s.extent_start as usize..s.extent_end as usize)?;
        let toks = sig_tokens(slice);
        let (name0, name1) = db.name_range(id);
        let (rel0, rel1) = (name0.checked_sub(s.extent_start)?, name1.checked_sub(s.extent_start)?);
        let name_tok = toks.iter().position(|t| t.start == rel0)?;
        if name_tok < 2 || toks[name_tok - 1].kind != K::ColonColon {
            return None;
        }
        // Extract the class qualifier immediately before `::name`.
        let class_tok = name_tok - 2;
        if toks[class_tok].kind != K::Ident {
            return None;
        }
        let class_name = toks[class_tok].text(slice);
        // Walk backwards over any enclosing `Ns::` qualifier to find start of qualifier chain.
        let mut qual_start = class_tok;
        while qual_start >= 2 && toks[qual_start - 1].kind == K::ColonColon && toks[qual_start - 2].kind == K::Ident {
            qual_start -= 2;
        }
        let qual_start_abs = s.extent_start + toks[qual_start].start;
        if offset < qual_start_abs || offset > name1 {
            return None;
        }

        // Find matching class definition in a header.
        let class = db
            .lookup(class_name)
            .iter()
            .copied()
            .find(|&c| {
                let cs = db.symbol(c);
                cs.kind.is_record()
                    && cs.flags.contains(SymbolFlags::DEFINITION)
                    && !cs.flags.contains(SymbolFlags::TEMPLATE)
                    && is_header(db.file_path(c))
            })?;
        let hfile = idx.file_index(db.file_path(class))?;

        let lparen = (name_tok..toks.len()).find(|&i| toks[i].kind == K::LParen && toks[i].start >= rel1)?;
        let rparen = matching(&toks, lparen)?;
        let lbrace = (rparen + 1..toks.len()).find(|&i| toks[i].kind == K::LBrace)?;

        // Reconstruct unqualified declaration: `<return type> <name>(<params>) <quals>;`.
        let ret = slice[..toks[qual_start].start as usize].trim();
        let sig_tail = slice[toks[name_tok].start as usize..toks[lbrace].start as usize].trim();
        // Strip constructor initializer list `: ...` if present.
        let sig_tail = if db.name(id) == class_name {
            sig_tail.split(':').next().unwrap_or(sig_tail).trim_end()
        } else {
            sig_tail
        };
        let decl = if ret.is_empty() {
            format!("{sig_tail};")
        } else {
            format!("{ret} {sig_tail};")
        };
        Some((id, class, hfile, decl))
    }

    pub fn declare_in_header_preview_at(&self, path: &str, offset: u32) -> Option<String> {
        let (id, class, hfile, _) = self.missing_header_decl(path, offset)?;
        let hname = self.idx.files[hfile].path.rsplit('/').next().unwrap_or("");
        Some(format!("Declare '{}::{}' in {hname}", self.idx.db.name(class), self.idx.db.name(id)))
    }

    pub fn declare_in_header_at(&self, path: &str, offset: u32) -> Option<Implementation> {
        let db = &self.idx.db;
        let (id, class, hfile, decl) = self.missing_header_decl(path, offset)?;
        let htext = self.texts.text(&self.idx.files[hfile].path)?;
        let cs = db.symbol(class);
        let (ins_off, brace_indent, member_indent, public, own_line) = class_public_insertion(htext.as_str(), cs.extent_start)?;
        let block = format_class_public_block(&[decl], &brace_indent, &member_indent, public, own_line);
        let hname = self.idx.files[hfile].path.rsplit('/').next().unwrap_or("");
        let focus = Some(super::implement::EditFocus {
            file: hfile,
            edit_index: 0,
            utf8_offset: super::implement::first_non_ws(&block),
        });
        Some(Implementation {
            title: format!("Declare '{}::{}' in {hname}", db.name(class), db.name(id)),
            inserts: vec![Insertion { file: hfile, offset: ins_off as u32, text: block }],
            replaces: Vec::new(),
            focus,
        })
    }

    // -------------------------------------------------------------------------
    // 5. Replace `auto` with explicit deduced type
    // -------------------------------------------------------------------------

    fn auto_replacement(&self, path: &str, text: &str, offset: u32) -> Option<(usize, u32, u32, String)> {
        let fi = self.idx.file_index(path)?;
        let toks = sig_tokens(text);
        let bytes = text.as_bytes();
        let off = (offset as usize).min(bytes.len());
        let line_start = bytes[..off].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = bytes[off..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| off + i);
        let lo = toks.partition_point(|t| (t.start as usize) < line_start);
        let hi = toks.partition_point(|t| (t.start as usize) < line_end);
        let mid = lo + toks[lo..hi].partition_point(|t| t.start <= offset);

        for idx in (lo..mid).rev().chain(mid..hi) {
            if toks[idx].text(text) == "auto"
                && let Some(res) = self.auto_replacement_at_tok(fi, path, text, &toks, idx)
            {
                return Some(res);
            }
        }
        None
    }

    fn auto_replacement_at_tok(
        &self,
        fi: usize,
        path: &str,
        text: &str,
        toks: &[crate::lexer::Token],
        idx: usize,
    ) -> Option<(usize, u32, u32, String)> {
        let auto_tok = &toks[idx];
        // Scan forward past cv-qualifiers / `*` / `&` / `&&` to find the variable name.
        let mut j = idx + 1;
        let mut explicit_stars = 0usize;
        while j < toks.len() {
            let t = &toks[j];
            if t.kind == K::Star {
                explicit_stars += 1;
                j += 1;
            } else if matches!(t.kind, K::Amp | K::AmpAmp) || matches!(t.text(text), "const" | "volatile") {
                j += 1;
            } else {
                break;
            }
        }
        let name_tok = toks.get(j)?;
        if name_tok.kind != K::Ident || name_tok.keyword != Keyword::None {
            return None;
        }
        // Must be a variable declaration (followed by `=`, `{`, `(`, or `:`), not a function `auto foo() -> ...`.
        let next = toks.get(j + 1)?;
        if !matches!(next.kind, K::Eq | K::LBrace | K::Colon) {
            return None;
        }
        let var_name = name_tok.text(text);
        let (base, ptr) = self.local_type_with_ptr(path, text, var_name, name_tok.start)?;
        if base.is_empty() || base == "auto" || base.contains("auto ") {
            return None;
        }
        let base = self.shorten_type_for_scope(fi, path, text, toks, idx, auto_tok.start, &base);
        let extra_stars = (ptr as usize).saturating_sub(explicit_stars);
        let rep = if extra_stars > 0 {
            format!("{base}{}", "*".repeat(extra_stars))
        } else {
            base
        };
        Some((fi, auto_tok.start, auto_tok.end(), rep))
    }

    fn shorten_type_for_scope(
        &self,
        fi: usize,
        path: &str,
        text: &str,
        toks: &[crate::lexer::Token],
        tok_idx: usize,
        offset: u32,
        ty: &str,
    ) -> String {
        let db = &self.idx.db;
        let mut prefixes: Vec<String> = self
            .scopes_at(Some(fi), offset)
            .into_iter()
            .map(|s| db.qualified_name(s))
            .filter(|q| !q.is_empty())
            .collect();
        let decls = self.scope_decls_at(path, toks, text, tok_idx, false);
        for n in decls.names {
            let trimmed = n.trim_start_matches("::");
            if !trimmed.is_empty() {
                prefixes.push(trimmed.to_string());
            }
        }
        prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        prefixes.dedup();
        shorten_qualified_type(ty, &prefixes)
    }

    pub fn replace_auto_preview_at(&self, path: &str, text: &str, offset: u32) -> Option<String> {
        let (_, _, _, rep) = self.auto_replacement(path, text, offset)?;
        Some(format!("Replace 'auto' with '{rep}'"))
    }

    pub fn replace_auto_at(&self, path: &str, text: &str, offset: u32) -> Option<Implementation> {
        let (fi, start, end, rep) = self.auto_replacement(path, text, offset)?;
        Some(Implementation {
            title: format!("Replace 'auto' with '{rep}'"),
            inserts: Vec::new(),
            replaces: vec![Replacement { file: fi, start, end, text: rep }],
            focus: None,
        })
    }
}

fn shorten_qualified_type(s: &str, prefixes: &[String]) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let is_id_start = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    let is_id_cont = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        let start = i;
        let mut j = i;
        let mut has_leading = false;
        if j + 2 < b.len() && b[j] == b':' && b[j + 1] == b':' && is_id_start(b[j + 2]) {
            has_leading = true;
            j += 2;
        }
        if j < b.len() && is_id_start(b[j]) {
            j += 1;
            while j < b.len() && is_id_cont(b[j]) {
                j += 1;
            }
            while j + 2 < b.len() && b[j] == b':' && b[j + 1] == b':' && is_id_start(b[j + 2]) {
                j += 2;
                while j < b.len() && is_id_cont(b[j]) {
                    j += 1;
                }
            }
            let raw = &s[start..j];
            let trimmed = if has_leading { &raw[2..] } else { raw };
            let mut shortened = trimmed;
            for p in prefixes {
                if let Some(rest) = trimmed.strip_prefix(p.as_str()).and_then(|r| r.strip_prefix("::"))
                    && !rest.is_empty()
                {
                    shortened = rest;
                    break;
                }
            }
            out.push_str(shortened);
            i = j;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}
