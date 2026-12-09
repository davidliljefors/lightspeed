use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::json;

use super::position::path_to_uri;
use super::{Msg, Server};

#[test]
fn background_indexing_reports_progress_and_delivers_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(format!("{root}/a.cpp"), "struct A {};\n").unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let (tx, rx) = channel();
    let mut s = Server::new(None);
    s.background = true;
    s.events = Some(tx);
    let mut out = Vec::new();
    let params = json!({"rootUri": path_to_uri(&root), "capabilities": {"window": {"workDoneProgress": true}}});
    s.handle(json!({"id": 1, "method": "initialize", "params": params}), &mut out);
    assert!(s.index().is_none() && s.building.is_some());
    out.clear();
    s.handle(json!({"method": "initialized", "params": {}}), &mut out);
    assert_eq!(out[0]["method"], "window/workDoneProgress/create");
    assert_eq!(out[1]["params"]["value"]["kind"], "begin");
    loop {
        match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            Msg::Indexed(idx, _) => {
                assert!(idx.live_files().count() >= 1);
                break;
            }
            _ => continue,
        }
    }
    let (done, total) = s.building.as_ref().unwrap().snapshot();
    assert!(done >= 1 && done <= total, "{done}/{total}");
}

#[test]
fn search_symbols_respects_cancellation_flag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(format!("{root}/a.cpp"), "struct Widget {};\nstruct Gadget {};\n").unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let idx = s.index().unwrap();
    let overlay = super::Overlay(&s.docs, s.index.as_ref());
    let always_cancel = || true;
    let hits = crate::query::Query::new(idx, &overlay).with_cancel(&always_cancel).search_symbols("Widget", 10);
    assert!(hits.is_empty(), "search_symbols must abort when cancelled: {hits:?}");

    // Active cancellation inside handlers returns CANCELLED error for both workspace_symbols and find_text.
    s.cancel.active_cancelled.store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(s.workspace_symbols(&json!({"query": "Widget"})), Err(super::CANCELLED.into()));
    assert_eq!(s.find_text(&json!({"query": "Widget"})), Err(super::CANCELLED.into()));
    s.cancel.active_cancelled.store(false, std::sync::atomic::Ordering::Release);
}

#[test]
fn encode_semantic_tokens_clamps_multiline_and_guards_underflow() {
    use crate::base::source::LineIndex;
    use crate::query::SemTok;

    let text = "alpha beta\r\ngamma delta\n";
    let li = LineIndex::new(text);
    let toks = [
        // Multiline token starting at "beta" (offset 6) extending past "\r\ngamma" -> clamped to "beta" (len 4).
        SemTok { start: 6, len: 10, ty: 1, mods: 0 },
        // Out-of-order token before previous token on same line (offset 0) -> skipped without underflow.
        SemTok { start: 0, len: 5, ty: 2, mods: 0 },
        // Overlapping token on same line (offset 8, inside 6..10) -> skipped without underflow.
        SemTok { start: 8, len: 2, ty: 3, mods: 0 },
        // Zero-length token on line 1 -> skipped.
        SemTok { start: 12, len: 0, ty: 4, mods: 0 },
        // Valid token on line 1 ("gamma", offset 12..17).
        SemTok { start: 12, len: 5, ty: 5, mods: 1 },
        // Out-of-order token on an earlier line (line 0) -> skipped without underflow.
        SemTok { start: 0, len: 5, ty: 6, mods: 0 },
        // Valid non-overlapping token on line 1 ("delta", offset 18..23).
        SemTok { start: 18, len: 5, ty: 7, mods: 0 },
    ];
    let data = super::handlers::encode_semantic_tokens(text, &li, &toks);
    assert_eq!(
        data,
        vec![
            0, 6, 4, 1, 0, // line 0, col 6, len 4 ("beta", clamped before \r\n)
            1, 0, 5, 5, 1, // line 1, col 0, len 5 ("gamma")
            0, 6, 5, 7, 0, // line 1, col 6, len 5 ("delta")
        ]
    );
}

