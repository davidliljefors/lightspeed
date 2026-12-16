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
fn definition_on_include_header_resolves_target_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/my_hdr.h");
    let a = format!("{root}/a.cpp");
    let a_src = "#include \"my_hdr.h\"\nint f() { return 0; }\n";
    std::fs::write(&hdr, "struct H {};\n").unwrap();
    std::fs::write(&a, a_src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": a_src}}}), &mut out);

    // Without prior documentLink, definition on the `#include` header name warms on demand and resolves to my_hdr.h.
    out.clear();
    s.handle(
        json!({"id": 2, "method": "textDocument/definition", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 0, "character": 12}}}),
        &mut out,
    );
    let locs = out[0]["result"].as_array().expect("definition result array");
    assert_eq!(locs.len(), 1, "expected 1 include target location: {locs:?}");
    let uri = locs[0]["uri"].as_str().expect("location uri");
    assert!(uri.ends_with("my_hdr.h"), "expected my_hdr.h target, got {uri}");

    // Hover on the `#include` header name shows the resolved header path, not a random symbol.
    out.clear();
    s.handle(
        json!({"id": 3, "method": "textDocument/hover", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 0, "character": 12}}}),
        &mut out,
    );
    let hover_val = out[0]["result"]["contents"]["value"].as_str().expect("hover markdown");
    assert!(hover_val.contains("my_hdr.h"), "expected my_hdr.h in hover, got {hover_val}");
}

#[test]
fn references_ignores_angle_include_header_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/EntityBusData.h");
    let src = "#include <Engine.Entity/EntityBusData.ddf>\nclass EntityBusData {};\nEntityBusData* make();\n";
    std::fs::write(&a, src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "EntityBusData.h", "arguments": ["clang++", "-c", "EntityBusData.h"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": src}}}), &mut out);

    out.clear();
    s.handle(
        json!({"id": 2, "method": "textDocument/references", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 1, "character": 8}, "context": {"includeDeclaration": true}}}),
        &mut out,
    );
    let locs = out[0]["result"].as_array().expect("references result array");
    let lines: Vec<u64> = locs.iter().filter_map(|l| l["range"]["start"]["line"].as_u64()).collect();
    assert!(!lines.contains(&0), "must not report #include <.../EntityBusData.ddf> as a reference: {locs:?}");
    assert_eq!(lines, vec![1, 2], "expected class decl and usage only: {locs:?}");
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

fn build_index_for(cdb_path: &str, subset: Option<&[String]>) -> crate::workspace::index::Index {
    let cdb = crate::workspace::compile_commands::CompileDb::load(cdb_path).unwrap();
    let cdb = match subset {
        Some(paths) => cdb.subset_for(paths),
        None => cdb,
    };
    crate::workspace::index::Index::build(cdb, crate::workspace::index::IndexConfig { cache: None, ..Default::default() })
}

fn doc_symbol_names(s: &mut Server, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    s.handle(json!({"id": 500, "method": "textDocument/documentSymbol", "params": {"textDocument": {"uri": path_to_uri(path)}}}), &mut out);
    out.iter()
        .find(|m| m["id"] == 500)
        .and_then(|m| m["result"].as_array())
        .map(|arr| arr.iter().filter_map(|v| v["name"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

#[test]
fn partial_index_serves_semantic_tokens_and_gates_rename_until_full() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/common.h");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    let a_src = "#include \"common.h\"\nint use_a(Shared s) { return s.val; }\n";
    std::fs::write(&hdr, "struct Shared { int val; };\n").unwrap();
    std::fs::write(&a, a_src).unwrap();
    std::fs::write(&b, "#include \"common.h\"\nint use_b(Shared s) { return s.val; }\n").unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    s.caps.token_refresh = true;
    s.caps.progress = true;
    s.progress_started = true;
    s.root = Some(root.clone());

    let mut out = Vec::new();
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": a_src}}}), &mut out);

    // Install partial index containing only a.cpp + common.h.
    let partial = build_index_for(&cdb_path, Some(&[a.clone()]));
    s.install_partial_index(partial, 10.0, &mut out);
    assert!(s.partial_index);
    assert!(out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"), "partial index must request token refresh");
    assert!(!out.iter().any(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end"), "partial index must not end progress");

    // Semantic tokens and definition work immediately on the partial index.
    out.clear();
    s.handle(json!({"id": 2, "method": "textDocument/semanticTokens/full", "params": {"textDocument": {"uri": path_to_uri(&a)}}}), &mut out);
    let data = out[0]["result"]["data"].as_array().expect("semantic tokens data");
    assert!(!data.is_empty(), "partial index must produce semantic tokens");

    let shared_col = a_src.lines().nth(1).unwrap().find("Shared").unwrap();
    out.clear();
    s.handle(
        json!({"id": 3, "method": "textDocument/definition", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 1, "character": shared_col}}}),
        &mut out,
    );
    assert!(out[0]["result"].is_object() || out[0]["result"].as_array().is_some_and(|v| !v.is_empty()), "definition must resolve in partial index: {}", out[0]);

    // Rename & prepareRename MUST be blocked while partial_index is active.
    out.clear();
    s.handle(
        json!({"id": 4, "method": "textDocument/prepareRename", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 1, "character": shared_col}}}),
        &mut out,
    );
    assert_eq!(out[0]["result"], json!(null), "prepareRename must return null during partial index");
    out.clear();
    s.handle(
        json!({"id": 5, "method": "textDocument/rename", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 1, "character": shared_col}, "newName": "Renamed"}}),
        &mut out,
    );
    assert_eq!(out[0]["error"]["code"], -32803, "rename must be busy-rejected during partial index: {}", out[0]);

    // Swap in the full index: progress ends, refresh fires, and rename now succeeds across a.cpp + b.cpp + common.h.
    out.clear();
    let full = build_index_for(&cdb_path, None);
    s.finish_full_index(full, 25.0, &mut out);
    assert!(!s.partial_index && s.building.is_none());
    assert!(out.iter().any(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end"));
    assert!(out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"));

    out.clear();
    s.handle(
        json!({"id": 6, "method": "textDocument/rename", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 1, "character": shared_col}, "newName": "Renamed"}}),
        &mut out,
    );
    let changes = out[0]["result"]["changes"].as_object().expect("rename must succeed after full index");
    assert!(changes.contains_key(&path_to_uri(&b)), "full rename must update b.cpp too: {changes:?}");
}

#[test]
fn edits_before_and_during_partial_index_survive_full_index_swap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    std::fs::write(&a, "int disk_val = 1;\n").unwrap();
    std::fs::write(&b, "int other_tu = 2;\n").unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    let mut out = Vec::new();

    // Unsaved edits arrive BEFORE partial index lands.
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": "int open_edit = 1;\n"}}}), &mut out);
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a)}, "contentChanges": [{"text": "int pre_partial = 2;\n"}]}}),
        &mut out,
    );

    let partial = build_index_for(&cdb_path, Some(&[a.clone()]));
    s.install_partial_index(partial, 5.0, &mut out);
    assert_eq!(doc_symbol_names(&mut s, &a), vec!["pre_partial"]);

    // Edit WHILE partial index is active and apply it (d.dirty becomes false, d.indexed = Some(v3)).
    let v3 = "int stable = 0;\nint during_partial_applied = 3;\n";
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a)}, "contentChanges": [{"text": v3}]}}),
        &mut out,
    );
    assert_eq!(doc_symbol_names(&mut s, &a), vec!["stable", "during_partial_applied"]);
    assert!(!s.docs[&crate::pp::vfs::path_key(&a)].dirty);

    // Another edit on line 1 left pending: hovering unchanged `stable` on line 0 is deferred (d.dirty stays true).
    let v4 = "int stable = 0;\nint during_partial_deferred = 4;\n";
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a)}, "contentChanges": [{"text": v4}]}}),
        &mut out,
    );
    out.clear();
    s.handle(
        json!({"id": 10, "method": "textDocument/hover", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 0, "character": 5}}}),
        &mut out,
    );
    assert!(s.docs[&crate::pp::vfs::path_key(&a)].dirty, "hover on unchanged line must stay deferred");

    // Full index (built from disk: `disk_val`) swaps in; v4 MUST win over disk_val and v3!
    let full = build_index_for(&cdb_path, None);
    s.finish_full_index(full, 15.0, &mut out);
    assert_eq!(doc_symbol_names(&mut s, &a), vec!["stable", "during_partial_deferred"]);
    assert_eq!(doc_symbol_names(&mut s, &b), vec!["other_tu"]);
    let d = &s.docs[&crate::pp::vfs::path_key(&a)];
    assert!(!d.dirty);
    assert_eq!(d.indexed.as_deref(), Some(v4));
}

