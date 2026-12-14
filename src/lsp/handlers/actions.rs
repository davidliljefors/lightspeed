//! `textDocument/codeAction` and `codeAction/resolve`: refactorings that insert text
//! (implement a declaration, implement pure virtuals, move definition, add an include).

use serde_json::{Map, Value, json};

use crate::lsp::position::{path_to_uri, uri_to_path};
use crate::lsp::{Overlay, Server};
use crate::query::{Implementation, Insertion, Query};

fn kind_matches(kind: &str, filter: &str) -> bool {
    kind == filter || (!filter.is_empty() && kind.strip_prefix(filter).is_some_and(|r| r.starts_with('.')))
}

fn action_with_edit(title: &str, kind: &str, edit: Value, focus: Option<Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("title".to_string(), json!(title));
    obj.insert("kind".to_string(), json!(kind));
    obj.insert("edit".to_string(), edit);
    if let Some(f) = focus {
        obj.insert("focus".to_string(), f);
    }
    Value::Object(obj)
}

impl Server {
    /// Builds a `WorkspaceEdit` from per-file `(path, edits)` entries, emitting versioned
    /// `documentChanges` when the client advertises `workspace.workspaceEdit.documentChanges`.
    pub(in crate::lsp) fn workspace_edit_from_files(&self, files: Vec<(String, Vec<Value>)>) -> Value {
        if self.caps.workspace_edit_document_changes {
            let doc_changes: Vec<Value> = files
                .into_iter()
                .map(|(path, edits)| {
                    let version = self.docs.get(&crate::lsp::path_key(&path)).and_then(|d| d.version);
                    json!({
                        "textDocument": {"uri": path_to_uri(&path), "version": version},
                        "edits": edits,
                    })
                })
                .collect();
            json!({"documentChanges": doc_changes})
        } else {
            let mut changes: Map<String, Value> = Map::new();
            for (path, edits) in files {
                changes.insert(path_to_uri(&path), Value::Array(edits));
            }
            json!({"changes": changes})
        }
    }

    /// A `WorkspaceEdit` that inserts each of `inserts`; `None` when an edit in flight covers an insertion point.
    fn insertion_edit(&self, inserts: &[Insertion]) -> Option<(Value, Option<Value>)> {
        self.implementation_edit(&Implementation {
            title: String::new(),
            inserts: inserts.iter().map(|i| Insertion { file: i.file, offset: i.offset, text: i.text.clone() }).collect(),
            replaces: Vec::new(),
            focus: None,
        })
    }

    /// A `WorkspaceEdit` and optional `focus` object for every insertion and replacement of `imp`.
    fn implementation_edit(&self, imp: &Implementation) -> Option<(Value, Option<Value>)> {
        let idx = self.index.as_ref()?;
        let mut by_file: Vec<(usize, String, Vec<Value>)> = Vec::new();
        let edits = imp
            .inserts
            .iter()
            .map(|i| (i.file, i.offset, i.offset, &i.text))
            .chain(imp.replaces.iter().map(|r| (r.file, r.start, r.end, &r.text)));
        for (file, start, end, text) in edits {
            let path = &idx.files[file].path;
            let range = self.now(path)?.range(start, end)?;
            let edit_json = json!({"range": range, "newText": text});
            if let Some(entry) = by_file.iter_mut().find(|(f, _, _)| *f == file) {
                entry.2.push(edit_json);
            } else {
                by_file.push((file, path.clone(), vec![edit_json]));
            }
        }
        let focus = imp.focus.and_then(|f| {
            let entry = by_file.iter().find(|(file, _, _)| *file == f.file)?;
            (f.edit_index < entry.2.len()).then(|| {
                json!({
                    "uri": path_to_uri(&entry.1),
                    "editIndex": f.edit_index,
                    "utf8Offset": f.utf8_offset,
                })
            })
        });
        let files: Vec<(String, Vec<Value>)> = by_file.into_iter().map(|(_, p, e)| (p, e)).collect();
        Some((self.workspace_edit_from_files(files), focus))
    }