#[test]
fn encode_semantic_tokens_clamps_crlf_trailing_cr_and_surrogate_pairs() {
    use crate::base::source::LineIndex;
    use crate::query::SemTok;

    let crlf = "alpha\r\nbeta\r\n";
    let li = LineIndex::new(crlf);
    let toks = [
        // Ends right after `\r` (offset 6, still line 0 in LineIndex): must clamp to len 5 ("alpha").
        SemTok { start: 0, len: 6, ty: 1, mods: 0 },
        // Covers only `\r` (offset 5..6): must clamp to len 0 and be skipped.
        SemTok { start: 5, len: 1, ty: 2, mods: 0 },
        // Valid token on line 1 ("beta", offset 7..11).
        SemTok { start: 7, len: 4, ty: 3, mods: 0 },
    ];
    assert_eq!(
        super::handlers::encode_semantic_tokens(crlf, &li, &toks),
        vec![
            0, 0, 5, 1, 0, // line 0, col 0, len 5 ("alpha")
            1, 0, 4, 3, 0, // line 1, col 0, len 4 ("beta")
        ]
    );

    // UTF-16 surrogate pair (`😀` = 4 UTF-8 bytes, 2 UTF-16 code units) with trailing `\r\n`.
    let utf16 = "a😀b\r\nc\n";
    let li2 = LineIndex::new(utf16);
    let toks2 = [
        // Spans "a😀b\r\n" (8 UTF-8 bytes): clamped before `\r\n` -> 4 UTF-16 units ("a" + "😀" + "b").
        SemTok { start: 0, len: 8, ty: 1, mods: 0 },
        // Line 1: "c" at byte offset 8..9.
        SemTok { start: 8, len: 1, ty: 2, mods: 0 },
    ];
    assert_eq!(
        super::handlers::encode_semantic_tokens(utf16, &li2, &toks2),
        vec![
            0, 0, 4, 1, 0,
            1, 0, 1, 2, 0,
        ]
    );
}

#[test]
fn search_symbols_aborts_remaining_chunks_on_mid_query_cancel() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let mut src = String::new();
    for i in 0..3072 {
        src.push_str(&format!("int sym_{i} = {i};\n"));
    }
    std::fs::write(format!("{root}/a.cpp"), &src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let idx = s.index().unwrap();
    let total_chunks = idx.db.names.len().div_ceil(1024);
    assert!(total_chunks >= 3, "expected >2048 names, got {}", idx.db.names.len());
    let overlay = super::Overlay(&s.docs, s.index.as_ref());

    // Entry check (call 0) sees not-cancelled; parallel chunk checks (calls 1..=total_chunks) see cancelled.
    // With per-chunk cancellation every chunk yields an empty iterator, so 0 names are scored even if post-collect were false.
    let calls = AtomicUsize::new(0);
    let cancel = || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        n >= 1 && n <= total_chunks
    };
    let hits = crate::query::Query::new(idx, &overlay).with_cancel(&cancel).search_symbols("sym", 100);
    assert!(hits.is_empty(), "chunked scan must skip entire 1024-name chunks when cancelled, got {} hits", hits.len());
}

#[test]
fn references_fallback_respects_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let src = "int f() { return unknown_tok + unknown_tok; }\n";
    std::fs::write(&a, src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let idx = s.index().unwrap();
    let overlay = super::Overlay(&s.docs, s.index.as_ref());
    let always_cancel = || true;
    let locs = crate::query::Query::new(idx, &overlay).with_cancel(&always_cancel).references("unknown_tok");
    assert!(locs.is_empty(), "Query::references must abort when cancelled: {locs:?}");

    s.settings.certain_only = false;
    s.cancel.active_cancelled.store(true, std::sync::atomic::Ordering::Release);
    let col = src.find("unknown_tok").unwrap();
    let res = s.references(&json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 0, "character": col}}));
    s.cancel.active_cancelled.store(false, std::sync::atomic::Ordering::Release);
    assert_eq!(res, Err(super::CANCELLED.into()));
}