#[test]
fn header_edit_during_partial_index_invalidates_closed_dependents_on_full_swap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let cfg = format!("{root}/cfg.h");
    let types = format!("{root}/types.h");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    std::fs::write(&cfg, "#define ENABLED 0\n").unwrap();
    std::fs::write(&types, "struct DiskType {};\n").unwrap();
    std::fs::write(&a, "#include \"cfg.h\"\n#include \"types.h\"\nint a_fn() { return 0; }\n").unwrap();
    std::fs::write(&b, "#include \"cfg.h\"\n#if ENABLED\nstruct OnlyWhenEnabled {};\n#endif\n").unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    // Full index is built from disk BEFORE cfg.h flips on disk and BEFORE types.h is edited in-buffer.
    let full = build_index_for(&cdb_path, None);

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    let mut out = Vec::new();
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": "#include \"cfg.h\"\n#include \"types.h\"\nint a_fn() { return 0; }\n"}}}), &mut out);
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&types), "text": "struct DiskType {};\n"}}}), &mut out);

    // Partial index only has a.cpp + headers (b.cpp is closed and not indexed yet).
    let partial = build_index_for(&cdb_path, Some(&[a.clone()]));
    s.install_partial_index(partial, 5.0, &mut out);

    // 1. Unsaved edit to open header types.h, already applied on partial index.
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&types)}, "contentChanges": [{"text": "struct UnsavedHdrSym {};\n"}]}}),
        &mut out,
    );
    s.apply_pending();
    assert!(!s.docs[&crate::pp::vfs::path_key(&types)].dirty);

    // 2. Disk change to closed header cfg.h (#define ENABLED 1) observed while partial index is active.
    std::fs::write(&cfg, "#define ENABLED 1\n").unwrap();
    s.fs_dirty_during_build.insert(cfg.clone());
    s.fs_dirty.insert(cfg.clone());
    s.apply_pending();

    // Swap in the full index built from the old disk state.
    s.finish_full_index(full, 15.0, &mut out);

    // Both the unsaved open-header symbol AND the closed dependent b.cpp invalidated by cfg.h must be present!
    out.clear();
    s.handle(json!({"id": 20, "method": "workspace/symbol", "params": {"query": "UnsavedHdrSym"}}), &mut out);
    let syms1 = out[0]["result"].as_array().unwrap();
    assert!(syms1.iter().any(|v| v["name"] == "UnsavedHdrSym"), "unsaved header edit lost on swap: {syms1:?}");

    out.clear();
    s.handle(json!({"id": 21, "method": "workspace/symbol", "params": {"query": "OnlyWhenEnabled"}}), &mut out);
    let syms2 = out[0]["result"].as_array().unwrap();
    assert!(syms2.iter().any(|v| v["name"] == "OnlyWhenEnabled"), "expected OnlyWhenEnabled in b.cpp after full swap: {syms2:?}");
}

