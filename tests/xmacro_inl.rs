//! X-macro / unguarded `.inl` include context indexing, cache invalidation, and rename safety.

use lightspeed::pp::vfs::clear_dir_cache;
use lightspeed::query::{DiskText, Query};
use lightspeed::store::CacheConfig;
use lightspeed::symbols::{SymbolFlags, SymbolKind};
use lightspeed::workspace::compile_commands::CompileDb;
use lightspeed::workspace::index::{Index, IndexConfig};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const TPL_INL: &str = "\
class MY_CLASS {
public:
    MY_CLASS();
    ~MY_CLASS();
    MY_DEPRECATED(1, \"old\") int legacy() const;
    int len() const;
};
";

const TYPES_H_FOO_BAR: &str = "\
#pragma once
#define MY_DEPRECATED(Version, Message)
#define MY_CLASS Foo
#include \"tpl.h.inl\"
#undef MY_CLASS
#define MY_CLASS Bar
#include \"tpl.h.inl\"
#undef MY_CLASS
#undef MY_DEPRECATED
";

const TYPES_H_BAZ_BAR: &str = "\
#pragma once
#define MY_DEPRECATED(Version, Message)
#define MY_CLASS Baz
#include \"tpl.h.inl\"
#undef MY_CLASS
#define MY_CLASS Bar
#include \"tpl.h.inl\"
#undef MY_CLASS
#undef MY_DEPRECATED
";

const MAIN_CPP: &str = "\
#include \"my_types.h\"
int use(Foo& a, Bar& b) {
    return a.len() + b.len();
}
";

fn build_index(root: &str, cache: Option<&std::path::Path>) -> Index {
    clear_dir_cache();
    let json = format!(
        r#"[{{"directory":"{root}","file":"main.cpp","arguments":["clang++","-c","main.cpp","-I","{root}"]}}]"#
    );
    let cdb = CompileDb::from_json(&json).unwrap();
    let cfg = IndexConfig { cache: cache.map(CacheConfig::at), ..IndexConfig::default() };
    Index::build(cdb, cfg)
}

fn find_class(idx: &Index, name: &str) -> Option<lightspeed::SymbolId> {
    idx.db.lookup(name).iter().copied().find(|&id| {
        let s = idx.db.symbols()[id];
        s.kind == SymbolKind::Class && s.flags.contains(SymbolFlags::DEFINITION)
    })
}

fn find_method(idx: &Index, class_name: &str, method_name: &str) -> Option<lightspeed::SymbolId> {
    let cls = find_class(idx, class_name)?;
    idx.db.lookup(method_name).iter().copied().find(|&id| {
        let s = idx.db.symbols()[id];
        s.parent == Some(cls) && matches!(s.kind, SymbolKind::Method | SymbolKind::Constructor | SymbolKind::Destructor)
    })
}

#[test]
fn xmacro_inl_dual_include_indexes_both_classes_and_members() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(dir.path().join("tpl.h.inl"), TPL_INL).unwrap();
    std::fs::write(dir.path().join("my_types.h"), TYPES_H_FOO_BAR).unwrap();
    std::fs::write(dir.path().join("main.cpp"), MAIN_CPP).unwrap();

    let idx = build_index(&root, None);
    let main_path = format!("{root}/main.cpp");

    // Both Foo and Bar are indexed as Class definitions pointing into tpl.h.inl.
    let foo = find_class(&idx, "Foo").expect("Foo class should be indexed");
    let bar = find_class(&idx, "Bar").expect("Bar class should be indexed");
    assert!(idx.db.file_path(foo).ends_with("tpl.h.inl"));
    assert!(idx.db.file_path(bar).ends_with("tpl.h.inl"));

    // No bogus MY_CLASS placeholder class.
    assert!(find_class(&idx, "MY_CLASS").is_none(), "MY_CLASS placeholder must not be indexed");

    // Members (including function-like empty-body macro MY_DEPRECATED) are indexed under both classes.
    let foo_len = find_method(&idx, "Foo", "len").expect("Foo::len should be indexed");
    let bar_len = find_method(&idx, "Bar", "len").expect("Bar::len should be indexed");
    assert!(find_method(&idx, "Foo", "legacy").is_some(), "Foo::legacy should be indexed");
    assert!(find_method(&idx, "Bar", "legacy").is_some(), "Bar::legacy should be indexed");
    assert!(idx.db.file_path(foo_len).ends_with("tpl.h.inl"));
    assert!(idx.db.file_path(bar_len).ends_with("tpl.h.inl"));

    // Macro-originated names are flagged; normal member names are not.
    assert!(idx.db.is_macro_name(foo), "Foo should be marked macro_name");
    assert!(idx.db.is_macro_name(bar), "Bar should be marked macro_name");
    let foo_ctor = find_method(&idx, "Foo", "Foo").expect("Foo::Foo should be indexed");
    let foo_dtor = find_method(&idx, "Foo", "~Foo").expect("Foo::~Foo should be indexed");
    assert!(idx.db.is_macro_name(foo_ctor), "Foo::Foo should be marked macro_name");
    assert!(idx.db.is_macro_name(foo_dtor), "Foo::~Foo should be marked macro_name");
    assert!(!idx.db.is_macro_name(foo_len), "Foo::len should NOT be marked macro_name");

    // definition, hover, and workspace symbol search resolve Foo, Bar, and their members cleanly.
    let q = Query::new(&idx, &DiskText);
    let foo_off = MAIN_CPP.find("Foo&").unwrap() as u32;
    let bar_off = MAIN_CPP.find("Bar&").unwrap() as u32;
    let foo_defs = q.definition(&main_path, MAIN_CPP, foo_off);
    assert!(foo_defs.contains(&foo), "definition(Foo): {foo_defs:?}");
    let bar_defs = q.definition(&main_path, MAIN_CPP, bar_off);
    assert!(bar_defs.contains(&bar), "definition(Bar): {bar_defs:?}");

    let foo_hov = q.hover(&main_path, MAIN_CPP, foo_off).expect("hover(Foo)");
    assert_eq!(foo_hov.kind, "class");
    let bar_hov = q.hover(&main_path, MAIN_CPP, bar_off).expect("hover(Bar)");
    assert_eq!(bar_hov.kind, "class");

    let ws_foo = q.search_symbols("Foo", 20);
    assert!(ws_foo.contains(&foo), "search_symbols(Foo): {ws_foo:?}");
    let ws_bar = q.search_symbols("Bar", 20);
    assert!(ws_bar.contains(&bar), "search_symbols(Bar): {ws_bar:?}");
}

