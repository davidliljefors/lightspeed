//! Message dispatch. Every request is one row in [`ROUTES`]: its method name, what to
//! answer while the index is still building, and the handler. Adding a request means
//! adding a row here, a handler in `handlers/`, and (for a standard feature) its
//! capability in [`capabilities`].

use serde_json::{Value, json};

use super::position::{apply_change, range_of, uri_to_path};
use super::transport::{error, respond};
use super::{Doc, PROGRESS_TOKEN, Server};
use crate::pp::vfs::path_key;

/// What a request answers while the index is still building (instead of an error popup).
#[derive(Clone, Copy)]
enum Pending {
    Null,
    EmptyList,
    EmptyCompletion,
    EchoParams,
    Busy,
}

/// `Err` becomes a JSON-RPC error (code -32803, "request failed").
type Handler = fn(&Server, &Value, &mut Vec<Value>) -> Result<Option<Value>, String>;

fn ok(v: Option<Value>) -> Result<Option<Value>, String> {
    Ok(v)
}

const ROUTES: &[(&str, Pending, Handler)] = &[
    ("textDocument/definition", Pending::Null, |s, p, _| ok(s.definition(p))),
    ("textDocument/declaration", Pending::Null, |s, p, _| ok(s.navigate(p, true, false, s.caps.declaration_link, |q, p, t, o| q.declarations(p, t, o)))),
    ("textDocument/implementation", Pending::Null, |s, p, _| ok(s.navigate(p, false, false, s.caps.implementation_link, |q, p, t, o| q.implementations(p, t, o)))),
    ("textDocument/typeDefinition", Pending::Null, |s, p, _| ok(s.navigate(p, false, false, s.caps.type_definition_link, |q, p, t, o| q.type_definitions(p, t, o)))),
    ("textDocument/references", Pending::EmptyList, |s, p, _| s.references(p)),
    ("textDocument/documentHighlight", Pending::EmptyList, |s, p, _| ok(s.document_highlight(p))),
    ("textDocument/switchSourceHeader", Pending::Null, |s, p, _| ok(s.switch_source_header(p))),
    ("textDocument/hover", Pending::Null, |s, p, _| ok(s.hover(p))),
    ("textDocument/signatureHelp", Pending::Null, |s, p, _| ok(s.signature_help(p))),
    ("textDocument/completion", Pending::EmptyCompletion, |s, p, _| ok(s.completion(p))),
    ("textDocument/documentSymbol", Pending::EmptyList, |s, p, _| ok(s.document_symbols(p))),
    ("textDocument/documentLink", Pending::EmptyList, |s, p, _| ok(s.document_links(p))),
    ("workspace/symbol", Pending::EmptyList, |s, p, _| s.workspace_symbols(p)),
    ("textDocument/prepareRename", Pending::Null, |s, p, _| ok(s.prepare_rename(p))),
    ("textDocument/rename", Pending::Busy, |s, p, out| {
        let (edit, warning) = s.rename(p)?;
        if let Some(w) = warning {
            out.push(json!({"jsonrpc": "2.0", "method": "window/showMessage", "params": {"type": 2, "message": w}}));
        }
        Ok(Some(edit))
    }),
    ("textDocument/prepareTypeHierarchy", Pending::Null, |s, p, _| ok(s.prepare_type_hierarchy(p))),
    ("typeHierarchy/supertypes", Pending::Null, |s, p, _| ok(s.type_hierarchy_step(p, false))),
    ("typeHierarchy/subtypes", Pending::Null, |s, p, _| ok(s.type_hierarchy_step(p, true))),
    ("lightspeed/inheritanceGraph", Pending::Null, |s, p, _| ok(s.inheritance_graph(p))),
    ("textDocument/codeAction", Pending::EmptyList, |s, p, _| ok(s.code_actions(p))),
    ("codeAction/resolve", Pending::EchoParams, |s, p, _| ok(s.code_action_resolve(p))),
    ("textDocument/prepareCallHierarchy", Pending::Null, |s, p, _| ok(s.prepare_call_hierarchy(p))),
    ("callHierarchy/incomingCalls", Pending::Null, |s, p, _| s.call_hierarchy_step(p, true)),
    ("callHierarchy/outgoingCalls", Pending::Null, |s, p, _| s.call_hierarchy_step(p, false)),
    ("lightspeed/findText", Pending::Null, |s, p, _| s.find_text(p)),
    ("textDocument/semanticTokens/full", Pending::Null, |s, p, _| s.semantic_tokens(p, false)),
    ("textDocument/semanticTokens/full/delta", Pending::Null, |s, p, _| s.semantic_tokens_delta(p)),
    ("textDocument/semanticTokens/range", Pending::Null, |s, p, _| s.semantic_tokens(p, true)),
];