#[test]
fn close_and_disk_changes_during_partial_index_replayed_on_full_swap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let c = format!("{root}/c.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    std::fs::write(&a, "struct DiskA {};\n").unwrap();
    std::fs::write(&c, "struct OldC {};\n").unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "c.cpp", "arguments": ["clang++", "-c", "c.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    // Build full index from initial disk state BEFORE c.cpp changes on disk (simulating a build in flight).
    let full_snapshot = build_index_for(&cdb_path, None);

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    let mut out = Vec::new();
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": "struct UnsavedA {};\n"}}}), &mut out);
    let partial = build_index_for(&cdb_path, Some(&[a.clone()]));
    s.install_partial_index(partial, 5.0, &mut out);
    assert_eq!(doc_symbol_names(&mut s, &a), vec!["UnsavedA"]);

    // Close a.cpp without saving while still on partial index.
    s.handle(json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": path_to_uri(&a)}}}), &mut out);
    // Modify c.cpp on disk while full build is in flight, and simulate watcher Msg::Fs consumed by partial index.
    std::fs::write(&c, "struct NewC {};\n").unwrap();
    s.fs_dirty_during_build.insert(c.clone());
    s.fs_dirty.insert(c.clone());
    s.apply_pending();
    assert!(s.fs_dirty.is_empty(), "partial index consumed fs_dirty");

    // Full index built from old disk lands; fs_dirty_during_build must replay c.cpp and a.cpp must reflect DiskA.
    s.finish_full_index(full_snapshot, 15.0, &mut out);
    assert_eq!(doc_symbol_names(&mut s, &a), vec!["DiskA"]);
    assert_eq!(doc_symbol_names(&mut s, &c), vec!["NewC"]);
}

#[test]
fn late_partial_index_after_full_index_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    std::fs::write(&a, "struct A {};\n").unwrap();
    std::fs::write(&b, "struct B {};\n").unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    let mut out = Vec::new();
    let full = build_index_for(&cdb_path, None);
    s.finish_full_index(full, 10.0, &mut out);
    assert!(!s.partial_index && s.building.is_none());

    // A delayed partial index must be discarded rather than overwriting the full index.
    let partial = build_index_for(&cdb_path, Some(&[a.clone()]));
    out.clear();
    s.install_partial_index(partial, 5.0, &mut out);
    assert!(!s.partial_index);
    assert!(out.is_empty());
    assert_eq!(doc_symbol_names(&mut s, &b), vec!["B"]);
}

#[test]
fn deferred_warm_does_not_block_refresh_and_warms_on_idle_or_document_link() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/common.h");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    let a_src = "#include \"common.h\"\n#if 0\nint dead_a;\n#endif\nint live_a;\n";
    let b_src = "#if 0\nint dead_b;\n#endif\nint live_b;\n";
    std::fs::write(&hdr, "int h = 1;\n").unwrap();
    std::fs::write(&a, a_src).unwrap();
    std::fs::write(&b, b_src).unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());
    s.caps.token_refresh = true;
    s.caps.inactive_regions = true;
    let mut out = Vec::new();
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": a_src}}}), &mut out);
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&b), "text": b_src}}}), &mut out);

    let full = build_index_for(&cdb_path, None);
    s.finish_full_index(full, 10.0, &mut out);
    assert!(out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"));
    // Both docs are queued for idle warming rather than blocking finish_full_index.
    assert!(!s.index().unwrap().has_inactive_regions(&a));
    assert!(!s.index().unwrap().has_inactive_regions(&b));
    assert_eq!(s.warm_pending.len(), 2);

    // Requesting documentLink on a.cpp warms a.cpp on demand and publishes its inactive regions.
    out.clear();
    s.handle(json!({"id": 30, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": path_to_uri(&a)}}}), &mut out);
    let links = out[0]["result"].as_array().expect("documentLink array");
    assert_eq!(links.len(), 1, "expected #include link to common.h: {links:?}");
    assert_eq!(links[0]["target"], path_to_uri(&hdr));
    assert!(out.iter().any(|m| m["method"] == "textDocument/inactiveRegions"), "on-demand warm must publish inactiveRegions");

    // Idle warming warms remaining b.cpp and publishes its inactive regions.
    out.clear();
    assert!(s.warm_one_pending(&mut out));
    assert!(s.index().unwrap().has_inactive_regions(&b));
    assert!(out.iter().any(|m| m["method"] == "textDocument/inactiveRegions" && m["params"]["textDocument"]["uri"] == path_to_uri(&b)));
    assert!(!s.warm_one_pending(&mut out));
}

#[test]
fn background_two_stage_startup_delivers_partial_then_full_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/common.h");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let c = format!("{root}/c.cpp");
    let a_src = "#include \"common.h\"\nint fn_a(Common v) { return v.n; }\n";
    std::fs::write(&hdr, "struct Common { int n; };\n").unwrap();
    std::fs::write(&a, a_src).unwrap();
    std::fs::write(&b, "int fn_b() { return 1; }\n").unwrap();
    std::fs::write(&c, "int fn_c() { return 2; }\n").unwrap();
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

    let (tx, rx) = channel();
    let mut s = Server::new(None);
    s.background = true;
    s.partial_min_tus = 2;
    s.events = Some(tx);
    // Pre-populate startup_open (simulating didOpen arriving before cdb finishes loading).
    s.startup_open.lock().unwrap().insert(crate::pp::vfs::path_key(&a), a.clone());

    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {
            "rootUri": path_to_uri(&root),
            "capabilities": {"workspace": {"semanticTokens": {"refreshSupport": true}}}
        }}),
        &mut out,
    );
    s.handle(json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": a_src}}}), &mut out);

    let mut saw_partial = false;
    let mut partial_result_id = None;
    loop {
        match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            Msg::PartialIndex(idx, ms) => {
                assert!(idx.file_index(&a).is_some() && idx.file_index(&hdr).is_some());
                assert!(idx.file_index(&b).is_none() && idx.file_index(&c).is_none());
                out.clear();
                s.install_partial_index(*idx, ms, &mut out);
                out.clear();
                s.handle(json!({"id": 2, "method": "textDocument/semanticTokens/full", "params": {"textDocument": {"uri": path_to_uri(&a)}}}), &mut out);
                partial_result_id = out[0]["result"]["resultId"].as_str().map(str::to_owned);
                assert!(partial_result_id.is_some());
                saw_partial = true;
            }
            Msg::Indexed(idx, ms) => {
                out.clear();
                s.finish_full_index(*idx, ms, &mut out);
                break;
            }
            _ => continue,
        }
    }
    assert!(saw_partial, "expected Msg::PartialIndex before Msg::Indexed");

    // semanticTokens/full/delta using the partial resultId must succeed cleanly after full swap.
    out.clear();
    s.handle(
        json!({"id": 3, "method": "textDocument/semanticTokens/full/delta", "params": {
            "textDocument": {"uri": path_to_uri(&a)},
            "previousResultId": partial_result_id.unwrap()
        }}),
        &mut out,
    );
    assert!(out[0].get("error").is_none(), "delta after swap must not error: {}", out[0]);
    assert!(out[0]["result"].get("edits").is_some() || out[0]["result"].get("data").is_some());
}