#[test]
fn include_dir_cache_respects_ttl_and_invalidation() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(format!("{root}/alpha.h"), "").unwrap();
    std::fs::create_dir(format!("{root}/z_sub")).unwrap();

    let cache = super::IncludeDirCache::default();
    let (first, trunc1) = cache.list(&root);
    assert!(!trunc1);
    // Folders sort before files inside the cache.
    assert_eq!(first.as_ref(), &[("z_sub".to_owned(), true), ("alpha.h".to_owned(), false)]);

    // Create a new file; within the 5s TTL the cached Arc slice is returned without cloning entries.
    std::fs::write(format!("{root}/beta.h"), "").unwrap();
    let (cached, trunc2) = cache.list(&root);
    assert!(!trunc2);
    assert!(Arc::ptr_eq(&first, &cached), "cache hit must share Arc slice");

    // Zero TTL with cap = 2 forces refresh and marks truncated when a 3rd entry exists.
    let (capped, trunc3) = cache.list_with_limits(&root, Duration::ZERO, 2);
    assert!(trunc3, "exceeding max_entries must report truncated=true");
    assert_eq!(capped.len(), 2);

    // Invalidating the directory refreshes with full entries.
    std::fs::write(format!("{root}/gamma.h"), "").unwrap();
    cache.invalidate_dir_of(&format!("{root}/gamma.h"));
    let (after_inv, trunc4) = cache.list(&root);
    assert!(!trunc4);
    assert_eq!(
        after_inv.as_ref(),
        &[
            ("z_sub".to_owned(), true),
            ("alpha.h".to_owned(), false),
            ("beta.h".to_owned(), false),
            ("gamma.h".to_owned(), false),
        ]
    );
}

#[test]
fn semantic_tokens_respects_cancellation_and_does_not_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let src = "struct Foo { int x; };\nint bar(Foo f) { return f.x; }\n";
    std::fs::write(&a, src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);

    let idx = s.index().unwrap();
    let overlay = super::Overlay(&s.docs, s.index.as_ref());
    let always_cancel = || true;
    let toks = crate::query::Query::new(idx, &overlay).with_cancel(&always_cancel).semantic_tokens(&a, src, None);
    assert!(toks.is_empty(), "semantic_tokens must abort when cancelled: {toks:?}");

    let uri = path_to_uri(&a);
    let full_params = json!({"textDocument": {"uri": uri}});
    let delta_params = json!({"textDocument": {"uri": uri}, "previousResultId": "1"});
    let range_params = json!({"textDocument": {"uri": uri}, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 10}}});

    s.cancel.active_cancelled.store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(s.semantic_tokens(&full_params, false), Err(super::CANCELLED.into()));
    assert_eq!(s.semantic_tokens_delta(&delta_params), Err(super::CANCELLED.into()));
    assert_eq!(s.semantic_tokens(&range_params, true), Err(super::CANCELLED.into()));
    s.cancel.active_cancelled.store(false, std::sync::atomic::Ordering::Release);

    assert!(s.sem.docs.lock().unwrap().is_empty(), "cancelled semantic_tokens must not insert into sem.docs");
}

