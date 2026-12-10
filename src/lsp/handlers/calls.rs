//! Call hierarchy: `prepareCallHierarchy`, `callHierarchy/incomingCalls` and `callHierarchy/outgoingCalls`.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::lsp::convert::lsp_symbol_kind;
use crate::lsp::position::path_to_uri;
use crate::lsp::{Now, Overlay, Server};
use crate::query::{CallSite, Query};
use crate::symbols::SymbolId;

impl Server {
    /// `CallHierarchyItem` for `id`; `None` when its text is being edited.
    fn call_item(&self, id: SymbolId) -> Option<Value> {
        let now = self.now(self.index.as_ref()?.db.file_path(id))?;
        self.call_item_in(id, &now)
    }

    /// [`Self::call_item`] given the current state of `id`'s file.
    fn call_item_in(&self, id: SymbolId, now: &Now) -> Option<Value> {
        let idx = self.index.as_ref()?;
        let (db, s) = (&idx.db, idx.db.symbol(id));
        let path = db.file_path(id);
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let name = Query::new(idx, &overlay).symbol_name_range(id);
        let ext = (s.extent_start.min(name.0), s.extent_end.max(name.1));
        Some(json!({
            "name": db.name(id),
            "kind": lsp_symbol_kind(s.kind),
            "detail": db.qualified_name(id),
            "uri": path_to_uri(path),
            "range": now.range(ext.0, ext.1)?,
            "selectionRange": now.range(name.0, name.1)?,
        }))
    }

    /// The function an item (or a cursor position) names, with the text and offset it was found at.
    fn call_subject(&self, params: &Value) -> Option<(String, crate::query::Text, u32)> {
        let item = params.get("item").unwrap_or(params);
        let at = if item.get("selectionRange").is_some() {
            json!({"textDocument": {"uri": item["uri"]}, "position": item["selectionRange"]["start"]})
        } else {
            params.clone()
        };
        self.cursor(&at)
    }

    pub(in crate::lsp) fn prepare_call_hierarchy(&self, params: &Value) -> Option<Value> {
        let idx = self.index.as_ref()?;
        let (path, text, off) = self.cursor(params)?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let id = Query::new(idx, &overlay).call_target(&path, text.as_str(), off)?;
        Some(Value::Array(self.call_item(id).into_iter().collect()))
    }

    pub(in crate::lsp) fn call_hierarchy_step(&self, params: &Value, incoming: bool) -> Result<Option<Value>, String> {
        let Some(idx) = self.index.as_ref() else { return Ok(None) };
        let Some((path, text, off)) = self.call_subject(params) else { return Ok(None) };
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let cancel = self.cancel_check();
        let q = Query::new(idx, &overlay).with_cancel(&cancel);
        let subject = if incoming { None } else { q.call_target(&path, text.as_str(), off) };
        let sites: Vec<CallSite> = if incoming {
            q.incoming_calls(&path, text.as_str(), off, self.settings.certain_only)
        } else {
            let Some(s) = subject else { return Ok(None) };
            q.outgoing_calls(s)
        };
        if cancel() {
            return Err(crate::lsp::CANCELLED.into());
        }
        // One `Now` (text, line index and edit map) per file, however many sites it holds.
        let mut nows: HashMap<&str, Option<Now>> = HashMap::new();
        let mut out = Vec::new();
        for site in sites {
            // Outgoing ranges are in the function the request is about; incoming ones are in the caller.
            let ranges_in = if incoming { idx.db.file_path(site.function) } else { idx.db.file_path(subject.unwrap()) };
            let Some(now) = nows.entry(ranges_in).or_insert_with(|| self.now(ranges_in)).as_ref() else { continue };
            let from_ranges: Vec<Value> = site.ranges.iter().filter_map(|&(a, b)| now.range(a, b)).collect();
            if from_ranges.is_empty() {
                continue;
            }
            let item_path = idx.db.file_path(site.function);
            let Some(now) = nows.entry(item_path).or_insert_with(|| self.now(item_path)).as_ref() else { continue };
            let Some(item) = self.call_item_in(site.function, now) else { continue };
            let key = if incoming { "from" } else { "to" };
            out.push(json!({ key: item, "fromRanges": from_ranges }));
        }
        Ok(Some(Value::Array(out)))
    }
}