#[test]
fn prefers_compile_commands_bin_over_json() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, "#ifdef FROM_BIN\nint bin_symbol = 1;\n#else\nint json_symbol = 2;\n#endif\n").unwrap();

    // JSON defines nothing; BIN defines FROM_BIN.
    let json = serde_json::json!([
        {"directory": &root, "file": &a, "arguments": ["clang++", "-c", &a]}
    ]);
    std::fs::write(dir.path().join("compile_commands.json"), json.to_string()).unwrap();
    let bin = crate::workspace::compile_commands::CompileDb::encode_bin(&[
        (&a, &root, &["clang++", "-DFROM_BIN", "-c", &a]),
    ]);
    std::fs::write(dir.path().join("compile_commands.bin"), &bin).unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root)}}), &mut out);
    let idx = s.index.as_ref().unwrap();
    assert!(!idx.db.lookup("bin_symbol").is_empty(), "compile_commands.bin must be preferred over .json");
    assert!(idx.db.lookup("json_symbol").is_empty());
}

#[test]
fn incremental_cdb_reload_adds_updates_and_removes_tus() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let c = format!("{root}/c.cpp");
    let d = format!("{root}/d.cpp");
    std::fs::write(&a, "int stay_a = 1;\n").unwrap();
    std::fs::write(&b, "#ifdef FLAG_V2\nint b_v2 = 2;\n#else\nint b_v1 = 1;\n#endif\n").unwrap();
    std::fs::write(&c, "int added_c = 3;\n").unwrap();
    std::fs::write(&d, "int removed_d = 4;\n").unwrap();

    let bin_path = dir.path().join("compile_commands.bin");
    let bin_v1 = crate::workspace::compile_commands::CompileDb::encode_bin(&[
        (&a, &root, &["clang++", "-c", &a]),
        (&b, &root, &["clang++", "-c", &b]),
        (&d, &root, &["clang++", "-c", &d]),
    ]);
    std::fs::write(&bin_path, &bin_v1).unwrap();

    let mut s = Server::new(Some(bin_path.clone()));
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {
            "rootUri": path_to_uri(&root),
            "capabilities": {"workspace": {"semanticTokens": {"refreshSupport": true}}}
        }}),
        &mut out,
    );
    assert!(!s.index.as_ref().unwrap().db.lookup("stay_a").is_empty());
    assert!(!s.index.as_ref().unwrap().db.lookup("b_v1").is_empty());
    assert!(!s.index.as_ref().unwrap().db.lookup("removed_d").is_empty());
    assert!(s.index.as_ref().unwrap().db.lookup("added_c").is_empty());

    // Update compile_commands.bin: keep A unchanged, toggle B to -DFLAG_V2, add C, remove D.
    let bin_v2 = crate::workspace::compile_commands::CompileDb::encode_bin(&[
        (&a, &root, &["clang++", "-c", &a]),
        (&b, &root, &["clang++", "-DFLAG_V2", "-c", &b]),
        (&c, &root, &["clang++", "-c", &c]),
    ]);
    std::fs::write(&bin_path, &bin_v2).unwrap();

    out.clear();
    s.reload_cdb(&mut out);
    let idx = s.index.as_ref().unwrap();
    assert!(!idx.db.lookup("stay_a").is_empty(), "unchanged TU A must stay indexed");
    assert!(!idx.db.lookup("b_v2").is_empty(), "flag-changed TU B must reflect new define");
    assert!(idx.db.lookup("b_v1").is_empty(), "old TU B symbol must be gone");
    assert!(!idx.db.lookup("added_c").is_empty(), "added TU C must be indexed");
    assert!(idx.db.lookup("removed_d").is_empty(), "removed TU D must be dropped");
    assert!(
        out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"),
        "incremental CDB reload must trigger semanticTokens/refresh"
    );

    // Reloading again with no changes must be a no-op (no refresh).
    out.clear();
    s.reload_cdb(&mut out);
    assert!(out.is_empty(), "unchanged CDB reload must be a no-op");
}

#[test]
fn cdb_change_during_background_build_replays_after_finish() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    std::fs::write(&a, "int sym_a = 1;\n").unwrap();
    std::fs::write(&b, "int sym_b = 2;\n").unwrap();

    let bin_path = dir.path().join("compile_commands.bin");
    let bin_v1 = crate::workspace::compile_commands::CompileDb::encode_bin(&[(&a, &root, &["clang++", "-c", &a])]);
    std::fs::write(&bin_path, &bin_v1).unwrap();

    let mut s = Server::new(Some(bin_path.clone()));
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root)}}), &mut out);
    assert!(s.index.as_ref().unwrap().db.lookup("sym_b").is_empty());

    // Simulate a CDB change arriving while a full build is in flight.
    let bin_v2 = crate::workspace::compile_commands::CompileDb::encode_bin(&[
        (&a, &root, &["clang++", "-c", &a]),
        (&b, &root, &["clang++", "-c", &b]),
    ]);
    std::fs::write(&bin_path, &bin_v2).unwrap();
    s.cdb_reload_after_build = true;
    let built_v1 = crate::workspace::index::Index::build(
        crate::workspace::compile_commands::CompileDb::from_bin(&bin_v1).unwrap(),
        crate::workspace::index::IndexConfig::default(),
    );
    out.clear();
    s.finish_full_index(built_v1, 10.0, &mut out);

    let idx = s.index.as_ref().unwrap();
    assert!(!idx.db.lookup("sym_a").is_empty());
    assert!(!idx.db.lookup("sym_b").is_empty(), "deferred CDB reload must replay after full index lands");
    assert!(!s.cdb_reload_after_build);
}

