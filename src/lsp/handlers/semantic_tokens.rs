//! `textDocument/semanticTokens/{full,full/delta,range}`.

use serde_json::{Value, json};

use crate::lsp::{Overlay, Server};
use crate::lsp::position::{offset_to_position, position_to_offset, uri_to_path};
use crate::pp::vfs::path_key;
use crate::query::{Query, SemTok};
use crate::base::source::LineIndex;

/// Encodes tokens into LSP relative semantic-token quintuples, clamping multiline spans to a single line
/// and dropping zero-length, overlapping, or out-of-order tokens.
pub(in crate::lsp) fn encode_semantic_tokens(text: &str, li: &LineIndex, toks: &[SemTok]) -> Vec<u32> {
    let mut data = Vec::with_capacity(toks.len() * 5);
    let (mut pl, mut pc, mut prev_end) = (0u32, 0u32, 0u32);
    let text_len = text.len() as u32;
    let bytes = text.as_bytes();
    for &t in toks {
        if t.start >= text_len {
            continue;
        }
        let (line, col) = offset_to_position(text, li, t.start);
        let line_start = li.line_start(line as usize).unwrap_or(0);
        let mut line_end = li.line_start(line as usize + 1).unwrap_or(text_len);
        while line_end > line_start && matches!(bytes[line_end as usize - 1], b'\n' | b'\r') {
            line_end -= 1;
        }
        if t.start >= line_end {
            continue;
        }
        let end_off = t.start.saturating_add(t.len).min(line_end);
        let end_col = offset_to_position(text, li, end_off).1;
        let len = end_col.saturating_sub(col);
        if len == 0 || line < pl || (line == pl && col < prev_end) {
            continue;
        }
        data.extend([line - pl, if line == pl { col - pc } else { col }, len, t.ty as u32, t.mods as u32]);
        (pl, pc, prev_end) = (line, col, col + len);
    }
    data
}

impl Server {
    /// Encoded token data for the document (or the requested range of it).
    pub(in crate::lsp) fn semantic_data(&self, params: &Value, ranged: bool) -> Result<Option<(String, Vec<u32>)>, String> {
        let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return Ok(None) };
        let Some(text) = self.text_of(&path) else { return Ok(None) };
        let text = text.as_str();
        let Some(idx) = self.index.as_ref() else { return Ok(None) };
        let li = LineIndex::new(text);
        let range = ranged.then(|| {
            let at = |p: &Value| position_to_offset(text, &li, p["line"].as_u64().unwrap_or(0) as u32, p["character"].as_u64().unwrap_or(0) as u32);
            (at(&params["range"]["start"]), at(&params["range"]["end"]))
        });
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let cancel = self.cancel_check();
        let toks = Query::new(idx, &overlay).with_cancel(&cancel).semantic_tokens(&path, text, range);
        if cancel() {
            return Err(crate::lsp::CANCELLED.into());
        }
        let data = encode_semantic_tokens(text, &li, &toks);
        Ok(Some((path, data)))
    }

    pub(in crate::lsp) fn semantic_tokens(&self, params: &Value, ranged: bool) -> Result<Option<Value>, String> {
        let Some((path, data)) = self.semantic_data(params, ranged)? else { return Ok(None) };
        if ranged {
            return Ok(Some(json!({"data": data})));
        }
        let id = self.sem.next_id();
        let reply = json!({"resultId": id.to_string(), "data": data});
        self.sem.docs.lock().unwrap().insert(path_key(&path), (id, data));
        Ok(Some(reply))
    }

    /// Answers with the single splice that turns the previous token array into the new one,
    /// or with the full data when the client's `previousResultId` is not the one we last sent.
    pub(in crate::lsp) fn semantic_tokens_delta(&self, params: &Value) -> Result<Option<Value>, String> {
        let Some((path, data)) = self.semantic_data(params, false)? else { return Ok(None) };
        let key = path_key(&path);
        let id = self.sem.next_id();
        let prev = params["previousResultId"].as_str().and_then(|s| s.parse::<u64>().ok());
        let mut cache = self.sem.docs.lock().unwrap();
        let reply = match cache.get(&key).filter(|(old_id, _)| Some(*old_id) == prev) {
            Some((_, old)) => {
                let prefix = old.iter().zip(&data).take_while(|(a, b)| a == b).count();
                let suffix = old[prefix..].iter().rev().zip(data[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
                let edits = if prefix == old.len() && prefix == data.len() {
                    json!([])
                } else {
                    json!([{"start": prefix, "deleteCount": old.len() - prefix - suffix, "data": &data[prefix..data.len() - suffix]}])
                };
                json!({"resultId": id.to_string(), "edits": edits})
            }
            None => json!({"resultId": id.to_string(), "data": data}),
        };
        cache.insert(key, (id, data));
        Ok(Some(reply))
    }
}