#[test]
fn xmacro_inl_live_update_and_warm_cache_invalidation() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(dir.path().join("tpl.h.inl"), TPL_INL).unwrap();
    std::fs::write(dir.path().join("my_types.h"), TYPES_H_FOO_BAR).unwrap();
    std::fs::write(dir.path().join("main.cpp"), MAIN_CPP).unwrap();

    // 1. Cold build with cache.
    let idx1 = build_index(&root, Some(cache.path()));
    assert!(find_class(&idx1, "Foo").is_some());
    assert!(find_class(&idx1, "Bar").is_some());
    assert!(find_class(&idx1, "Baz").is_none());
    drop(idx1); // waits for cache flush

    // 2. Warm reload with no changes: cache hits preserve Foo, Bar, and macro_name flags.
    let mut idx2 = build_index(&root, Some(cache.path()));
    let cstats = idx2.stats.cache.as_ref().expect("cache stats");
    assert_eq!(cstats.hits, 3, "main.cpp, my_types.h, tpl.h.inl should all hit warm cache: {cstats:?}");
    let foo = find_class(&idx2, "Foo").expect("Foo after warm reload");
    assert!(idx2.db.is_macro_name(foo), "macro_name flag must survive cache roundtrip");
    assert!(find_class(&idx2, "Bar").is_some());

    // 3. Live Index::update on includer my_types.h (buffer edit): Foo -> Baz.
    let types_path = format!("{root}/my_types.h");
    idx2.update(&types_path, Some(TYPES_H_BAZ_BAR));
    assert!(find_class(&idx2, "Baz").is_some(), "Baz should be indexed after live update");
    assert!(find_method(&idx2, "Baz", "len").is_some(), "Baz::len should be indexed after live update");
    assert!(find_class(&idx2, "Foo").is_none(), "Foo should be removed after live update");
    assert!(find_class(&idx2, "Bar").is_some(), "Bar should remain after live update");
    drop(idx2);

    // 4. Disk edit on my_types.h (Foo -> Baz) + warm cache reload invalidates tpl.h.inl.
    std::fs::write(dir.path().join("my_types.h"), TYPES_H_BAZ_BAR).unwrap();
    let idx3 = build_index(&root, Some(cache.path()));
    assert!(find_class(&idx3, "Baz").is_some(), "Baz should be indexed after warm cache reload");
    assert!(find_method(&idx3, "Baz", "len").is_some(), "Baz::len should be indexed after warm cache reload");
    assert!(find_class(&idx3, "Foo").is_none(), "Foo should be gone after warm cache reload");
    assert!(find_class(&idx3, "Bar").is_some(), "Bar should remain after warm cache reload");
}

#[test]
fn unguarded_header_ignores_guards_and_unrelated_defines_no_context_explosion() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().replace('\\', "/");

    // Unguarded utility header (like <assert.h> or platform warning push/pop) that does NOT
    // reference GUARD_A, GUARD_B, or UNRELATED.
    std::fs::write(dir.path().join("unguarded_util.h"), "struct Util { int ok; };\n").unwrap();
    std::fs::write(
        dir.path().join("a.h"),
        "#ifndef GUARD_A\n#define GUARD_A\n#define UNRELATED 1\n#include \"unguarded_util.h\"\n#endif\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("b.h"),
        "#ifndef GUARD_B\n#define GUARD_B\n#define UNRELATED 2\n#include \"unguarded_util.h\"\n#endif\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.cpp"),
        "#include \"a.h\"\n#include \"b.h\"\nint use(Util u) { return u.ok; }\n",
    )
    .unwrap();

    let idx = build_index(&root, None);
    for f in &idx.files {
        assert!(
            f.contexts.is_empty(),
            "unrelated defines / include guards must not produce IncludeContexts for {}: {:?}",
            f.path,
            f.contexts
        );
    }
    assert!(
        idx.db.lookup("Util").iter().any(|&id| idx.db.symbols()[id].kind == SymbolKind::Struct),
        "Util should still be indexed normally as a standalone header"
    );
}
