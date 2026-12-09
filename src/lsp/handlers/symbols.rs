//! `textDocument/documentSymbol` and `workspace/symbol`.

use serde_json::{Value, json};

use crate::base::ids::Idx;
use crate::base::source::LineIndex;
use crate::lsp::convert::lsp_symbol_kind;
use crate::lsp::position::uri_to_path;
use crate::lsp::{Overlay, Server};
use crate::query::Query;
use crate::symbols::{SymbolFlags, SymbolId};

const WORKSPACE_SYMBOL_LIMIT: usize = 200;

impl Server {
    pub(in crate::lsp) fn document_symbols(&self, params: &Value) -> Option<Value> {
        let path = uri_to_path(params["textDocument"]["uri"].as_str()?)?;
        let idx = self.index.as_ref()?;
        let fi = idx.file_index(&path)?;
        if self.caps.hierarchical_document_symbol {
            return self.document_symbols_tree(fi, &path);
        }
        Some(self.symbol_infos(idx.file_symbols(fi)))
    }

    fn document_symbols_tree(&self, fi: usize, path: &str) -> Option<Value> {
        let idx = self.index.as_ref()?;
        let text = self.text_of(path)?;
        let li = LineIndex::new(text.as_str());
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let (a, b) = idx.files[fi].syms;
        let n = (b - a) as usize;
        struct Node {
            parent: Option<usize>,
            order: (u32, usize),
            sym: Value,
            children: Vec<((u32, usize), Value)>,
        }
        let mut nodes: Vec<Option<Node>> = Vec::with_capacity(n);
        for i in a..b {
            let id = SymbolId::from_usize(i as usize);
            let sym = idx.db.symbol(id);
            if sym.flags.contains(SymbolFlags::DEAD) {
                nodes.push(None);
                continue;
            }
            let raw_name = idx.db.name(id);
            let name = if raw_name.trim().is_empty() { "<anonymous>" } else { raw_name };
            let sel = q.symbol_name_range(id);
            let ext = (sym.extent_start.min(sel.0), sym.extent_end.max(sel.1));
            let mut obj = json!({
                "name": name,
                "kind": lsp_symbol_kind(sym.kind),
                "range": Self::range_json(text.as_str(), &li, ext),
                "selectionRange": Self::range_json(text.as_str(), &li, sel),
            });
            let canon = idx.hier.canonical(id);
            if canon != id
                && let Some(p) = idx.db.symbol(canon).parent
            {
                let detail = idx.db.qualified_name(p);
                if !detail.is_empty() {
                    obj["detail"] = Value::String(detail);
                }
            }
            let parent = sym.parent.and_then(|p| {
                let pi = p.index();
                (pi >= a as usize && pi < i as usize)
                    .then(|| pi - a as usize)
                    .filter(|&slot| nodes[slot].is_some())
            });
            nodes.push(Some(Node { parent, order: (ext.0, (i - a) as usize), sym: obj, children: Vec::new() }));
        }
        let mut roots: Vec<((u32, usize), Value)> = Vec::new();
        for slot in (0..n).rev() {
            let Some(mut node) = nodes[slot].take() else { continue };
            if !node.children.is_empty() {
                node.children.sort_unstable_by_key(|c| c.0);
                node.sym["children"] = Value::Array(node.children.into_iter().map(|c| c.1).collect());
            }
            match node.parent {
                Some(p) => nodes[p].as_mut().unwrap().children.push((node.order, node.sym)),
                None => roots.push((node.order, node.sym)),
            }
        }
        roots.sort_unstable_by_key(|r| r.0);
        Some(Value::Array(roots.into_iter().map(|r| r.1).collect()))
    }

    pub(in crate::lsp) fn workspace_symbols(&self, params: &Value) -> Result<Option<Value>, String> {
        let Some(q) = params["query"].as_str() else { return Ok(None) };
        let Some(idx) = self.index.as_ref() else { return Ok(None) };
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let cancel = self.cancel_check();
        let hits = Query::new(idx, &overlay).with_cancel(&cancel).search_symbols(q, WORKSPACE_SYMBOL_LIMIT);
        if cancel() {
            return Err(super::super::CANCELLED.into());
        }
        Ok(Some(self.symbol_infos(hits)))
    }
}