fn capabilities() -> Value {
    json!({
        "positionEncoding": "utf-16",
        "textDocumentSync": {"openClose": true, "change": 2, "save": {}},
        "definitionProvider": true,
        "declarationProvider": true,
        "implementationProvider": true,
        "typeDefinitionProvider": true,
        "hoverProvider": true,
        "documentHighlightProvider": true,
        "typeHierarchyProvider": true,
        "callHierarchyProvider": true,
        "codeActionProvider": {"codeActionKinds": ["refactor.rewrite", "quickfix"], "resolveProvider": true},
        "renameProvider": {"prepareProvider": true},
        "referencesProvider": true,
        "completionProvider": {"triggerCharacters": [".", ":", ">", "\"", "<", "/"]},
        "signatureHelpProvider": {"triggerCharacters": ["(", ",", "{"], "retriggerCharacters": [","]},
        "documentSymbolProvider": true,
        "documentLinkProvider": {"resolveProvider": false},
        "semanticTokensProvider": {
            "legend": {"tokenTypes": crate::query::SEMANTIC_TYPES, "tokenModifiers": crate::query::SEMANTIC_MODIFIERS},
            "full": {"delta": true},
            "range": true,
        },
        "workspaceSymbolProvider": true,
    })
}

impl Server {
    /// Handles one message and logs its latency to stderr (shown in the
    /// editor's output panel). Set `LIGHTSPEED_QUIET` to silence it.
    pub fn handle(&mut self, msg: Value, out: &mut Vec<Value>) {
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        let is_request = msg.get("id").is_some();
        let t0 = std::time::Instant::now();
        self.dispatch(msg, out);
        let us = t0.elapsed().as_micros();
        if let Some(m) = method
            && (is_request || us >= 1000)
        {
            crate::log!("lightspeed: {m} {}.{:02} ms", us / 1000, us % 1000 / 10);
        }
    }

