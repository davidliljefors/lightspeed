//! `textDocument/completion` and `textDocument/signatureHelp`.

use std::path::{Component, Path};

use hashbrown::{HashMap, HashSet};
use serde_json::{Value, json};

use crate::base::source::LineIndex;
use crate::lsp::convert::lsp_completion_kind;
use crate::lsp::{Overlay, Server};
use crate::pp::vfs::{normalize_path, path_key};
use crate::query::{LocalKind, Query};
use crate::symbols::{FamilyId, SymbolFlags, SymbolId, SymbolKind};
use crate::workspace::compile_commands::IncludeKind;
use crate::workspace::index::Index;

const COMPLETION_LIMIT: usize = 200;

/// Parsed `#include` / `#include_next` directive prefix ending at the cursor.
pub(in crate::lsp) struct IncludePrefix<'a> {
    /// `true` for `#include <...>`, `false` for `#include "..."`.
    pub angle: bool,
    /// Partial path written after `"` or `<` up to the cursor.
    pub partial: &'a str,
    /// Byte offset within the line where the leaf segment (after the last `/`, or right after `"`/`<`) starts.
    pub leaf_byte_in_line: usize,
}

/// Parses `#\s*include(?:_next)?\s*(?:"[^"]*|<[^>]*)$` on the line slice ending at the cursor.
pub(in crate::lsp) fn parse_include_prefix(before: &str) -> Option<IncludePrefix<'_>> {
    let s = before.trim_start_matches([' ', '\t']);
    let s = s.strip_prefix('#')?;
    let s = s.trim_start_matches([' ', '\t']);
    let s = s.strip_prefix("include_next").or_else(|| s.strip_prefix("include"))?;
    if s.as_bytes().first().is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let s = s.trim_start_matches([' ', '\t']);
    let (angle, partial) = if let Some(rest) = s.strip_prefix('"') {
        if rest.contains('"') {
            return None;
        }
        (false, rest)
    } else if let Some(rest) = s.strip_prefix('<') {
        if rest.contains('>') {
            return None;
        }
        (true, rest)
    } else {
        return None;
    };
    let partial_start = before.len() - partial.len();
    let leaf_in_partial = partial.rfind('/').map_or(0, |i| i + 1);
    Some(IncludePrefix { angle, partial, leaf_byte_in_line: partial_start + leaf_in_partial })
}

fn is_header_file(name: &str, is_system: bool) -> bool {
    match name.rsplit_once('.') {
        Some((_, ext)) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "h" | "hh" | "hpp" | "hxx" | "h++" | "inl" | "ipp" | "tpp" | "inc"
        ),
        None => is_system,
    }
}

fn prefix_matches_path(name: &str, prefix: &str) -> bool {
    if cfg!(windows) {
        name.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    } else {
        name.starts_with(prefix)
    }
}

fn is_safe_include_partial(partial: &str, angle: bool) -> bool {
    if partial.starts_with(['/', '\\']) {
        return false;
    }
    let b = partial.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return false;
    }
    for comp in Path::new(partial).components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => return false,
            Component::ParentDir if angle => return false,
            _ => {}
        }
    }
    true
}

pub(in crate::lsp) fn normalize_include_dir(dir: &str) -> String {
    let mut norm = dir.to_owned();
    normalize_path(&mut norm);
    // Strip non-root trailing `/` so `-I C:/inc/` and `-I C:/inc` deduplicate, while preserving `/` and `C:/`.
    while norm.len() > 1 && norm.ends_with('/') && !(norm.len() == 3 && norm.as_bytes()[1] == b':') {
        norm.pop();
    }
    norm
}

#[derive(PartialEq, Eq, Hash)]
enum OverloadKey {
    Family(FamilyId),
    Sig(u16, u32),
    Sym(SymbolId),
}

struct CompletionGroup<'a> {
    best: SymbolId,
    tier: u8,
    depth: u8,
    score: u16,
    name: &'a str,
    kind: SymbolKind,
    container: String,
    overloads: HashSet<OverloadKey>,
}