    pub(in crate::lsp) fn code_actions(&self, params: &Value) -> Option<Value> {
        let idx = self.index.as_ref()?;
        let wants = |kind: &str| {
            params["context"]["only"]
                .as_array()
                .is_none_or(|only| only.iter().filter_map(Value::as_str).any(|o| kind_matches(kind, o)))
        };
        let at = json!({"textDocument": params["textDocument"], "position": params["range"]["start"]});
        let (path, text, off) = self.cursor(&at)?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let mut actions = Vec::new();
        if self.caps.code_action_resolve {
            let uri = &params["textDocument"]["uri"];
            let pos = &params["range"]["start"];
            if wants("refactor.rewrite") {
                if let Some(title) = q.implementation_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "implement", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.override_pure_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "overridePure", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.override_pure_inline_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "overridePureInline", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.override_pure_out_of_line_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "overridePureOutOfLine", "uri": uri, "position": pos},
                    }));
                }
                for ov in q.override_virtuals_preview_at(&path, off) {
                    actions.push(json!({
                        "title": ov.title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "overrideVirtual", "uri": uri, "position": pos, "methodId": ov.method_id, "inline": ov.inline},
                    }));
                }
                if let Some(title) = q.move_definition_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "moveDefinition", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.expand_macro_preview_at(&path, text.as_str(), off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "expandMacro", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.fill_switch_cases_preview_at(&path, text.as_str(), off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "fillSwitchCases", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.generate_ctor_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "generateCtor", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.generate_accessors_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "generateAccessors", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.declare_in_header_preview_at(&path, off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "declareInHeader", "uri": uri, "position": pos},
                    }));
                }
                if let Some(title) = q.replace_auto_preview_at(&path, text.as_str(), off) {
                    actions.push(json!({
                        "title": title,
                        "kind": "refactor.rewrite",
                        "data": {"action": "replaceAuto", "uri": uri, "position": pos},
                    }));
                }
            }
            if wants("quickfix") {
                for fix in q.include_fix_previews_at(&path, text.as_str(), off) {
                    let (open, close) = if fix.angle { ('<', '>') } else { ('"', '"') };
                    actions.push(json!({
                        "title": format!("Add #include {open}{}{close}", fix.spelling),
                        "kind": "quickfix",
                        "data": {
                            "action": "addInclude",
                            "uri": uri,
                            "position": pos,
                            "header": fix.header,
                            "spelling": fix.spelling,
                            "angle": fix.angle,
                        },
                    }));
                }
            }
        } else {
            if wants("refactor.rewrite") {
                if let Some(imp) = q.implementation_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.override_pure_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.override_pure_inline_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.override_pure_out_of_line_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                for imp in q.override_virtuals_at(&path, off) {
                    if let Some((edit, focus)) = self.implementation_edit(&imp) {
                        actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                    }
                }
                if let Some(imp) = q.move_definition_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.expand_macro_at(&path, text.as_str(), off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.fill_switch_cases_at(&path, text.as_str(), off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.generate_ctor_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.generate_accessors_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.declare_in_header_at(&path, off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
                if let Some(imp) = q.replace_auto_at(&path, text.as_str(), off)
                    && let Some((edit, focus)) = self.implementation_edit(&imp)
                {
                    actions.push(action_with_edit(&imp.title, "refactor.rewrite", edit, focus));
                }
            }
            if wants("quickfix") {
                for fix in q.include_fixes_at(&path, text.as_str(), off) {
                    let ins = [Insertion { file: fix.file, offset: fix.offset, text: fix.text }];
                    if let Some((edit, focus)) = self.insertion_edit(&ins) {
                        let (open, close) = if fix.angle { ('<', '>') } else { ('"', '"') };
                        actions.push(action_with_edit(&format!("Add #include {open}{}{close}", fix.spelling), "quickfix", edit, focus));
                    }
                }
            }
        }
        Some(Value::Array(actions))
    }

    fn resolve_code_action_edit(&self, data: &Value, expected_title: Option<&str>) -> Option<(Value, Option<Value>)> {
        let idx = self.index.as_ref()?;
        let action = data["action"].as_str()?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let title_ok = |actual: &str| expected_title.is_none_or(|t| t == actual);
        match action {
            "implement" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.implementation_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "overridePure" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.override_pure_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "overridePureInline" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.override_pure_inline_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "overridePureOutOfLine" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.override_pure_out_of_line_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "overrideVirtual" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let method_id = data["methodId"].as_u64()? as u32;
                let inline = data["inline"].as_bool()?;
                let imp = q.override_virtual_by_id(&path, off, method_id, inline)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "moveDefinition" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.move_definition_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "expandMacro" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, text, off) = self.cursor(&at)?;
                let imp = q.expand_macro_at(&path, text.as_str(), off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "fillSwitchCases" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, text, off) = self.cursor(&at)?;
                let imp = q.fill_switch_cases_at(&path, text.as_str(), off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "generateCtor" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.generate_ctor_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "generateAccessors" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.generate_accessors_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "declareInHeader" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, _, off) = self.cursor(&at)?;
                let imp = q.declare_in_header_at(&path, off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "replaceAuto" => {
                let at = json!({"textDocument": {"uri": data["uri"]}, "position": data["position"]});
                let (path, text, off) = self.cursor(&at)?;
                let imp = q.replace_auto_at(&path, text.as_str(), off)?;
                title_ok(&imp.title).then(|| self.implementation_edit(&imp))?
            }
            "addInclude" => {
                let path = uri_to_path(data["uri"].as_str()?)?;
                let text = self.text_of(&path)?;
                let header = data["header"].as_str().filter(|s| !s.is_empty())?;
                let spelling = data["spelling"].as_str().filter(|s| !s.is_empty())?;
                let angle = data["angle"].as_bool()?;
                let fix = q.resolve_include_fix(&path, text.as_str(), header, spelling, angle)?;
                self.insertion_edit(&[Insertion { file: fix.file, offset: fix.offset, text: fix.text }])
            }
            _ => None,
        }
    }

    pub(in crate::lsp) fn code_action_resolve(&self, params: &Value) -> Option<Value> {
        if params.get("edit").is_some_and(Value::is_object) {
            return Some(params.clone());
        }
        let mut resolved = params.clone();
        if let Some(data) = params.get("data")
            && let Some((edit, focus)) = self.resolve_code_action_edit(data, params["title"].as_str())
            && let Some(obj) = resolved.as_object_mut()
        {
            obj.insert("edit".to_string(), edit);
            if let Some(f) = focus {
                obj.insert("focus".to_string(), f);
            }
        }
        Some(resolved)
    }
}