#[test]
fn definition_toggles_between_def_and_decl() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().replace('\\', "/");
    let hdr = format!("{root}/foo.h");
    let cpp = format!("{root}/foo.cpp");
    let hdr_src = "struct Foo {\n    Foo();\n    void bar();\n};\nvoid free_fn();\n";
    let cpp_src = concat!(
        "#include \"foo.h\"\n",
        "static void helper();\n",
        "Foo::Foo() {}\n",
        "void Foo::bar() {}\n",
        "void free_fn() {}\n",
        "static void helper() {}\n",
        "static void only_def() {}\n",
    );
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&cpp, cpp_src).unwrap();
    std::fs::write(
        dir.path().join("compile_commands.json"),
        serde_json::to_string(&json!([
            {"directory": root, "file": "foo.cpp", "arguments": ["clang++", "-c", "foo.cpp"]}
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root)}}), &mut out);

    let def_at = |s: &mut Server, path: &str, line: u32, ch: u32| -> Vec<(String, u32)> {
        let mut o = Vec::new();
        s.handle(
            json!({"id": 10, "method": "textDocument/definition", "params": {"textDocument": {"uri": path_to_uri(path)}, "position": {"line": line, "character": ch}}}),
            &mut o,
        );
        o[0]["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| (v["uri"].as_str().unwrap().to_owned(), v["range"]["start"]["line"].as_u64().unwrap() as u32))
            .collect()
    };

    let hdr_uri = path_to_uri(&hdr);
    let cpp_uri = path_to_uri(&cpp);

    // Constructor: cpp <-> header
    assert_eq!(def_at(&mut s, &cpp, 2, 6), vec![(hdr_uri.clone(), 1)]);
    assert_eq!(def_at(&mut s, &hdr, 1, 5), vec![(cpp_uri.clone(), 2)]);

    // Member function: cpp <-> header
    assert_eq!(def_at(&mut s, &cpp, 3, 11), vec![(hdr_uri.clone(), 2)]);
    assert_eq!(def_at(&mut s, &hdr, 2, 10), vec![(cpp_uri.clone(), 3)]);

    // Free function: cpp <-> header
    assert_eq!(def_at(&mut s, &cpp, 4, 6), vec![(hdr_uri.clone(), 4)]);
    assert_eq!(def_at(&mut s, &hdr, 4, 6), vec![(cpp_uri.clone(), 4)]);

    // Same-file forward declaration: def <-> decl
    assert_eq!(def_at(&mut s, &cpp, 5, 13), vec![(cpp_uri.clone(), 1)]);
    assert_eq!(def_at(&mut s, &cpp, 1, 13), vec![(cpp_uri.clone(), 5)]);

    // Single-site definition with no separate declaration still returns [].
    assert!(def_at(&mut s, &cpp, 6, 13).is_empty());
}

#[test]
fn cancelled_semantic_diagnostics_retried_on_idle_clears_stale() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let bad = "struct S { int x; };\nint f(S s) { return s.missing; }\n";
    let fixed = "struct S { int x; };\nint f(S s) { return s.x; }\n";
    std::fs::write(&a, bad).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.set_diagnostics(Some(crate::diagnostics::DiagnosticsMode::Semantic));
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}),
        &mut out,
    );
    out.clear();

    // Open with an unknown-member error -> publishes 1 diagnostic.
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 1, "text": bad}}}),
        &mut out,
    );
    let notif1 = out
        .iter()
        .find(|m| m["method"] == "textDocument/publishDiagnostics")
        .expect("expected initial publishDiagnostics");
    assert_eq!(notif1["params"]["diagnostics"].as_array().unwrap().len(), 1);
    assert!(s.diag_pending.is_empty());

    // Edit to fix the error and apply to the index, then simulate a cancelled semantic pass
    // by queueing the document in `diag_pending` (as `publish_diagnostics` does on cancellation).
    out.clear();
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 2}, "contentChanges": [{"text": fixed}]}}),
        &mut out,
    );
    assert!(s.apply_pending());
    s.diag_pending.insert(std::path::PathBuf::from(&a));

    // Idle flush retries the cancelled diagnostic pass, clears `diag_pending`,
    // and publishes an empty diagnostic list replacing the stale error.
    assert!(s.flush_pending_diagnostics(&mut out));
    assert!(s.diag_pending.is_empty());
    let notif2 = out
        .iter()
        .find(|m| m["method"] == "textDocument/publishDiagnostics")
        .expect("expected retry publishDiagnostics");
    assert_eq!(notif2["params"]["version"], 2);
    assert!(notif2["params"]["diagnostics"].as_array().unwrap().is_empty(), "stale diagnostic must be cleared: {notif2}");

    // Closing a document removes any pending retry entry.
    s.diag_pending.insert(std::path::PathBuf::from(&a));
    s.handle(
        json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": path_to_uri(&a)}}}),
        &mut out,
    );
    assert!(s.diag_pending.is_empty());
}

#[test]
fn did_change_diagnostics_debounced_across_completion_and_flushed_on_deadline_or_save() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let clean = "struct S { int x; };\nint f(S s) {\n    int last = s.x;\n    return last;\n}\n";
    let mid_typing = "struct S { int x; };\nint f(S s) {\n    int last = s.x;\n    las\n    return last;\n}\n";
    std::fs::write(&a, clean).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "initializationOptions": {"diagnostics": "all"}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 1, "text": clean}}}),
        &mut out,
    );
    out.clear();

    // Simulate live background server mode so didChange arms the 500 ms diagnostic debounce.
    s.background = true;
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 2}, "contentChanges": [{"text": mid_typing}]}}),
        &mut out,
    );
    assert!(s.diag_due.is_some());
    assert!(s.diag_pending.contains(std::path::Path::new(&a)));

    // An immediate completion request re-indexes the buffer, but must NOT publish diagnostics
    // while the 500 ms debounce hold is active.
    s.handle(
        json!({"id": 2, "method": "textDocument/completion", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 3, "character": 7}}}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "textDocument/publishDiagnostics"),
        "completion during debounce window must not publish diagnostics: {out:?}"
    );
    assert!(!s.flush_pending_diagnostics(&mut out), "flush before deadline must stay held");

    // Once the deadline expires, flush_pending_diagnostics publishes the diagnostics.
    s.diag_due = Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    assert!(s.flush_pending_diagnostics(&mut out));
    let notif = out
        .iter()
        .find(|m| m["method"] == "textDocument/publishDiagnostics")
        .expect("expected publishDiagnostics after debounce deadline");
    assert_eq!(notif["params"]["version"], 2);
    assert!(!notif["params"]["diagnostics"].as_array().unwrap().is_empty());

    // A subsequent edit followed by didSave flushes immediately without waiting for the deadline.
    out.clear();
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 3}, "contentChanges": [{"text": clean}]}}),
        &mut out,
    );
    // Apply via completion first so didSave sees applied.changed == false (Opus N1).
    s.handle(
        json!({"id": 3, "method": "textDocument/completion", "params": {"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 3, "character": 11}}}),
        &mut out,
    );
    assert!(!out.iter().any(|m| m["method"] == "textDocument/publishDiagnostics"));
    s.handle(
        json!({"method": "textDocument/didSave", "params": {"textDocument": {"uri": path_to_uri(&a)}}}),
        &mut out,
    );
    let save_notif = out
        .iter()
        .find(|m| m["method"] == "textDocument/publishDiagnostics")
        .expect("didSave must flush held diagnostics immediately");
    assert_eq!(save_notif["params"]["version"], 3);
    assert!(save_notif["params"]["diagnostics"].as_array().unwrap().is_empty());
}

#[test]
fn background_did_open_defers_diagnostics_and_preserves_debounce() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let c = format!("{root}/c.cpp");
    let clean = "struct S { int x; };\nint f(S s) { return s.x; }\n";
    let broken = "struct S { int x; };\nint f(S s) { return s.missing; }\n";
    std::fs::write(&a, clean).unwrap();
    std::fs::write(&b, clean).unwrap();
    std::fs::write(&c, clean).unwrap();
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
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "initializationOptions": {"diagnostics": "all"}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 1, "text": clean}}}),
        &mut out,
    );
    out.clear();

    // In background mode, a pending edit arms diag_due; opening another file applies it
    // (setting regions_dirty = true and changed = true), but must NOT synchronously publish
    // diagnostics or clear diag_due.
    s.background = true;
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 2}, "contentChanges": [{"text": broken}]}}),
        &mut out,
    );
    let due_before = s.diag_due.expect("didChange must arm diag_due");

    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&b), "version": 1, "text": clean}}}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "textDocument/publishDiagnostics"),
        "background didOpen must not synchronously publish diagnostics: {out:?}"
    );
    assert!(!s.regions_dirty);
    assert_eq!(s.diag_due, Some(due_before), "didOpen must preserve typing debounce deadline");
    assert!(s.diag_pending.contains(std::path::Path::new(&a)));
    assert!(s.diag_pending.contains(std::path::Path::new(&b)));

    // Opening an unchanged file when regions_dirty is already set (changed == false) must not
    // synchronously publish diagnostics or re-queue unrelated docs into diag_pending.
    out.clear();
    s.diag_pending.clear();
    s.regions_dirty = true;
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&c), "version": 1, "text": clean}}}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "textDocument/publishDiagnostics"),
        "unchanged background didOpen must not synchronously publish diagnostics: {out:?}"
    );
    assert!(!s.regions_dirty);
    assert!(s.diag_pending.is_empty());
}