    fn dispatch(&mut self, msg: Value, out: &mut Vec<Value>) {
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else { return };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            (_, Some(id)) if self.shutdown => out.push(error(&id, -32600, "server is shut down")),
            ("initialize", Some(id)) => self.initialize(&id, &params, out),
            ("shutdown", Some(id)) => {
                self.shutdown = true;
                if let Some(idx) = self.index.as_mut() {
                    idx.wait_for_cache();
                }
                out.push(respond(&id, Value::Null));
            }
            ("exit", _) => self.exit_code = Some(i32::from(!self.shutdown)),
            ("initialized", _) => self.initialized(out),
            ("textDocument/didOpen", _) => self.did_open(&params, out),
            ("textDocument/didChange", _) => self.did_change(&params, out),
            ("textDocument/didSave", _) => self.did_save(&params, out),
            ("textDocument/didClose", _) => self.did_close(&params, out),
            ("lightspeed/setOverlayDeletions", _) => self.set_overlay_deletions(&params, out),
            ("workspace/didChangeConfiguration", _) => {
                if self.apply_settings(&params["settings"]) {
                    self.diag_cache.clear();
                    self.diag_pending.clear();
                    self.diag_due = None;
                    if self.diagnostics_mode().is_enabled() {
                        self.publish_all_diagnostics(out);
                    } else {
                        self.clear_all_diagnostics(out);
                    }
                }
            }
            (m, Some(id)) => self.request(m, &id, &params, out),
            _ => {}
        }
    }

    fn request(&mut self, method: &str, id: &Value, params: &Value, out: &mut Vec<Value>) {
        let route = ROUTES.iter().find(|r| r.0 == method);
        if self.index.is_none() {
            let reply = match (self.building.is_some(), route) {
                (true, Some(&(_, Pending::Null, _))) => respond(id, Value::Null),
                (true, Some(&(_, Pending::EmptyList, _))) => respond(id, json!([])),
                (true, Some(&(_, Pending::EmptyCompletion, _))) => respond(id, json!({"isIncomplete": true, "items": []})),
                (true, Some(&(_, Pending::EchoParams, _))) => respond(id, params.clone()),
                (true, Some(&(_, Pending::Busy, _))) => error(id, -32803, "Lightspeed is still indexing; try again in a moment"),
                _ => error(id, -32002, "server not initialized"),
            };
            out.push(reply);
            return;
        }
        if self.partial_index && matches!(method, "textDocument/rename" | "textDocument/prepareRename") {
            let reply = match route {
                Some(&(_, Pending::Busy, _)) => error(id, -32803, "Lightspeed is still indexing; try again in a moment"),
                _ => respond(id, Value::Null),
            };
            out.push(reply);
            return;
        }
        let _active = self.cancel.enter(id);
        if method == "textDocument/completion" && self.should_fast_reject_completion(params) {
            out.push(respond(id, json!({"isIncomplete": false, "items": []})));
            return;
        }
        if method == "textDocument/signatureHelp" && self.should_fast_reject_signature_help(params) {
            out.push(respond(id, Value::Null));
            return;
        }
        let defer = self.can_defer(method, params);
        self.apply(defer);
        if !defer {
            self.refresh_stale_target(params);
        }
        if matches!(method, "textDocument/documentLink" | "textDocument/definition" | "textDocument/hover")
            && let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path)
        {
            self.warm_doc_if_needed(&path);
        }
        if self.cancel.is_cancelled() {
            out.push(error(id, -32800, super::CANCELLED));
            return;
        }
        let Some(&(_, _, handler)) = route else {
            out.push(error(id, -32601, "method not found"));
            return;
        };
        let reply = match handler(self, params, out) {
            Ok(result) => respond(id, result.unwrap_or(Value::Null)),
            Err(msg) if msg == super::CANCELLED => error(id, -32800, &msg),
            Err(msg) => error(id, -32803, &msg),
        };
        // Files a whole-project scan found changed on disk (the watcher missed them) get re-indexed.
        if let Some(idx) = self.index.as_ref() {
            for mut p in idx.texts.take_drift() {
                crate::pp::vfs::normalize_path(&mut p);
                self.fs_dirty.insert(p);
            }
        }
        out.push(reply);
        if self.regions_dirty {
            self.regions_dirty = false;
            self.publish_all_inactive_regions(out);
            self.publish_all_diagnostics(out);
        }
    }

    fn initialize(&mut self, id: &Value, params: &Value, out: &mut Vec<Value>) {
        let root = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
            .or_else(|| params.get("rootPath").and_then(Value::as_str).map(str::to_owned))
            .or_else(|| params.pointer("/workspaceFolders/0/uri").and_then(Value::as_str).and_then(uri_to_path));
        // Index before replying so the first request never races the build
        // (unless indexing runs in the background, see `Server::background`).
        self.caps.progress = params["capabilities"]["window"]["workDoneProgress"].as_bool() == Some(true);
        self.caps.token_refresh = params["capabilities"]["workspace"]["semanticTokens"]["refreshSupport"].as_bool() == Some(true);
        let td = &params["capabilities"]["textDocument"];
        self.caps.hierarchical_document_symbol = td["documentSymbol"]["hierarchicalDocumentSymbolSupport"].as_bool() == Some(true);
        self.caps.definition_link = td["definition"]["linkSupport"].as_bool() == Some(true);
        self.caps.declaration_link = td["declaration"]["linkSupport"].as_bool() == Some(true);
        self.caps.implementation_link = td["implementation"]["linkSupport"].as_bool() == Some(true);
        self.caps.type_definition_link = td["typeDefinition"]["linkSupport"].as_bool() == Some(true);
        let ca = &td["codeAction"];
        self.caps.code_action_resolve = ca["dataSupport"].as_bool() == Some(true)
            && ca["resolveSupport"]["properties"].as_array().is_some_and(|p| p.iter().any(|v| v == "edit"));
        self.caps.workspace_edit_document_changes = params["capabilities"]["workspace"]["workspaceEdit"]["documentChanges"].as_bool() == Some(true);
        self.caps.apply_edit = params["capabilities"]["workspace"]["applyEdit"].as_bool() == Some(true);
        self.caps.inactive_regions = td["inactiveRegionsCapabilities"]["inactiveRegions"].as_bool() == Some(true);
        self.apply_settings(&params["initializationOptions"]);
        if let Some(w) = self.start_index(root.as_deref()) {
            out.push(json!({"jsonrpc": "2.0", "method": "window/showMessage", "params": {"type": 2, "message": w}}));
        }
        out.push(respond(
            id,
            json!({
                "capabilities": capabilities(),
                "serverInfo": {"name": "lightspeed", "version": env!("CARGO_PKG_VERSION")},
            }),
        ));
    }

    fn initialized(&mut self, out: &mut Vec<Value>) {
        if self.building.is_some() && self.caps.progress {
            self.progress_started = true;
            out.push(json!({"jsonrpc": "2.0", "id": PROGRESS_TOKEN, "method": "window/workDoneProgress/create", "params": {"token": PROGRESS_TOKEN}}));
            out.push(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": PROGRESS_TOKEN, "value": {
                "kind": "begin", "title": "Lightspeed indexing", "message": "starting", "percentage": 0,
            }}}));
        }
    }

    fn did_open(&mut self, params: &Value, out: &mut Vec<Value>) {
        let td = &params["textDocument"];
        if let (Some(uri), Some(text)) = (td["uri"].as_str(), td["text"].as_str())
            && let Some(path) = uri_to_path(uri)
        {
            let key = path_key(&path);
            let version = td["version"].as_i64();
            let doc = Doc::new(path.clone(), text, None, version);
            if !self.tombstones.contains_key(&key) {
                self.overlay.put(&path, doc.text.clone());
                if let Some(idx) = self.index.as_mut() {
                    let unchanged = idx
                        .file_index(&path)
                        .is_some_and(|i| idx.files[i].content_hash == crate::base::hash::hash_bytes(doc.text.as_bytes()));
                    if !unchanged {
                        idx.invalidate_path(&path);
                    }
                }
            }
            self.docs.insert(key, doc);
            self.diag_pending.remove(std::path::Path::new(&path));
            if self.building.is_some()
                && let Ok(mut open) = self.startup_open.lock()
            {
                open.insert(key, path.clone());
            }
            // Index on open so the first query doesn't pay for it; when the content
            if self.background {
                // Defer indexing/warming/diagnostics to the idle loop so a multi-file burst
                // (e.g. a 160-file rename opening unopened buffers) drains and reindexes in one parallel batch.
                if self.index.is_some() {
                    self.warm_pending.insert(key);
                }
                if self.diagnostics_mode().is_enabled() {
                    self.diag_pending.insert(std::path::PathBuf::from(&path));
                    self.diag_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(50));
                }
            } else {
                let _changed = self.apply_pending();
                if let Some(idx) = self.index.as_mut()
                    && !idx.has_inactive_regions(&path)
                    && let Some(d) = self.docs.get(&key)
                {
                    idx.warm(&d.path, &d.text);
                }
                if self.regions_dirty {
                    self.regions_dirty = false;
                    self.publish_all_inactive_regions(out);
                    self.publish_all_diagnostics(out);
                } else {
                    self.publish_inactive_regions(&path, out);
                    self.publish_diagnostics(&path, out);
                }
            }
        }
    }

    fn did_change(&mut self, params: &Value, out: &mut Vec<Value>) {
        let uri = params["textDocument"]["uri"].as_str().and_then(uri_to_path);
        let (Some(path), Some(changes)) = (uri, params["contentChanges"].as_array()) else { return };
        let key = path_key(&path);
        let old = self.docs.get(&key);
        let version = params["textDocument"]["version"].as_i64().or_else(|| old.and_then(|d| d.version));
        let mut dirty_lines = old.map(|d| d.dirty_lines.clone()).unwrap_or_default();
        let mut last_auto_replace = old.and_then(|d| d.last_auto_replace.clone());
        let mut trigger_line: Option<u32> = None;
        // Changes without a range replace everything; ranged ones apply in order on top of the buffer.
        let mut text: Option<String> = None;
        for c in changes {
            let Some(new) = c["text"].as_str() else { continue };
            match c.get("range").filter(|r| r.is_object()).map(range_of) {
                None => {
                    text = Some(new.to_owned());
                    dirty_lines.clear();
                    last_auto_replace = None;
                    trigger_line = None;
                }
                Some(Some(r)) => {
                    match text.as_mut() {
                        Some(t) => apply_change(t, r, new),
                        None => {
                            let Some(d) = old else { return };
                            let mut t = String::with_capacity(d.text.len() + new.len());
                            t.push_str(&d.text);
                            apply_change(&mut t, r, new);
                            text = Some(t);
                        }
                    }
                    let (sl, _sc, el, _ec) = r;
                    if sl == el
                        && last_auto_replace.as_ref().is_some_and(|(l, txt)| *l == sl && txt == new)
                    {
                        last_auto_replace = None;
                        continue;
                    }
                    last_auto_replace = None;
                    let added_newlines = new.bytes().filter(|&b| b == b'\n').count() as i64;
                    let removed_newlines = (el as i64) - (sl as i64);
                    let delta = added_newlines - removed_newlines;
                    let pure_newline = sl == el && is_pure_newline_trigger(new);
                    let semi = sl == el && new == ";";
                    if pure_newline || semi {
                        if dirty_lines.contains(&sl) {
                            trigger_line = Some(sl);
                        }
                        if delta != 0 {
                            shift_dirty_lines(&mut dirty_lines, el, delta);
                        }
                    } else {
                        if delta != 0 {
                            shift_dirty_lines(&mut dirty_lines, el, delta);
                        }
                        dirty_lines.retain(|&l| l < sl || l > el);
                        let end_dirty = (sl as i64 + added_newlines).max(sl as i64) as u32;
                        for l in sl..=end_dirty {
                            dirty_lines.insert(l);
                        }
                    }
                }
                // A range we cannot read: the buffer is no longer trustworthy, so keep it as it was.
                Some(None) => return,
            }
        }
        if let Some(text) = text {
            let indexed = old.and_then(|d| d.indexed.clone());
            if self.background && self.diagnostics_mode().is_enabled() {
                self.diag_pending.insert(std::path::PathBuf::from(&path));
                self.diag_due = Some(std::time::Instant::now() + super::session::DIAG_DEBOUNCE);
            }
            let mut doc = Doc::new(path.clone(), &text, indexed, version);
            doc.dirty_lines = dirty_lines;
            doc.last_auto_replace = last_auto_replace;
            if !self.tombstones.contains_key(&key) {
                self.overlay.put(&path, doc.text.clone());
                if let Some(idx) = self.index.as_mut() {
                    idx.invalidate_content(key);
                }
            }
            self.docs.insert(key, doc);
            if self.settings.auto_replace_auto
                && self.caps.apply_edit
                && self.index.is_some()
                && let Some(line) = trigger_line
            {
                self.try_auto_replace_auto(key, &path, line, out);
            }
        }
    }

    fn try_auto_replace_auto(&mut self, key: u64, path: &str, line: u32, out: &mut Vec<Value>) {
        let Some(line_start) = self.docs.get(&key).and_then(|d| {
            let (s, e) = line_byte_range(&d.text, line)?;
            d.text[s..e].contains("auto").then_some(s as u32)
        }) else {
            return;
        };
        self.apply_pending();
        let Some((text, version)) = self.docs.get(&key).map(|d| (d.text.clone(), d.version)) else {
            return;
        };
        let Some(idx) = self.index.as_ref() else {
            return;
        };
        let overlay = super::Overlay(&self.docs, Some(idx));
        let Some(imp) = crate::query::Query::new(idx, &overlay).replace_auto_at(path, &text, line_start) else {
            return;
        };
        let Some(rep) = imp.replaces.first() else {
            return;
        };
        let li = crate::base::source::LineIndex::new(&text);
        let (sl, sc) = super::position::offset_to_position(&text, &li, rep.start);
        let (el, ec) = super::position::offset_to_position(&text, &li, rep.end);
        let range = json!({
            "start": {"line": sl, "character": sc},
            "end": {"line": el, "character": ec},
        });
        let uri = super::position::path_to_uri(path);
        let edit_obj = json!({"range": range, "newText": rep.text});
        let edit = if self.caps.workspace_edit_document_changes {
            json!({
                "documentChanges": [{
                    "textDocument": {"uri": uri, "version": version},
                    "edits": [edit_obj],
                }]
            })
        } else {
            json!({"changes": {uri: [edit_obj]}})
        };
        if let Some(d) = self.docs.get_mut(&key) {
            d.dirty_lines.remove(&line);
            d.last_auto_replace = Some((sl, rep.text.clone()));
        }
        self.refresh_seq += 1;
        out.push(json!({
            "jsonrpc": "2.0",
            "id": format!("ls-auto-{}", self.refresh_seq),
            "method": "workspace/applyEdit",
            "params": {
                "label": imp.title,
                "edit": edit,
            }
        }));
    }

    fn did_save(&mut self, params: &Value, out: &mut Vec<Value>) {
        let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return };
        let key = path_key(&path);
        if let Some(text) = params["text"].as_str() {
            if let Some(d) = self.docs.get(&key) {
                if d.text.as_ref() != text {
                    let indexed = d.indexed.clone();
                    let version = d.version;
                    let doc = Doc::new(path.clone(), text, indexed, version);
                    if !self.tombstones.contains_key(&key) {
                        self.overlay.put(&path, doc.text.clone());
                        if let Some(idx) = self.index.as_mut() {
                            idx.invalidate_content(key);
                        }
                    }
                    self.docs.insert(key, doc);
                }
            } else {
                if self.building.is_some() {
                    self.fs_dirty_during_build.insert(path.clone());
                }
                self.fs_dirty.insert(path.clone());
            }
        } else if !self.docs.contains_key(&key) {
            if self.building.is_some() {
                self.fs_dirty_during_build.insert(path.clone());
            }
            self.fs_dirty.insert(path.clone());
        }
        if let Some(d) = self.docs.get_mut(&key) {
            d.dirty_lines.clear();
            d.last_auto_replace = None;
        }
        crate::pp::vfs::invalidate_dir_of(&path);
        self.inc_cache.invalidate_dir_of(&path);
        if self.background {
            // Coalesce multi-file save bursts (e.g. WorkspaceEdit / Save All): the idle tick runs
            // one parallel `apply_detailed` + one diagnostic publish instead of O(N^2) per-file passes.
            if self.diagnostics_mode().is_enabled() {
                self.diag_pending.insert(std::path::PathBuf::from(&path));
                self.diag_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(50));
            }
            return;
        }
        self.diag_pending.remove(std::path::Path::new(&path));
        if self.diag_pending.is_empty() {
            self.diag_due = None;
        }
        let applied = self.apply_detailed(false);
        if applied.changed {
            self.regions_dirty = false;
            self.refresh_tokens(out);
            if applied.refresh_tokens {
                self.refresh_open_diagnostics();
            }
            self.publish_all_inactive_regions(out);
            self.publish_all_diagnostics(out);
        } else {
            self.publish_diagnostics(&path, out);
        }
    }

    /// Rejects non-matching trigger-character completion requests before `apply()`,
    /// so typing `public:`, `a ? b :`, `a > b`, `a < b`, `//`, or `"str"` never
    /// triggers a blocking re-index or popup chatter.
    fn should_fast_reject_completion(&self, params: &Value) -> bool {
        if params["context"]["triggerKind"].as_u64() != Some(2) {
            return false;
        }
        let Some(ch) = params["context"]["triggerCharacter"].as_str() else { return false };
        if !matches!(ch, ":" | ">" | "\"" | "<" | "/") {
            return false;
        }
        let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return false };
        let (Some(line), Some(col)) = (params["position"]["line"].as_u64(), params["position"]["character"].as_u64()) else {
            return false;
        };
        let raw = match self.docs.get(&path_key(&path)) {
            Some(d) => crate::query::Text::Shared(d.text.clone()),
            None => match self.text_of(&path) {
                Some(t) => t,
                None => return false,
            },
        };
        let before = line_before_cursor(raw.as_str(), line as u32, col as u32);
        match ch {
            ":" => !before.ends_with("::"),
            ">" => !before.ends_with("->"),
            "\"" => !super::handlers::parse_include_prefix(before).is_some_and(|p| !p.angle),
            "<" => !super::handlers::parse_include_prefix(before).is_some_and(|p| p.angle),
            "/" => super::handlers::parse_include_prefix(before).is_none(),
            _ => false,
        }
    }

    /// Rejects non-brace-init `{` signatureHelp triggers before `apply()`, so typing
    /// `if (x) {`, `void f() const {`, `struct Foo {`, `auto f() -> Foo {`, or standalone `{`
    /// returns `null` immediately without triggering a blocking re-index.
    fn should_fast_reject_signature_help(&self, params: &Value) -> bool {
        if params["context"]["triggerKind"].as_u64() != Some(2) {
            return false;
        }
        if params["context"]["triggerCharacter"].as_str() != Some("{") {
            return false;
        }
        let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) else { return false };
        let (Some(line), Some(col)) = (params["position"]["line"].as_u64(), params["position"]["character"].as_u64()) else {
            return false;
        };
        let raw = match self.docs.get(&path_key(&path)) {
            Some(d) => crate::query::Text::Shared(d.text.clone()),
            None => match self.text_of(&path) {
                Some(t) => t,
                None => return false,
            },
        };
        let before = line_before_cursor(raw.as_str(), line as u32, col as u32);
        let Some(rest) = before.trim_end().strip_suffix('{') else { return true };
        let rest = rest.trim_end();
        if rest.is_empty() {
            return true;
        }
        let seg = rest.rsplit_once(['{', ';']).map_or(rest, |(_, s)| s).trim();
        if seg_has_type_decl_kw(seg) {
            return true;
        }
        let head = if rest.ends_with('>') {
            let Some(lt) = skip_angle_back(rest) else { return true };
            rest[..lt].trim_end()
        } else {
            rest
        };
        let Some(&last) = head.as_bytes().last() else { return true };
        if !(last.is_ascii_alphanumeric() || last == b'_' || last >= 0x80) {
            return true;
        }
        let word_start = ident_start_back(head);
        let word = &head[word_start..];
        if word.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return true;
        }
        if crate::lexer::is_reserved_keyword(word) || matches!(word, "override" | "final") {
            return true;
        }
        let mut pre = head[..word_start].trim_end();
        while let Some(before_cc) = pre.strip_suffix("::") {
            let mut p = before_cc.trim_end();
            if p.ends_with('>') {
                let Some(lt) = skip_angle_back(p) else { break };
                p = p[..lt].trim_end();
            }
            let ws = ident_start_back(p);
            if ws == p.len() {
                pre = p;
                break;
            }
            pre = p[..ws].trim_end();
        }
        loop {
            let ws = ident_start_back(pre);
            if matches!(&pre[ws..], "const" | "volatile" | "typename") {
                pre = pre[..ws].trim_end();
            } else {
                break;
            }
        }
        if pre.ends_with("->") {
            return true;
        }
        let pre_ws = ident_start_back(pre);
        matches!(
            &pre[pre_ws..],
            "class" | "struct" | "union" | "enum" | "namespace" | "public" | "private" | "protected" | "virtual" | "requires"
        )
    }

    fn did_close(&mut self, params: &Value, out: &mut Vec<Value>) {
        if let Some(path) = params["textDocument"]["uri"].as_str().and_then(uri_to_path) {
            let key = path_key(&path);
            self.sem.docs.lock().unwrap().remove(&key);
            self.warm_pending.remove(&key);
            self.diag_cache.remove(&key);
            self.diag_pending.remove(std::path::Path::new(&path));
            if let Ok(mut open) = self.startup_open.lock() {
                open.remove(&key);
            }
            if self.docs.remove(&key).is_some() {
                if !self.tombstones.contains_key(&key) {
                    self.overlay.remove(&path);
                    if let Some(idx) = self.index.as_mut() {
                        idx.invalidate_path(&path);
                    }
                }
                if self.diagnostics_mode().is_enabled() {
                    out.push(json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": super::position::path_to_uri(&path),
                            "diagnostics": [],
                        }
                    }));
                }
                if let Some(idx) = self.index.as_mut() {
                    idx.forget_links(&path);
                }
                if self.building.is_some() {
                    self.fs_dirty_during_build.insert(path.clone());
                }
                self.fs_dirty.insert(path);
            }
        }
    }

    fn set_overlay_deletions(&mut self, params: &Value, out: &mut Vec<Value>) {
        let Some(uris) = params["uris"].as_array() else { return };
        let mut new_set: std::collections::HashMap<u64, String> = std::collections::HashMap::with_capacity(uris.len());
        for u in uris {
            if let Some(path) = u.as_str().and_then(uri_to_path) {
                new_set.insert(path_key(&path), path);
            }
        }

        let mut added: Vec<String> = Vec::new();
        for (&k, p) in &new_set {
            if !self.tombstones.contains_key(&k) {
                added.push(p.clone());
            }
        }
        let mut restored: Vec<(u64, String)> = Vec::new();
        for (&k, p) in &self.tombstones {
            if !new_set.contains_key(&k) {
                restored.push((k, p.clone()));
            }
        }

        let changed = !added.is_empty() || !restored.is_empty();
        for p in &added {
            self.overlay.delete(p);
            self.inc_cache.invalidate_dir_of(p);
            if self.building.is_some() {
                self.fs_dirty_during_build.insert(p.clone());
            }
            if let Some(idx) = self.index.as_mut() {
                idx.invalidate_path(p);
                idx.mark_dependents_stale(p);
                idx.remove(p);
            }
        }
        for (k, p) in &restored {
            if let Some(d) = self.docs.get_mut(k) {
                self.overlay.put(&d.path, d.text.clone());
                d.dirty = true;
            } else {
                self.overlay.remove(p);
                if self.building.is_some() {
                    self.fs_dirty_during_build.insert(p.clone());
                }
                self.fs_dirty.insert(p.clone());
            }
            self.inc_cache.invalidate_dir_of(p);
            if let Some(idx) = self.index.as_mut() {
                idx.invalidate_path(p);
            }
        }
        self.tombstones = new_set;

        if !restored.is_empty()
            && let Some(idx) = self.index.as_mut()
        {
            for (&k, d) in &self.docs {
                if !self.tombstones.contains_key(&k) {
                    idx.mark_stale(&d.path);
                }
            }
        }

        if changed {
            if let Some(idx) = self.index.as_mut() {
                idx.flush();
            }
            if !self.background {
                let applied = self.apply_detailed(false);
                if applied.changed || self.regions_dirty {
                    self.regions_dirty = false;
                    self.publish_all_inactive_regions(out);
                    self.publish_all_diagnostics(out);
                } else {
                    self.publish_all_diagnostics(out);
                }
            } else {
                self.regions_dirty = true;
            }
        }
    }
}

