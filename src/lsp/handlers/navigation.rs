//! definition, declaration, implementation, typeDefinition and references.

use serde_json::{Value, json};

use crate::lexer::{Keyword, Token, TokenKind as K, lex_into};
use crate::lsp::{Overlay, Server};
use crate::query::{LocalKind, Location, Query, identifier_at, origin_span_at};
use crate::symbols::{SymbolId, SymbolKind};

/// Whether `toks[idx]` on the LHS of an assignment is dereferenced (`*p = 1`, `**pp = 1`)
/// rather than a pointer declaration (`int* p = &x`, `const T* const p = &x`, `Vec<int>* p = &x`).
fn is_deref_lhs(toks: &[Token], text: &str, idx: usize) -> bool {
    let mut cur = idx;
    while cur >= 2 && toks[cur - 1].kind == K::ColonColon && toks[cur - 2].kind == K::Ident {
        cur -= 2;
    }
    if cur > 0 && toks[cur - 1].kind == K::ColonColon {
        cur -= 1;
    }
    let mut saw_star = false;
    while cur > 0 {
        let prev = toks[cur - 1];
        if prev.kind == K::Star {
            saw_star = true;
            cur -= 1;
        } else if matches!(prev.keyword, Keyword::Const | Keyword::Volatile) {
            cur -= 1;
        } else {
            break;
        }
    }
    if !saw_star {
        return false;
    }
    let Some(before) = cur.checked_sub(1).map(|i| toks[i]) else {
        return true;
    };
    let is_type_end = match before.kind {
        K::Gt => true,
        K::Ident if before.keyword == Keyword::None => true,
        K::Ident => matches!(
            before.text(text),
            "auto"
                | "bool"
                | "char"
                | "char8_t"
                | "char16_t"
                | "char32_t"
                | "double"
                | "float"
                | "int"
                | "long"
                | "short"
                | "signed"
                | "unsigned"
                | "void"
                | "wchar_t"
        ),
        _ => false,
    };
    !is_type_end
}

/// Conservative syntactic check for direct writes (`=`, compound assignment, `++`/`--`).
fn is_direct_write(toks: &[Token], text: &str, idx: usize) -> bool {
    if let Some(next) = toks.get(idx + 1) {
        // Postfix `++`/`--` binds tighter than unary `*` (`*p++` mutates `p`).
        if next.kind == K::Op && matches!(next.text(text), "++" | "--") {
            return true;
        }
        let is_assign = next.kind == K::Eq
            || (next.kind == K::Op
                && matches!(next.text(text), "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<="))
            // `>>=` lexes as two `Gt` tokens followed by `Eq` without intervening whitespace.
            || (next.kind == K::Gt
                && toks
                    .get(idx + 2)
                    .is_some_and(|g2| g2.kind == K::Gt && !g2.space_before())
                && toks
                    .get(idx + 3)
                    .is_some_and(|eq| eq.kind == K::Eq && !eq.space_before()));
        if is_assign {
            return !is_deref_lhs(toks, text, idx);
        }
    }
    // Prefix `++`/`--` writes this identifier only when it isn't the base of a postfix chain (`++s.x`, `++arr[i]`).
    if matches!(toks.get(idx + 1).map(|t| t.kind), Some(K::Dot | K::Arrow | K::LBracket | K::LParen | K::ColonColon)) {
        return false;
    }
    let mut cur = idx;
    while cur >= 2
        && matches!(toks[cur - 1].kind, K::Dot | K::Arrow | K::ColonColon)
        && toks[cur - 2].kind == K::Ident
    {
        cur -= 2;
    }
    if cur > 0 && toks[cur - 1].kind == K::ColonColon {
        cur -= 1;
    }
    cur > 0 && toks[cur - 1].kind == K::Op && matches!(toks[cur - 1].text(text), "++" | "--")
}