#[test]
fn publish_all_diagnostics_cancels_on_pending_input_and_queues_remaining() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let a = format!("{root}/a.cpp");
    let b = format!("{root}/b.cpp");
    let bad = "struct S { int x; };\nint f(S s) { return s.missing; }\n";
    std::fs::write(&a, bad).unwrap();
    std::fs::write(&b, bad).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([
            {"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]},
            {"directory": root, "file": "b.cpp", "arguments": ["clang++", "-c", "b.cpp"]},
        ]))
        .unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.set_diagnostics(Some(crate::diagnostics::DiagnosticsMode::Semantic));
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 1, "text": bad}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&b), "version": 1, "text": bad}}}),
        &mut out,
    );
    out.clear();
    s.diag_cache.clear();
    s.diag_pending.clear();

    // Simulate a queued RPC request in rx/queue (input_seq > consumed_seq).
    s.background = true;
    s.input_seq.fetch_add(1, std::sync::atomic::Ordering::Release);
    assert!(s.has_pending_input());

    s.publish_all_diagnostics(&mut out);
    assert!(
        !out.iter().any(|m| m["method"] == "textDocument/publishDiagnostics"),
        "publish_all_diagnostics must cancel immediately on pending input: {out:?}"
    );
    assert!(s.diag_pending.contains(std::path::Path::new(&a)), "cancelled doc must be queued");
    assert!(s.diag_pending.contains(std::path::Path::new(&b)), "remaining unvisited doc must be queued");

    // Once the pending request is consumed, idle flush publishes both documents.
    s.consumed_seq += 1;
    assert!(!s.has_pending_input());
    assert!(s.flush_pending_diagnostics(&mut out));
    assert!(s.diag_pending.is_empty());
    let published = out.iter().filter(|m| m["method"] == "textDocument/publishDiagnostics").count();
    assert_eq!(published, 2);
}

#[test]
fn move_definition_emits_focus_and_versioned_document_changes() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path().join("foo.h");
    let cpp = dir.path().join("foo.cpp");
    let h_src = "struct Foo {\n    int bar() { return 1; }\n};\n";
    let cpp_src = "#include \"foo.h\"\n";
    std::fs::write(&h, h_src).unwrap();
    std::fs::write(&cpp, cpp_src).unwrap();
    let dir_str = dir.path().to_str().unwrap().replace('\\', "/");
    let h_path = h.to_str().unwrap().replace('\\', "/");
    let cpp_path = cpp.to_str().unwrap().replace('\\', "/");
    std::fs::write(
        dir.path().join("compile_commands.json"),
        serde_json::to_string(&json!([{"directory": dir_str, "file": cpp_path, "command": format!("clang++ -c {cpp_path}")}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": path_to_uri(&dir.path().to_str().unwrap().replace('\\', "/")),
                "capabilities": {
                    "textDocument": {
                        "codeAction": {
                            "dataSupport": true,
                            "resolveSupport": {"properties": ["edit"]}
                        }
                    },
                    "workspace": {
                        "workspaceEdit": {"documentChanges": true}
                    }
                }
            }
        }),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&h_path), "version": 5, "text": h_src}}}),
        &mut out,
    );
    out.clear();
    s.handle(
        json!({
            "id": 2,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": {"uri": path_to_uri(&h_path)},
                "range": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 11}},
                "context": {"diagnostics": []}
            }
        }),
        &mut out,
    );
    let actions = out[0]["result"].as_array().unwrap();
    let mv = actions.iter().find(|a| a["title"].as_str().unwrap_or("").contains("Move")).expect("move action");
    let mv_clone = mv.clone();
    out.clear();
    s.handle(json!({"id": 3, "method": "codeAction/resolve", "params": mv_clone}), &mut out);
    let resolved = &out[0]["result"];
    let doc_changes = resolved["edit"]["documentChanges"].as_array().expect("documentChanges");
    assert_eq!(doc_changes.len(), 2);
    let h_dc = doc_changes.iter().find(|dc| dc["textDocument"]["uri"] == path_to_uri(&h_path)).expect("header edit");
    assert_eq!(h_dc["textDocument"]["version"], 5);
    let cpp_dc = doc_changes.iter().find(|dc| dc["textDocument"]["uri"] == path_to_uri(&cpp_path)).expect("cpp edit");
    assert!(cpp_dc["textDocument"]["version"].is_null());
    assert_eq!(resolved["focus"]["uri"], path_to_uri(&cpp_path));
    assert_eq!(resolved["focus"]["editIndex"], 0);
}