#[test]
fn apply_detailed_scopes_token_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/hdr.h");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let c = format!("{root}/c.cpp");
    std::fs::write(&hdr, "struct H { int v; };\n").unwrap();
    std::fs::write(&a, "#include \"hdr.h\"\nint fa(H h) { return h.v; }\n").unwrap();
    std::fs::write(&b, "int fb() { return 1; }\n").unwrap();
    std::fs::write(&c, "int fc() { return 2; }\n").unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
            {"directory": root, "file": "c.cpp", "arguments": ["clang++", "-c", "c.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);

    // Open hdr.h, a.cpp (includes hdr.h), and b.cpp (independent).
    for (p, txt) in [
        (&hdr, "struct H { int v; };\n"),
        (&a, "#include \"hdr.h\"\nint fa(H h) { return h.v; }\n"),
        (&b, "int fb() { return 1; }\n"),
    ] {
        s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(p), "text": txt}}}), &mut out);
    }

    // Plain edit to non-included open buffer b.cpp -> no workspace refresh needed.
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&b)}, "contentChanges": [{"text": "int fb() { return 42; }\n"}]}}),
        &mut out,
    );
    let res = s.apply_detailed(false);
    assert!(res.changed);
    assert!(!res.refresh_tokens, "plain edit to non-included open buffer must not trigger refresh_tokens");

    // Edit to open header hdr.h included by open a.cpp -> refresh needed.
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&hdr)}, "contentChanges": [{"text": "struct H { int v; int w; };\n"}]}}),
        &mut out,
    );
    let res = s.apply_detailed(false);
    assert!(res.changed);
    assert!(res.refresh_tokens, "edit to open header included by another open doc must trigger refresh_tokens");

    // Disk change to closed file c.cpp -> refresh needed.
    std::fs::write(&c, "int fc() { return 99; }\n").unwrap();
    s.fs_dirty.insert(c.clone());
    let res = s.apply_detailed(false);
    assert!(res.changed);
    assert!(res.refresh_tokens, "disk change must trigger refresh_tokens");
}

#[test]
fn scopes_at_memoized_matches_linear_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let src = "\
namespace outer {
    struct Base {
        int x;
        void m();
    };
    namespace inner {
        struct Derived : Base {
            void f() { int y = 1; }
        };
    }
    void Base::m() { int z = 2; }
}
int top() { return 0; }
";
    std::fs::write(&a, src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let idx = s.index().unwrap();
    let fi = idx.file_index(&a).unwrap();
    let overlay = super::Overlay(&s.docs, s.index.as_ref());
    let q = crate::query::Query::new(idx, &overlay);

    let linear = |offset: u32| -> Vec<crate::symbols::SymbolId> {
        let (db, hier) = (&idx.db, &idx.hier);
        let mut best: Option<(u32, crate::symbols::SymbolId)> = None;
        for id in idx.file_symbols(fi) {
            let sym = db.symbol(id);
            if sym.extent_start <= offset && offset < sym.extent_end {
                let len = sym.extent_end - sym.extent_start;
                if best.is_none_or(|(l, _)| len <= l) {
                    best = Some((len, id));
                }
            }
        }
        let mut res = Vec::new();
        let mut cur = best.map(|(_, id)| hier.canonical(id));
        while let Some(x) = cur {
            if db.symbol(x).kind.is_scope() {
                res.push(x);
            }
            cur = db.symbol(x).parent;
        }
        res
    };

    for off in 0..=(src.len() as u32) {
        assert_eq!(q.scopes_at(Some(fi), off), linear(off), "scopes_at mismatch at offset {off}");
    }
}

#[test]
fn normalize_include_dir_preserves_roots() {
    use super::handlers::normalize_include_dir;

    assert_eq!(normalize_include_dir("/"), "/");
    assert_eq!(normalize_include_dir("///"), "/");
    assert_eq!(normalize_include_dir("C:/"), "C:/");
    assert_eq!(normalize_include_dir("C:\\"), "C:/");
    assert_eq!(normalize_include_dir("C:/inc/"), "C:/inc");
    assert_eq!(normalize_include_dir("C:/inc/sub/.."), "C:/inc");
    assert_eq!(normalize_include_dir("/usr/include/"), "/usr/include");
}

#[test]
fn line_before_cursor_strips_crlf_cr() {
    use super::router::line_before_cursor;

    let crlf = "namespace N { int v; }\r\nN::\r\n#include \"sub/\r\n";
    assert_eq!(line_before_cursor(crlf, 1, 3), "N::");
    assert_eq!(line_before_cursor(crlf, 1, 4), "N::");
    assert_eq!(line_before_cursor(crlf, 1, 99), "N::");
    assert_eq!(line_before_cursor(crlf, 2, 15), "#include \"sub/");
}