impl Server {
    pub(in crate::lsp) fn definition(&self, params: &Value) -> Option<Value> {
        if let Some((path, _text, off)) = self.cursor(params)
            && let Some(idx) = self.index.as_ref()
            && let Some(link) = idx.include_links(&path).iter().find(|l| l.start <= off && off <= l.end)
        {
            let zero = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}});
            let target_uri = crate::lsp::position::path_to_uri(&link.path);
            if self.caps.definition_link {
                let mut obj = json!({
                    "targetUri": target_uri,
                    "targetRange": zero.clone(),
                    "targetSelectionRange": zero,
                });
                if let Some(origin) = self.now(&path).and_then(|n| n.range(link.start, link.end)) {
                    obj["originSelectionRange"] = origin;
                }
                return Some(Value::Array(vec![obj]));
            }
            return Some(json!([{"uri": target_uri, "range": zero}]));
        }
        self.navigate(params, true, true, self.caps.definition_link, |q, p, t, o| {
            let defs = q.definition(p, t, o);
            if let [only] = defs.as_slice()
                && let Some(loc) = q.location(*only)
                && self.index.as_ref().and_then(|idx| idx.file_index(p)) == Some(loc.file as usize)
                && loc.start <= o
                && o <= loc.end
            {
                let decls = q.declarations(p, t, o);
                if !decls.is_empty() {
                    return decls;
                }
            }
            defs
        })
    }

    /// Shared body of the "go to ..." requests. Locals are not indexed symbols,
    /// so when `locals_here` the declaration of a local is the answer. With
    /// `stay_put`, a cursor already on the only answer gets no answer at all:
    /// editors react to "you are here" by launching a find-references search.
    pub(in crate::lsp) fn navigate(
        &self,
        params: &Value,
        locals_here: bool,
        stay_put: bool,
        link_support: bool,
        find: impl Fn(&Query, &str, &str, u32) -> Vec<SymbolId>,
    ) -> Option<Value> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        if locals_here && let Some(l) = q.local_at(&path, text.as_str(), off) {
            if stay_put && l.decl.0 <= off && off <= l.decl.1 {
                return Some(json!([]));
            }
            let uri = params["textDocument"]["uri"].as_str()?;
            let now = self.now(&path)?;
            let target_sel = now.range(l.decl.0, l.decl.1)?;
            if link_support {
                let target_range = now.range(l.decl_offset.min(l.decl.0), l.decl.1).unwrap_or_else(|| target_sel.clone());
                let mut link = json!({
                    "targetUri": uri,
                    "targetRange": target_range,
                    "targetSelectionRange": target_sel,
                });
                if let Some(origin) = now.range(l.hovered.0, l.hovered.1) {
                    link["originSelectionRange"] = origin;
                }
                return Some(Value::Array(vec![link]));
            }
            return Some(json!([{"uri": uri, "range": target_sel}]));
        }
        let pairs: Vec<(SymbolId, Location)> = find(&q, &path, text.as_str(), off).into_iter().filter_map(|s| q.location(s).map(|l| (s, l))).collect();
        if pairs.is_empty() {
            return Some(json!([]));
        }
        if stay_put && let [(_, only)] = pairs.as_slice() && idx.file_index(&path) == Some(only.file as usize) && only.start <= off && off <= only.end {
            return Some(json!([]));
        }
        if link_support {
            let origin = origin_span_at(text.as_str(), off).and_then(|(oa, ob)| self.now(&path)?.range(oa, ob));
            return Some(self.location_links_json(&pairs, origin));
        }
        let locs: Vec<Location> = pairs.into_iter().map(|(_, l)| l).collect();
        Some(self.locations_json(&locs))
    }

    pub(in crate::lsp) fn references(&self, params: &Value) -> Result<Option<Value>, String> {
        let include_decl = params["context"]["includeDeclaration"].as_bool().unwrap_or(true);
        if let Some((_, uses, _)) = self.local_ranges(params, include_decl) {
            let Some(uri) = params["textDocument"]["uri"].as_str() else { return Ok(None) };
            return Ok(Some(Value::Array(uses.into_iter().map(|r| json!({"uri": uri, "range": r})).collect())));
        }
        let Some((path, text, off)) = self.cursor(params) else { return Ok(None) };
        let Some(idx) = self.index.as_ref() else { return Ok(None) };
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let cancel = self.cancel_check();
        let q = Query::new(idx, &overlay).with_cancel(&cancel);
        let refs = q.symbol_refs(&path, text.as_str(), off);
        if cancel() {
            return Err(super::super::CANCELLED.into());
        }
        if let Some(r) = refs {
            let alive = r.targets.iter().any(|&t| {
                q.location(t).is_some_and(|l| self.now(&idx.files[l.file as usize].path).and_then(|n| n.range(l.start, l.end)).is_some())
            });
            if !alive {
                return Ok(Some(json!([])));
            }
            let mut locs = r.certain;
            if !self.settings.certain_only {
                locs.extend(r.uncertain);
                locs.sort_unstable();
            }
            if !include_decl {
                locs.retain(|loc| r.decls.binary_search_by(|d| (d.file, d.start).cmp(&(loc.file, loc.start))).is_err());
            }
            return Ok(Some(self.locations_json(&locs)));
        }
        if self.settings.certain_only {
            return Ok(Some(json!([])));
        }
        let Some((a, b)) = identifier_at(text.as_str(), off) else { return Ok(None) };
        let name = &text.as_str()[a as usize..b as usize];
        let locs = q.references(name);
        if cancel() {
            return Err(super::super::CANCELLED.into());
        }
        Ok(Some(self.locations_json(&locs)))
    }
    /// Every use of the symbol under the cursor in the same file.
    pub(in crate::lsp) fn document_highlight(&self, params: &Value) -> Option<Value> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let now = self.now(&path)?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let (classify, spans): (bool, Vec<(u32, u32)>) = if let Some(l) = q.local_at(&path, text.as_str(), off) {
            (matches!(l.kind, LocalKind::Param | LocalKind::Variable), l.uses)
        } else {
            let (kind, locs) = q.symbol_refs_in_file_with_kind(&path, text.as_str(), off)?;
            (matches!(kind, SymbolKind::Field | SymbolKind::Variable), locs.into_iter().map(|l| (l.start, l.end)).collect())
        };
        let toks = classify.then(|| {
            let mut v = Vec::with_capacity(text.as_str().len() / 6 + 16);
            lex_into(text.as_str(), &mut v);
            v
        });
        let items = spans
            .into_iter()
            .filter_map(|(a, b)| {
                let range = now.range(a, b)?;
                let kind = match toks.as_deref() {
                    Some(t) => {
                        if t.binary_search_by_key(&a, |tok| tok.start).ok().is_some_and(|i| is_direct_write(t, text.as_str(), i)) {
                            3
                        } else {
                            2
                        }
                    }
                    None => 1,
                };
                Some(json!({"range": range, "kind": kind}))
            })
            .collect();
        Some(Value::Array(items))
    }
    /// `textDocument/switchSourceHeader`: the URI of the partner file, or null.
    pub(in crate::lsp) fn switch_source_header(&self, params: &Value) -> Option<Value> {
        let uri = params["textDocument"]["uri"].as_str().or_else(|| params["uri"].as_str())?;
        let path = crate::lsp::position::uri_to_path(uri)?;
        let idx = self.index.as_ref()?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let other = Query::new(idx, &overlay).counterpart(&path)?;
        Some(json!(crate::lsp::position::path_to_uri(&other)))
    }}