#[test]
fn overlay_edited_header_propagates_macro_and_symbol_to_open_includer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/cfg.h");
    let cpp = format!("{root}/main.cpp");
    let hdr_disk = "#define ENABLE_EXTRA 0\nstruct Base { int a; };\n";
    let hdr_edited = "#define ENABLE_EXTRA 1\nstruct Base { int a; int added; };\n";
    let cpp_src = "#include \"cfg.h\"\n#if ENABLE_EXTRA\nint extra_fn() { return 1; }\n#endif\nint always_fn(Base b) { return b.added; }\n";
    std::fs::write(&hdr, hdr_disk).unwrap();
    std::fs::write(&cpp, cpp_src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "main.cpp", "arguments": ["clang++", "-c", "main.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "initializationOptions": {"diagnostics": "all"}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&cpp), "version": 1, "text": cpp_src}}}),
        &mut out,
    );
    let cpp_uri = path_to_uri(&cpp);
    let init_diags = out
        .iter()
        .rev()
        .find(|m| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == cpp_uri)
        .expect("expected initial diagnostics for main.cpp");
    assert!(
        !init_diags["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "initially Base::added is missing so main.cpp must have a diagnostic"
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&hdr), "version": 1, "text": hdr_disk}}}),
        &mut out,
    );
    assert_eq!(doc_symbol_names(&mut s, &cpp), vec!["always_fn"]);

    // Edit cfg.h in-memory only (disk still has ENABLE_EXTRA 0 and no `added` field).
    out.clear();
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&hdr), "version": 2}, "contentChanges": [{"text": hdr_edited}]}}),
        &mut out,
    );
    s.handle(
        json!({"id": 2, "method": "textDocument/documentSymbol", "params": {"textDocument": {"uri": path_to_uri(&cpp)}}}),
        &mut out,
    );
    let syms: Vec<&str> = out
        .iter()
        .find(|m| m["id"] == 2)
        .and_then(|m| m["result"].as_array())
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(syms.contains(&"extra_fn"), "expected extra_fn after overlay header edit: {syms:?}");
    let cpp_diags = out
        .iter()
        .rev()
        .find(|m| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == cpp_uri)
        .expect("expected refreshed diagnostics for open includer");
    assert!(
        cpp_diags["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "open includer should see Base::added from overlay header: {cpp_diags}"
    );

    // Closing cfg.h without saving reverts overlay to disk and re-hides extra_fn.
    out.clear();
    s.handle(
        json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": path_to_uri(&hdr)}}}),
        &mut out,
    );
    assert_eq!(doc_symbol_names(&mut s, &cpp), vec!["always_fn"]);
}