/// True when `new` is an Enter keystroke: a leading `\n` or `\r\n` followed only by horizontal auto-indent whitespace.
fn is_pure_newline_trigger(new: &str) -> bool {
    let rest = if let Some(r) = new.strip_prefix("\r\n") {
        r
    } else if let Some(r) = new.strip_prefix('\n') {
        r
    } else {
        return false;
    };
    rest.bytes().all(|b| b == b' ' || b == b'\t')
}

/// Shifts tracked dirty line numbers strictly after `after_line` by `delta`.
fn shift_dirty_lines(dirty: &mut rustc_hash::FxHashSet<u32>, after_line: u32, delta: i64) {
    let updated: rustc_hash::FxHashSet<u32> = dirty
        .drain()
        .filter_map(|l| {
            if l > after_line {
                let nl = l as i64 + delta;
                (nl >= 0).then_some(nl as u32)
            } else {
                Some(l)
            }
        })
        .collect();
    *dirty = updated;
}

/// Byte range `[start, end)` of 0-based `line` in `text` (excluding trailing `\r`/`\n`).
fn line_byte_range(text: &str, line: u32) -> Option<(usize, usize)> {
    let mut cur = 0u32;
    let mut start = 0usize;
    let bytes = text.as_bytes();
    while cur < line {
        let nl = bytes[start..].iter().position(|&b| b == b'\n')?;
        start += nl + 1;
        cur += 1;
    }
    let mut end = bytes[start..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| start + i);
    if end > start && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    Some((start, end))
}