impl Server {
    pub(in crate::lsp) fn signature_help(&self, params: &Value) -> Option<Value> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let prev_label = (params["context"]["isRetrigger"].as_bool() == Some(true))
            .then(|| {
                let prev = &params["context"]["activeSignatureHelp"];
                let i = prev["activeSignature"].as_u64().unwrap_or(0) as usize;
                prev["signatures"].as_array()?.get(i)?["label"].as_str()
            })
            .flatten();
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let h = Query::new(idx, &overlay).signature_help_with(&path, text.as_str(), off, self.settings.max_signatures, prev_label)?;
        let more_note = (h.more > 0).then(|| format!("… +{} more overload{}", h.more, if h.more == 1 { "" } else { "s" }));
        let signatures: Vec<Value> = h
            .signatures
            .iter()
            .map(|s| {
                let mut v = json!({"label": s.label, "parameters": s.params.iter().map(|&(a, b)| json!({"label": [a, b]})).collect::<Vec<_>>()});
                let doc_val = match (&s.doc, &more_note) {
                    (Some(d), Some(m)) => Some(format!("{d}\n\n---\n{m}")),
                    (Some(d), None) => Some(d.clone()),
                    (None, Some(m)) => Some(m.clone()),
                    (None, None) => None,
                };
                if let Some(value) = doc_val {
                    v["documentation"] = json!({"kind": "markdown", "value": value});
                }
                v
            })
            .collect();
        let active_param = match h.signatures.get(h.active_signature) {
            Some(s) if s.variadic && !s.params.is_empty() && h.active_param >= s.params.len() => s.params.len() - 1,
            _ => h.active_param,
        };
        Some(json!({"signatures": signatures, "activeSignature": h.active_signature, "activeParameter": active_param}))
    }

    pub(in crate::lsp) fn completion(&self, params: &Value) -> Option<Value> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let src = text.as_str();
        let off_usize = (off as usize).min(src.len());
        let line_start = src[..off_usize].rfind('\n').map_or(0, |i| i + 1);
        if let Some(inc) = parse_include_prefix(&src[line_start..off_usize]) {
            return Some(self.complete_include(idx, &path, src, line_start, off, inc));
        }

        let b = src.as_bytes();
        let mut ps = off_usize;
        while ps > 0 && (b[ps - 1].is_ascii_alphanumeric() || b[ps - 1] == b'_' || b[ps - 1] >= 0x80) {
            ps -= 1;
        }
        let prefix = &src[ps..off_usize];
        let after_has_paren = src[off_usize..].bytes().find(|&c| c != b' ' && c != b'\t') == Some(b'(');
        let taking_addr = {
            let mut i = ps;
            loop {
                while i > 0 && (b[i - 1] == b' ' || b[i - 1] == b'\t') {
                    i -= 1;
                }
                if i >= 2 && &b[i - 2..i] == b"::" {
                    i -= 2;
                    while i > 0 && (b[i - 1] == b' ' || b[i - 1] == b'\t') {
                        i -= 1;
                    }
                    while i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] >= 0x80) {
                        i -= 1;
                    }
                } else {
                    break;
                }
            }
            i > 0 && b[i - 1] == b'&' && !(i >= 2 && b[i - 2] == b'&')
        };

        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let locals = q.locals_in_scope(&path, src, off, prefix);
        let (scored, truncated) = q.completions_scored(&path, src, off, COMPLETION_LIMIT);

        let overload_key = |id: SymbolId| -> OverloadKey {
            let canon = idx.hier.canonical(id);
            if let Some(fam) = idx.db.symbol(canon).family {
                OverloadKey::Family(fam)
            } else if let Some(sig) = idx.db.signature(canon) {
                OverloadKey::Sig(sig.arity, sig.hash)
            } else {
                OverloadKey::Sym(canon)
            }
        };
        let rank_of = |id: SymbolId, tier: u8, depth: u8, score: u16| {
            let f = idx.db.symbol(id).flags;
            (tier, depth, score, f.contains(SymbolFlags::DELETED), !f.contains(SymbolFlags::DEFINITION))
        };

        let mut groups: Vec<CompletionGroup<'_>> = Vec::new();
        // Record members merge across inheritance hierarchy (`Derived::f` + `Base::f`);
        // all non-record-member symbols (and tier-3 fallback) key by `(name, kind, container)`.
        let mut member_idx: HashMap<(&str, u8), usize> = HashMap::new();
        let mut container_idx: HashMap<(&str, u8, String), usize> = HashMap::new();

        for cand in scored {
            let id = cand.id;
            let tier = cand.tier;
            let depth = cand.depth;
            let score = cand.score;
            let sym = idx.db.symbol(id);
            let name = idx.db.name(id);
            let kind = sym.kind;
            let canon = idx.hier.canonical(id);
            let parent = idx.db.symbol(canon).parent;
            let is_record_member = parent.is_some_and(|p| idx.db.symbol(p).kind.is_record());
            let container = parent.map(|p| idx.db.qualified_name(p)).unwrap_or_default();

            let existing = if tier < 3 && is_record_member {
                member_idx.get(&(name, kind as u8)).copied()
            } else {
                container_idx.get(&(name, kind as u8, container.clone())).copied()
            };

            if let Some(gi) = existing {
                let g = &mut groups[gi];
                if kind.is_callable() {
                    g.overloads.insert(overload_key(id));
                }
                if rank_of(id, tier, depth, score) < rank_of(g.best, g.tier, g.depth, g.score) {
                    g.best = id;
                    g.tier = tier;
                    g.depth = depth;
                    g.score = score;
                    g.container = container;
                }
            } else {
                let mut overloads = HashSet::new();
                if kind.is_callable() {
                    overloads.insert(overload_key(id));
                }
                let gi = groups.len();
                if tier < 3 && is_record_member {
                    member_idx.insert((name, kind as u8), gi);
                } else {
                    container_idx.insert((name, kind as u8, container.clone()), gi);
                }
                groups.push(CompletionGroup { best: id, tier, depth, score, name, kind, container, overloads });
            }
        }

        let best_ids: Vec<SymbolId> = groups.iter().map(|g| g.best).collect();
        let summaries = q.summaries(&best_ids);

        let mut items: Vec<Value> = Vec::with_capacity(locals.len() + groups.len());
        let local_names: HashSet<String> = locals.iter().map(|l| l.name.clone()).collect();
        for l in locals {
            let (kind, desc, kind_pen) = match l.kind {
                LocalKind::Param => (6, "parameter", 0u16),
                LocalKind::Variable => (6, "local", 0u16),
                LocalKind::TemplateParam => (25, "template parameter", 20u16),
            };
            let match_pen = if prefix.is_empty() || l.name.starts_with(prefix) { 0u16 } else { 10u16 };
            let local_score = kind_pen + match_pen;
            items.push(json!({
                "label": l.name,
                "kind": kind,
                "detail": l.detail,
                "labelDetails": {"description": desc},
                "sortText": format!("0_00_{:03}_{}", local_score, l.name.to_ascii_lowercase()),
            }));
        }
        for (g, summary) in groups.into_iter().zip(summaries) {
            if g.tier == 3 && g.kind == SymbolKind::Variable && g.container.is_empty() && local_names.contains(g.name) {
                continue;
            }
            let mut detail = summary.unwrap_or_else(|| g.container.clone());
            let extra = g.overloads.len().saturating_sub(1);
            if extra > 0 {
                let suffix = if extra == 1 { " (+1 overload)".to_owned() } else { format!(" (+{extra} overloads)") };
                detail.push_str(&suffix);
            }
            let mut item = json!({
                "label": g.name,
                "kind": lsp_completion_kind(g.kind),
                "detail": detail,
                "labelDetails": {"description": g.container},
                "sortText": format!("{}_{:02}_{:03}_{}", g.tier, g.depth, g.score, g.name.to_ascii_lowercase()),
            });
            if !after_has_paren
                && !taking_addr
                && matches!(g.kind, SymbolKind::Function | SymbolKind::Method)
                && !g.name.starts_with("operator")
            {
                let canon = idx.hier.canonical(g.best);
                let zero_args = g.overloads.len() <= 1 && idx.db.signature(canon).is_some_and(|s| s.arity == 0);
                if zero_args {
                    item["insertText"] = json!(format!("{}()", g.name));
                    item["insertTextFormat"] = json!(1);
                } else {
                    item["insertText"] = json!(format!("{}($1)$0", g.name));
                    item["insertTextFormat"] = json!(2);
                }
            }
            items.push(item);
        }
        items.sort_by(|a, b| {
            let sa = a["sortText"].as_str().unwrap_or("");
            let sb = b["sortText"].as_str().unwrap_or("");
            sa.cmp(sb)
        });
        Some(json!({"isIncomplete": truncated, "items": items}))
    }

    fn complete_include(&self, idx: &Index, path: &str, src: &str, line_start: usize, off: u32, inc: IncludePrefix<'_>) -> Value {
        if !is_safe_include_partial(inc.partial, inc.angle) {
            return json!({"isIncomplete": false, "items": []});
        }
        let (subdir, leaf_prefix) = match inc.partial.rfind('/') {
            Some(i) => (&inc.partial[..i], &inc.partial[i + 1..]),
            None => ("", inc.partial),
        };

        let mut search_dirs: Vec<(String, IncludeKind)> = Vec::new();
        let mut seen_dirs: HashSet<u64> = HashSet::new();
        let mut add_dir = |dir: &str, kind: IncludeKind| {
            let norm = normalize_include_dir(dir);
            if !norm.is_empty() && seen_dirs.insert(path_key(&norm)) {
                search_dirs.push((norm, kind));
            }
        };

        if !inc.angle
            && let Some((dir, _)) = path.rsplit_once('/')
        {
            if dir.is_empty() {
                add_dir("/", IncludeKind::Quote);
            } else if dir.len() == 2 && dir.as_bytes()[1] == b':' {
                add_dir(&format!("{dir}/"), IncludeKind::Quote);
            } else {
                add_dir(dir, IncludeKind::Quote);
            }
        }

        let flags = idx
            .file_index(path)
            .and_then(|fi| idx.files[fi].flag_entry)
            .and_then(|e| idx.cdb.entries.get(e as usize))
            .or_else(|| idx.cdb.get(path))
            .map(|e| idx.cdb.flags(e));

        if let Some(flags) = flags {
            let order: &[IncludeKind] = if inc.angle {
                &[IncludeKind::Normal, IncludeKind::System]
            } else {
                &[IncludeKind::Quote, IncludeKind::Normal, IncludeKind::System]
            };
            for &want in order {
                for d in &flags.include_dirs {
                    if d.kind == want {
                        add_dir(&d.path, d.kind);
                    }
                }
            }
        }

        let li = LineIndex::new(src);
        let leaf_start = (line_start + inc.leaf_byte_in_line) as u32;
        let edit_range = Self::range_json(src, &li, (leaf_start, off));

        let mut seen_probed: HashSet<u64> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut entries: Vec<(String, bool)> = Vec::new();
        let mut is_incomplete = false;

        'dirs: for (base, kind) in search_dirs {
            let joined = if subdir.is_empty() {
                base
            } else {
                Path::new(&base).join(subdir).to_string_lossy().into_owned()
            };
            let dir_path = normalize_include_dir(&joined);
            if !seen_probed.insert(path_key(&dir_path)) {
                continue;
            }
            let (cached, dir_truncated) = self.inc_cache.list(&dir_path);
            if dir_truncated {
                is_incomplete = true;
            }
            for (name, is_dir) in cached.iter() {
                if !prefix_matches_path(name, leaf_prefix) {
                    continue;
                }
                if !*is_dir && !is_header_file(name, kind == IncludeKind::System) {
                    continue;
                }
                let dedup_key = if cfg!(windows) { name.to_ascii_lowercase() } else { name.clone() };
                if !seen_names.insert(dedup_key) {
                    continue;
                }
                if entries.len() >= COMPLETION_LIMIT {
                    is_incomplete = true;
                    break 'dirs;
                }
                entries.push((name.clone(), *is_dir));
            }
        }

        // Folders first (`0_`), then headers (`1_`), sorted alphabetically within each tier.
        entries.sort_unstable_by(|a, b| (!a.1).cmp(&!b.1).then_with(|| a.0.cmp(&b.0)));

        let items: Vec<Value> = entries
            .into_iter()
            .map(|(name, is_dir)| {
                let (label, kind, sort_text) = if is_dir {
                    (format!("{name}/"), 19, format!("0_{name}"))
                } else {
                    let sort_text = format!("1_{name}");
                    (name, 17, sort_text)
                };
                json!({
                    "label": label,
                    "kind": kind,
                    "sortText": sort_text,
                    "textEdit": {
                        "range": edit_range,
                        "newText": label,
                    },
                })
            })
            .collect();

        json!({"isIncomplete": is_incomplete, "items": items})
    }
}