#[test]
fn overlay_memory_only_header_resolves_include_indexes_and_cleans_up_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let cpp = format!("{root}/main.cpp");
    let vhdr = format!("{root}/virtual_only.h");
    let nested_vhdr = format!("{root}/sub/nested_virtual.h");
    let cpp_initial = "int base = 1;\n";
    let cpp_with_inc = "#include \"virtual_only.h\"\nint use_v(VirtualType x, NestedVirtual y) { return x.v + y.n; }\n";
    let vhdr_src = "#include \"sub/nested_virtual.h\"\nstruct VirtualType { int v; };\n";
    std::fs::write(&cpp, cpp_initial).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "main.cpp", "arguments": ["clang++", "-c", "main.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "initializationOptions": {"diagnostics": "all"}}}),
        &mut out,
    );
    // Open main.cpp first so the disk DirFilter for `root` is already built and cached.
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&cpp), "version": 1, "text": cpp_initial}}}),
        &mut out,
    );

    // Open a brand-new header that does NOT exist on disk, then #include it from main.cpp.
    // Use background=false? didOpen doesn't immediately apply; didChange on main.cpp applies
    // and exercises OverlayFs DirFilter bypass + Index::update pending header loop.
    // Put a memory-only header in a non-existent subdirectory directly in OverlayStore
    // (not in docs) to guarantee Index::update's `pending` header loop indexes it.
    s.overlay.put(&nested_vhdr, std::sync::Arc::from("struct NestedVirtual { int n; };\n"));
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&vhdr), "version": 1, "text": vhdr_src}}}),
        &mut out,
    );
    out.clear();
    s.handle(
        json!({"method": "textDocument/didChange", "params": {"textDocument": {"uri": path_to_uri(&cpp), "version": 2}, "contentChanges": [{"text": cpp_with_inc}]}}),
        &mut out,
    );
    assert!(s.apply_pending() || s.index().unwrap().file_index(&vhdr).is_some());

    // #include link resolves to the memory-only header and both VirtualType & NestedVirtual are indexed.
    out.clear();
    s.handle(
        json!({"id": 2, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": path_to_uri(&cpp)}}}),
        &mut out,
    );
    let links = out[0]["result"].as_array().unwrap();
    assert_eq!(links.len(), 1, "expected #include link to virtual_only.h: {links:?}");
    assert_eq!(links[0]["target"], path_to_uri(&vhdr));
    assert!(!s.index().unwrap().db.lookup("VirtualType").is_empty());
    assert!(
        !s.index().unwrap().db.lookup("NestedVirtual").is_empty(),
        "memory-only header in pending loop must be indexed rather than removed"
    );

    // Definition on VirtualType in main.cpp jumps to virtual_only.h.
    out.clear();
    s.handle(
        json!({"id": 3, "method": "textDocument/definition", "params": {"textDocument": {"uri": path_to_uri(&cpp)}, "position": {"line": 1, "character": 12}}}),
        &mut out,
    );
    let defs = out[0]["result"].as_array().unwrap();
    assert!(
        defs.iter().any(|d| d["uri"] == path_to_uri(&vhdr)),
        "expected definition in virtual_only.h: {defs:?}"
    );

    // Closing the memory-only header removes it from the index and breaks the #include link.
    out.clear();
    s.handle(
        json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": path_to_uri(&vhdr)}}}),
        &mut out,
    );
    s.apply_pending();
    assert!(s.index().unwrap().file_index(&vhdr).is_none());
    assert!(s.index().unwrap().db.lookup("VirtualType").is_empty());
    out.clear();
    s.handle(
        json!({"id": 4, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": path_to_uri(&cpp)}}}),
        &mut out,
    );
    let link_resp = out.iter().find(|m| m["id"] == 4).unwrap();
    assert!(
        link_resp["result"].as_array().unwrap().is_empty(),
        "closed memory-only header must no longer resolve: {link_resp}"
    );
}

#[test]
fn overlay_deletions_hides_disk_header_and_restores_when_cleared() {
    use crate::pp::vfs::{FileProvider, OverlayFs};
    use crate::query::TextSource;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/gone.h");
    let cpp = format!("{root}/main.cpp");
    let hdr_src = "struct GoneType { int g; };\n";
    let cpp_src = "#include \"gone.h\"\nint use_g(GoneType x) { return x.g; }\n";
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&cpp, cpp_src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        serde_json::to_string(&json!([{"directory": root, "file": "main.cpp", "arguments": ["clang++", "-c", "main.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(
        json!({"id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "initializationOptions": {"diagnostics": "all"}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&cpp), "version": 1, "text": cpp_src}}}),
        &mut out,
    );
    assert!(!s.index().unwrap().db.lookup("GoneType").is_empty());

    // Virtually delete gone.h via lightspeed/setOverlayDeletions.
    out.clear();
    s.handle(
        json!({"method": "lightspeed/setOverlayDeletions", "params": {"uris": [path_to_uri(&hdr)]}}),
        &mut out,
    );
    assert!(s.index().unwrap().db.lookup("GoneType").is_empty(), "tombstoned header symbols must be removed");
    assert!(s.index().unwrap().file_index(&hdr).is_none(), "tombstoned header must be removed from index");
    {
        let ov = super::Overlay(&s.docs, s.index.as_ref());
        assert!(ov.text(&hdr).is_none(), "Overlay::text must return None for tombstoned file");
        assert!(ov.text_checked(&hdr).is_none(), "Overlay::text_checked must return None for tombstoned file");
    }
    let cpp_uri = path_to_uri(&cpp);
    let del_diags = out
        .iter()
        .rev()
        .find(|m| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == cpp_uri)
        .expect("expected diagnostics refresh after tombstone");
    assert!(
        !del_diags["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "expected missing-include / unknown-type diagnostic for tombstoned header: {del_diags}"
    );

    // Even if the tombstoned header is opened as empty in docs, OverlayFs::exists stays false.
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&hdr), "version": 1, "text": ""}}}),
        &mut out,
    );
    assert!(
        !OverlayFs::new(s.overlay.clone()).exists(&hdr),
        "OverlayFs::exists must stay false for tombstoned file even if opened empty"
    );
    out.clear();
    s.handle(
        json!({"id": 2, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": path_to_uri(&cpp)}}}),
        &mut out,
    );
    assert!(out[0]["result"].as_array().unwrap().is_empty(), "tombstoned #include must not resolve");
    s.handle(
        json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": path_to_uri(&hdr)}}}),
        &mut out,
    );

    // Clear all tombstones -> disk header restores cleanly and diagnostics clear.
    out.clear();
    s.handle(
        json!({"method": "lightspeed/setOverlayDeletions", "params": {"uris": []}}),
        &mut out,
    );
    assert!(!s.index().unwrap().db.lookup("GoneType").is_empty(), "restored header symbols must re-index");
    let restored_diags = out
        .iter()
        .rev()
        .find(|m| m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == cpp_uri)
        .expect("expected diagnostics refresh after restore");
    assert!(
        restored_diags["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "restored header should clear diagnostics: {restored_diags}"
    );
    out.clear();
    s.handle(
        json!({"id": 3, "method": "textDocument/documentLink", "params": {"textDocument": {"uri": path_to_uri(&cpp)}}}),
        &mut out,
    );
    let links = out[0]["result"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["target"], path_to_uri(&hdr));
}

#[test]
fn tombstone_during_background_build_replays_on_full_index_swap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    let hdr = format!("{root}/gone.h");
    let a = format!("{root}/a.cpp");
    let cdb_path = format!("{root}/compile_commands.json");
    let hdr_src = "#define GONE_ACTIVE 1\nstruct GoneDuringBuild {};\n";
    let a_src = "#include \"gone.h\"\n#ifdef GONE_ACTIVE\nint active_only() { return 1; }\n#endif\nint a_fn() { return 0; }\n";
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&a, a_src).unwrap();
    std::fs::write(
        &cdb_path,
        serde_json::to_string(&json!([{"directory": root, "file": "a.cpp", "arguments": ["clang++", "-c", "a.cpp"]}])).unwrap(),
    )
    .unwrap();

    let mut s = Server::new(None);
    s.background = true;
    s.building = Some(std::sync::Arc::default());

    // Full index snapshot built from disk (sharing Server's OverlayStore, as start_index does)
    // before the tombstone notification arrives.
    let cdb = crate::workspace::compile_commands::CompileDb::load(std::path::Path::new(&cdb_path)).unwrap();
    let full = crate::workspace::index::Index::build_with_overlay(
        cdb,
        crate::workspace::index::IndexConfig { cache: None, ..Default::default() },
        None,
        s.overlay.clone(),
    );
    assert!(!full.db.lookup("GoneDuringBuild").is_empty());
    assert!(!full.db.lookup("active_only").is_empty());

    let mut out = Vec::new();
    // Open BOTH gone.h and its includer a.cpp, then tombstone the open gone.h during the build.
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&hdr), "version": 1, "text": ""}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "version": 1, "text": a_src}}}),
        &mut out,
    );
    s.handle(
        json!({"method": "lightspeed/setOverlayDeletions", "params": {"uris": [path_to_uri(&hdr)]}}),
        &mut out,
    );

    // Full index lands; the tombstone recorded during the build must remove the open header
    // and invalidate its dependent a.cpp so `active_only` disappears.
    s.finish_full_index(full, 10.0, &mut out);
    let idx = s.index().unwrap();
    assert!(idx.db.lookup("GoneDuringBuild").is_empty(), "tombstone during build must remove open header after full swap");
    assert!(idx.file_index(&hdr).is_none());
    assert!(idx.db.lookup("active_only").is_empty(), "dependent a.cpp must be re-analyzed without tombstoned header");
}



