//! `textDocument/hover`.

use serde_json::{Value, json};

use crate::lsp::{Overlay, Server};
use crate::query::Query;

impl Server {
    pub(in crate::lsp) fn hover(&self, params: &Value) -> Option<Value> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        if let Some(link) = idx.include_links(&path).iter().find(|l| l.start <= off && off <= l.end) {
            return Some(json!({
                "contents": {"kind": "markdown", "value": format!("`{}`", link.path)},
                "range": self.now(&path)?.range(link.start, link.end)?,
            }));
        }
        let line_start = text.as_str()[..off as usize].rfind('\n').map_or(0, |i| i + 1);
        let line_slice = &text.as_str()[line_start..];
        let trimmed = line_slice.trim_start_matches([' ', '\t']);
        if let Some(after_hash) = trimmed.strip_prefix('#') {
            let kw = after_hash.trim_start().split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or("");
            if matches!(kw, "include" | "include_next" | "import") {
                let hash = (line_start + (line_slice.len() - trimmed.len())) as u32;
                if let Some((s, e)) = crate::workspace::index::include_name_span(text.as_str(), hash)
                    && s <= off
                    && off <= e
                {
                    return None;
                }
            }
        }
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let h = Query::new(idx, &overlay).hover(&path, text.as_str(), off)?;
        let mut md = format!("```cpp\n{}\n```\n", h.signature);
        let mut facts = h.kind.clone();
        if !h.container.is_empty() {
            facts = format!("{facts} in `{}`", h.container);
        }
        for n in &h.notes {
            facts.push_str(" · ");
            facts.push_str(n);
        }
        md.push_str(&facts);
        if let Some(doc) = &h.doc {
            md.push_str("\n\n---\n");
            md.push_str(doc);
        }
        if let Some(now) = self.now(&h.path)
            && let Some(line) = now.line(h.offset)
        {
            let file = h.path.rsplit('/').next().unwrap_or(&h.path);
            md.push_str(&format!("\n\n---\n`{file}:{}`", line + 1));
            if h.more > 0 {
                md.push_str(&format!(" (+{} other candidate{})", h.more, if h.more == 1 { "" } else { "s" }));
            }
        }
        Some(json!({
            "contents": {"kind": "markdown", "value": md},
            "range": self.now(&path)?.range(h.start, h.end)?,
        }))
    }
}
