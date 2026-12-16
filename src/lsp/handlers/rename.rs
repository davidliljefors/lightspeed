//! `textDocument/prepareRename` and `textDocument/rename`.

use serde_json::{Value, json};

use crate::lsp::{Overlay, Server};
use crate::query::{Query, identifier_at};

impl Server {
    /// Parameter/local at the request position: its occurrences as ranges in the same document.
    pub(in crate::lsp) fn local_ranges(&self, params: &Value, include_decl: bool) -> Option<(Value, Vec<Value>, String)> {
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let l = Query::new(idx, &overlay).local_at(&path, text.as_str(), off)?;
        let now = self.now(&path)?;
        let uses = l
            .uses
            .iter()
            .filter(|&&u| include_decl || u != l.decl)
            .filter_map(|&(a, b)| now.range(a, b))
            .collect();
        Some((now.range(l.hovered.0, l.hovered.1)?, uses, l.name))
    }

    pub(in crate::lsp) fn inside_root(&self, path: &str) -> bool {
        let Some(root) = &self.root else { return true };
        let norm_p = path.replace('\\', "/").to_lowercase();
        let norm_r = root.to_lowercase();
        let under = |p: &str, dir: &str| p.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
        if under(&norm_p, &norm_r) {
            return true;
        }
        // Out-of-source workspaces (e.g. a CMake-generated Visual Studio `.sln` inside `build/`
        // referencing TUs in `../src/`): if indexed TUs exist outside `self.root`, allow files
        // under the common directory ancestor of `self.root` and each TU (never a bare drive/fs root)
        // or under any TU's directory, while still refusing unrelated external/system headers.
        let Some(idx) = self.index.as_ref() else { return false };
        for f in &idx.files {
            if !f.alive || !f.is_tu {
                continue;
            }
            let tu = f.path.replace('\\', "/").to_lowercase();
            if under(&tu, &norm_r) {
                continue;
            }
            if let Some(tu_dir) = tu.rsplit_once('/').map(|(d, _)| d)
                && under(&norm_p, tu_dir)
            {
                return true;
            }
            // Common path-component ancestor between `self.root` and this out-of-source TU.
            let mut common = String::new();
            for (a, b) in norm_r.split('/').zip(tu.split('/')) {
                if a != b {
                    break;
                }
                if !common.is_empty() {
                    common.push('/');
                }
                common.push_str(a);
            }
            // Require at least 2 components (e.g. `z:/dev` or `/home/user`, never bare `z:` or ``).
            if common.contains('/') && under(&norm_p, &common) {
                return true;
            }
        }
        false
    }

    pub(in crate::lsp) fn prepare_rename(&self, params: &Value) -> Option<Value> {
        if let Some((range, _, name)) = self.local_ranges(params, true) {
            return Some(json!({"range": range, "placeholder": name}));
        }
        let (path, text, off) = self.cursor(params)?;
        let idx = self.index.as_ref()?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let q = Query::new(idx, &overlay);
        let targets = q.rename_targets(&path, text.as_str(), off)?;
        if targets.iter().any(|&s| !self.inside_root(idx.db.files.path(idx.db.symbol(s).file))) {
            return None;
        }
        if targets.iter().any(|&s| idx.db.is_macro_name(s)) {
            return None;
        }
        let (a, b) = identifier_at(text.as_str(), off)?;
        let range = self.now(&path)?.range(a, b)?;
        Some(json!({"range": range, "placeholder": &text.as_str()[a as usize..b as usize]}))
    }

    /// Workspace edit plus an optional warning for occurrences that were left alone.
    pub(in crate::lsp) fn rename(&self, params: &Value) -> Result<(Value, Option<String>), String> {
        let uri = params["textDocument"]["uri"].as_str().ok_or("missing document")?;
        let new_name = params["newName"].as_str().unwrap_or("");
        let valid = new_name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') && new_name.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !valid {
            return Err(format!("`{new_name}` is not a valid identifier"));
        }
        if crate::lexer::is_reserved_keyword(new_name) {
            return Err(format!("`{new_name}` is a reserved C++ keyword"));
        }
        if let Some((_, uses, _)) = self.local_ranges(params, true) {
            let edits: Vec<Value> = uses.into_iter().map(|r| json!({"range": r, "newText": new_name})).collect();
            let path = crate::lsp::position::uri_to_path(uri).ok_or("invalid uri")?;
            return Ok((self.workspace_edit_from_files(vec![(path, edits)]), None));
        }
        let (path, text, off) = self.cursor(params).ok_or("cannot read document")?;
        let idx = self.index.as_ref().ok_or("not initialized")?;
        let overlay = Overlay(&self.docs, self.index.as_ref());
        let cancel = self.cancel_check();
        let refs = Query::new(idx, &overlay).with_cancel(&cancel).rename_refs(&path, text.as_str(), off);
        if cancel() {
            return Err(super::super::CANCELLED.into());
        }
        let refs = refs.ok_or("cannot resolve a symbol here")?;
        if let Some(&t) = refs.targets.iter().find(|&&t| !self.inside_root(idx.db.files.path(idx.db.symbol(t).file))) {
            return Err(format!("`{}` is declared outside the workspace ({}); not renaming", refs.name, idx.db.files.path(idx.db.symbol(t).file)));
        }
        if let Some(&t) = refs.targets.iter().find(|&&t| idx.db.is_macro_name(t)) {
            return Err(format!("`{}` is declared via macro expansion ({}); not renaming", refs.name, idx.db.files.path(idx.db.symbol(t).file)));
        }
        let mut files: Vec<(String, Vec<Value>)> = Vec::new();
        let mut i = 0;
        while i < refs.certain.len() {
            let file = refs.certain[i].file;
            let j = i + refs.certain[i..].iter().take_while(|l| l.file == file).count();
            let fpath = &idx.files[file as usize].path;
            if self.inside_root(fpath)
                && let Some(now) = self.now(fpath)
            {
                let edits: Vec<Value> = refs.certain[i..j]
                    .iter()
                    .filter_map(|l| now.range(l.start, l.end).map(|range| json!({"range": range, "newText": new_name})))
                    .collect();
                if !edits.is_empty() {
                    files.push((fpath.clone(), edits));
                }
            }
            i = j;
        }
        let warning = (!refs.uncertain.is_empty()).then(|| {
            format!(
                "lightspeed: renamed {} occurrences of `{}`; skipped {} where the type could not be resolved (e.g. via `auto`/templates)",
                refs.certain.len(),
                refs.name,
                refs.uncertain.len()
            )
        });
        Ok((self.workspace_edit_from_files(files), warning))
    }
}