#[test]
fn parse_include_prefix_edge_cases() {
    use super::handlers::parse_include_prefix;

    let p = parse_include_prefix("  #  include \"sub/fo").unwrap();
    assert!(!p.angle);
    assert_eq!(p.partial, "sub/fo");
    assert_eq!(p.leaf_byte_in_line, 18);

    let p2 = parse_include_prefix("#include_next <sys/vec").unwrap();
    assert!(p2.angle);
    assert_eq!(p2.partial, "sys/vec");
    assert_eq!(p2.leaf_byte_in_line, 19);

    // Closed quotes/angles, comments, and lookalike directives must be rejected.
    assert!(parse_include_prefix("#include \"foo.h\" //").is_none());
    assert!(parse_include_prefix("#include <vector> //").is_none());
    assert!(parse_include_prefix("#include_foo \"bar").is_none());
    assert!(parse_include_prefix("// #include \"foo").is_none());
    assert!(parse_include_prefix("const char* s = \"").is_none());
}

#[test]
fn code_action_resolve_while_indexing_returns_input_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(format!("{root}/a.cpp"), "struct A {};\n").unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let (tx, _rx) = channel();
    let mut s = Server::new(None);
    s.background = true;
    s.events = Some(tx);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    assert!(s.index().is_none() && s.building.is_some());
    out.clear();

    let action = json!({
        "title": "Implement 'Foo::a' in foo.cpp",
        "kind": "refactor.rewrite",
        "data": {"action": "implement", "uri": path_to_uri(&format!("{root}/a.cpp")), "position": {"line": 0, "character": 0}},
    });
    s.handle(json!({"id": 2, "method": "codeAction/resolve", "params": action}), &mut out);
    assert_eq!(out.len(), 1);
    assert!(out[0].get("error").is_none(), "must not error while indexing: {}", out[0]);
    assert_eq!(out[0]["result"], action, "must return input CodeAction unchanged while indexing");
}

#[test]
fn inactive_regions_published_on_open_and_cleared_when_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let src0 = "#if 0\nint dead_fn();\n#else\nint live_fn();\n#endif\n";
    std::fs::write(&a, src0).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {
            "rootUri": path_to_uri(&root),
            "capabilities": {"textDocument": {"inactiveRegionsCapabilities": {"inactiveRegions": true}}}
        }}),
        &mut out,
    );
    out.clear();

    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": src0}}}), &mut out);
    let notif = out.iter().find(|m| m["method"] == "textDocument/inactiveRegions").expect("expected inactiveRegions notification on didOpen");
    let regions = notif["params"]["regions"].as_array().unwrap();
    assert_eq!(regions.len(), 1, "expected 1 inactive region: {notif}");
    assert_eq!(regions[0]["start"]["line"], 1);
    assert_eq!(regions[0]["end"]["line"], 2);

    // Flip `#if 0` -> `#if 1`: inactive region moves to the `#else` branch (line 3..4).
    let src1 = "#if 1\nint dead_fn();\n#else\nint live_fn();\n#endif\n";
    out.clear();
    s.handle(json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a)}, "contentChanges": [{"text": src1}]}}), &mut out);
    assert!(s.apply_pending());
    s.publish_all_inactive_regions(&mut out);
    let notif2 = out.iter().find(|m| m["method"] == "textDocument/inactiveRegions").expect("expected updated inactiveRegions");
    let regions2 = notif2["params"]["regions"].as_array().unwrap();
    assert_eq!(regions2.len(), 1, "expected 1 inactive region after flip: {notif2}");
    assert_eq!(regions2[0]["start"]["line"], 3);
    assert_eq!(regions2[0]["end"]["line"], 4);
}