/// Slice of `line` (0-based) strictly before UTF-16 column `col`, without building a full `LineIndex`.
pub(super) fn line_before_cursor(text: &str, line: u32, col: u32) -> &str {
    let mut start = 0usize;
    let mut cur_line = 0u32;
    if line > 0 {
        for nl in memchr::memchr_iter(b'\n', text.as_bytes()) {
            cur_line += 1;
            start = nl + 1;
            if cur_line == line {
                break;
            }
        }
        if cur_line < line {
            return "";
        }
    }
    let rest = &text[start..];
    let line_len = memchr::memchr(b'\n', rest.as_bytes()).unwrap_or(rest.len());
    let line_str = rest[..line_len].strip_suffix('\r').unwrap_or(&rest[..line_len]);
    let mut utf16 = 0u32;
    let mut end = 0usize;
    for ch in line_str.chars() {
        if utf16 >= col {
            break;
        }
        utf16 += ch.len_utf16() as u32;
        end += ch.len_utf8();
    }
    &line_str[..end]
}

fn ident_start_back(s: &str) -> usize {
    s.bytes()
        .rposition(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80))
        .map_or(0, |i| i + 1)
}

fn skip_angle_back(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.last() != Some(&b'>') {
        return None;
    }
    let mut depth = 0i32;
    for i in (0..b.len()).rev() {
        match b[i] {
            b'>' => depth += 1,
            b'<' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether `seg` contains a top-level `class`/`struct`/`union`/`enum`/`namespace` keyword
/// (outside `(...)`, `[...]`, `<...>`, and string/char literals).
fn seg_has_type_decl_kw(seg: &str) -> bool {
    let b = seg.as_bytes();
    let (mut i, mut nest) = (0usize, 0i32);
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i = (i + 2).min(b.len());
                    } else if b[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'(' | b'[' | b'<' => {
                nest += 1;
                i += 1;
            }
            b')' | b']' | b'>' => {
                nest = (nest - 1).max(0);
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                let start = i;
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                    i += 1;
                }
                if nest == 0 && matches!(&seg[start..i], "class" | "struct" | "union" | "enum" | "namespace") {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}
