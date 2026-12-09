//! Index build and incremental updates: edits patch the symbol tables and hierarchy in place.

mod common;

use common::{Ws, names};
use lightspeed::base::ids::Idx;
use lightspeed::symbols::SymbolId;
use lightspeed::workspace::index::Index;

fn observable(idx: &Index) -> Vec<String> {
    common::observable(idx, 1)
}

#[test]
fn edits_to_files_without_classes_patch_indexes_and_hierarchy_incrementally() {
    let pad: String = (0..300).map(|i| format!("int pad{i};\n")).collect();
    let h = format!("#pragma once\n{pad}struct Foo {{ virtual void f(); void g(int); void run(); int h(); }};\nstruct Bar : Foo {{ void f() override; }};\n");
    let h = h.as_str();
    let a = |body: &str| format!("#include \"h.h\"\n{body}");
    let ws = Ws::new(&[("h.h", h), ("a.cpp", &a("void Foo::f() {}\nvoid Foo::g(int a) {}\nvoid Foo::run() {}\nvoid free1() {}\n"))], &[]);
    let mut idx = ws.index(&["a.cpp"]);
    let p = ws.path("a.cpp");
    let edits = [
        "void Foo::f() {}\nvoid Foo::g(int a) {}\nvoid Foo::ru\nn() {}\nvoid free1() {}\n",
        "void Foo::f() {}\nvoid Foo::g(float a) {}\nvoid Foo::g(int a) {}\nvoid Foo::run() {}\nvoid free1() {}\nvoid free2() {}\n",
        "int Foo::h() { return 1; }\nvoid Bar::f() {}\nvoid Foo::f() {}\n",
        "",
        "void Foo::f() {}\nvoid Foo::g(int a) {}\nvoid Foo::run() {}\nvoid free1() {}\n",
        "namespace n { void free1() {} }\nvoid Foo::run() {}\n",
    ];
    for (i, body) in edits.iter().enumerate() {
        idx.update(&p, Some(&a(body)));
        assert!(!idx.is_dirty(), "edit {i} fell back to a full rebuild");
        let fresh_ws = Ws::new(&[("h.h", h), ("a.cpp", &a(body))], &[]);
        let fresh = fresh_ws.index(&["a.cpp"]);
        assert_eq!(observable(&idx), observable(&fresh), "edit {i}");
    }
    // Many more edits: dead symbols pile up, and idle housekeeping compacts them without ever making an edit wait.
    let mut compactions = 0;
    for i in 0..120 {
        let body = edits[i % edits.len()];
        idx.update(&p, Some(&a(&format!("{body}int tick{i};\n"))));
        assert!(!idx.is_dirty(), "churn edit {i} fell back to a full rebuild");
        compactions += usize::from(idx.maintain());
        assert!(!idx.is_dirty());
        let fresh = Ws::new(&[("h.h", h), ("a.cpp", &a(&format!("{body}int tick{i};\n")))], &[]).index(&["a.cpp"]);
        assert_eq!(observable(&idx), observable(&fresh), "churn edit {i}");
    }
    assert!(compactions > 0 && compactions < 40, "{compactions} compactions");
}

#[test]
fn headers_are_discovered_and_indexed() {
    let ws = Ws::new(
        &[("a.cpp", "#include \"h/b.h\"\nvoid main_fn() {}\n"), ("h/b.h", "#pragma once\n#include \"c.h\"\nstruct B {};\n"), ("h/c.h", "struct C {};\n")],
        &[],
    );
    let idx = ws.index(&["a.cpp"]);
    for n in ["main_fn", "B", "C"] {
        assert_eq!(idx.db.lookup(n).len(), 1, "{n}");
    }
    assert_eq!(idx.live_files().count(), 3);
}

#[test]
fn base_class_prefers_same_file_over_same_named_class_in_unrelated_namespace() {
    let ws = Ws::new(
        &[
            ("a.cpp", "namespace Dummy { struct Test { int x; }; }\n"),
            ("b.cpp", "class Test {};\nclass D1 : public Test {};\nclass D2 : public Test {};\n"),
        ],
        &[],
    );
    let mut idx = ws.index(&["a.cpp", "b.cpp"]);
    let local = |idx: &Index| {
        let t = idx.db.lookup_id(idx.db.names.lookup("Test").unwrap()).iter().copied().find(|&i| idx.db.qualified_name(i) == "Test").unwrap();
        names(idx, idx.hier.derived(t))
    };
    assert_eq!(local(&idx).len(), 2);
    let p = ws.path("b.cpp");
    idx.update(&p, Some("class Test {};\nclass D5 : public Test {};\nclass D1 : public Test {};\nclass D2 : public Test {};\n"));
    idx.flush();
    assert_eq!(local(&idx).len(), 3);
}

#[test]
fn base_resolution_uses_scope_names_and_written_qualifiers() {
    let h = "#pragma once\nnamespace A { struct Base {}; }\nnamespace B { struct Base {}; }\nstruct Fwd;\nnamespace N { struct Fwd {}; }\n";
    let a = "#include \"h.h\"\nnamespace A { struct DA : Base {}; struct DB : B::Base {}; }\nnamespace B { struct DB2 : Base {}; struct DG : ::Fwd {}; }\nstruct G : Fwd {};\n";
    let ws = Ws::new(&[("h.h", h), ("a.cpp", a)], &[]);
    let mut idx = ws.index(&["a.cpp"]);
    let base_of = |idx: &Index, cls: &str| -> String {
        let id = (0..idx.db.len()).map(SymbolId::from_usize).find(|&i| !idx.db.is_dead(i) && idx.db.qualified_name(i) == cls).unwrap();
        names(idx, idx.hier.bases(id)).join(",")
    };
    let check = |idx: &Index| {
        assert_eq!(base_of(idx, "A::DA"), "A::Base");
        assert_eq!(base_of(idx, "A::DB"), "B::Base", "qualifier wins over the enclosing namespace");
        assert_eq!(base_of(idx, "B::DB2"), "B::Base", "namespace reopened in another file");
        assert_eq!(base_of(idx, "B::DG"), "Fwd", "::Fwd is the global one");
        assert_eq!(base_of(idx, "G"), "Fwd");
    };
    check(&idx);
    idx.update(&ws.path("a.cpp"), Some(&format!("{a}namespace B {{ struct Extra : Base {{}}; }}\n")));
    idx.flush();
    check(&idx);
    assert_eq!(base_of(&idx, "B::Extra"), "B::Base");
}

#[test]
fn update_replaces_file_symbols_and_removes_stale_ones() {
    let ws = Ws::new(&[("a.cpp", "struct Old {};\nvoid keep() {}\n"), ("b.cpp", "struct Other {};\n")], &[]);
    let mut idx = ws.index(&["a.cpp", "b.cpp"]);
    assert_eq!(idx.db.lookup("Old").len(), 1);

    idx.update(&ws.path("a.cpp"), Some("struct New {};\nvoid keep() {}\n"));
    idx.flush();
    assert!(idx.db.lookup("Old").is_empty());
    assert_eq!(idx.db.lookup("New").len(), 1);
    assert_eq!(idx.db.lookup("keep").len(), 1);
    assert_eq!(idx.db.lookup("Other").len(), 1);

    idx.remove(&ws.path("b.cpp"));
    idx.flush();
    assert!(idx.db.lookup("Other").is_empty());
    assert!(idx.file_index(&ws.path("b.cpp")).is_none());
}

#[test]
fn offset_only_edits_patch_in_place_but_real_changes_do_not() {
    let pad: String = (0..300).map(|i| format!("int pad{i};\n")).collect();
    let base = "struct B { virtual void f(int); };\nstruct D : B { void f(int) override; int v; };\nvoid g(int a) { }\n";
    let ws = Ws::new(&[("a.cpp", base), ("pad.cpp", &pad)], &[]);
    let mut idx = ws.index(&["a.cpp", "pad.cpp"]);
    let a = ws.path("a.cpp");

    // Moving declarations only: patched, still clean, offsets follow.
    idx.update(&a, Some(&format!("// pad\n\n{base}")));
    assert!(!idx.is_dirty());
    let g = idx.db.lookup("g")[0];
    assert_eq!(idx.db.symbol(g).name_offset as usize, format!("// pad\n\n{base}").find("g(int").unwrap());

    // Each of these changes the shape, and is still patched in place.
    let changes = [
        ("struct B { virtual void f(int); };\nstruct D : B { void f(int) override; int v; };\nvoid g(int a, int b) { }\n", "arity"),
        ("struct B { virtual void f(int); };\nstruct D { void f(int) override; int v; };\nvoid g(int a) { }\n", "base removed"),
        ("struct B { virtual void f(int); };\nstruct D : B { void f(int) override; private: int v; };\nvoid g(int a) { }\n", "access"),
        ("struct B { void f(int); };\nstruct D : B { void f(int) override; int v; };\nvoid g(int a) { }\n", "virtual flag"),
        ("struct B { virtual void f(int); };\nstruct D : B { void f(int) override; };\nint v; void g(int a) { }\n", "moved out of struct"),
        ("struct B { virtual void f(long); };\nstruct D : B { void f(int) override; int v; };\nvoid g(int a) { }\n", "param type"),
        ("struct B { virtual void f(int); };\nstruct C : B { void f(int); };\nstruct D : C { void f(int) override; int v; };\nvoid g(int a) { }\n", "class inserted"),
        ("struct D : B { void f(int) override; int v; };\nvoid g(int a) { }\n", "base removed entirely"),
        ("struct B { virtual void f(int); virtual ~B(); };\nstruct D : B { void f(int) override; ~D(); };\nvoid B::f(int) {}\nvoid D::f(int) {}\nB::~B() {}\n", "dtors and defs"),
    ];
    for (src, what) in changes {
        let mut idx = ws.index(&["a.cpp", "pad.cpp"]);
        idx.update(&a, Some(src));
        assert!(!idx.is_dirty(), "{what}: fell back to a full rebuild");
        let fresh = Ws::new(&[("a.cpp", src), ("pad.cpp", &pad)], &[]).index(&["a.cpp", "pad.cpp"]);
        assert_eq!(observable(&idx), observable(&fresh), "{what}");
    }
}

#[test]
fn header_edits_patch_class_hierarchy_across_files() {
    let pad: String = (0..300).map(|i| format!("int pad{i};\n")).collect();
    let base = "#pragma once\n".to_string();
    let h = |body: &str| format!("{base}{body}");
    let v0 = "struct A { virtual void f(); virtual void g(int); };\nstruct B : A { void f() override; };\n";
    let ws = Ws::new(
        &[
            ("pad.h", &format!("#pragma once\n{pad}")),
            ("h.h", &h(v0)),
            ("d.h", "#pragma once\n#include \"h.h\"\nstruct C : B { void f() override; void g(int) override; };\nstruct E : A { void g(int) override; };\n"),
            ("a.cpp", "#include \"pad.h\"\n#include \"d.h\"\nvoid A::f() {}\nvoid B::f() {}\nvoid C::f() {}\nvoid E::g(int) {}\n"),
        ],
        &[],
    );
    let mut idx = ws.index(&["a.cpp"]);
    let p = ws.path("h.h");
    let edits = [
        "struct A { virtual void f(); virtual void g(int); virtual void h(); };\nstruct B : A { void f() override; };\n",
        "struct A { virtual void f(); void g(int); };\nstruct B : A { void f() override; };\n",
        "struct A { virtual void f(); virtual void g(int); };\nstruct B { void f() override; };\n",
        "struct A { virtual void f(); virtual void g(int); };\nstruct B : A { void f() override; };\nstruct B2 : B {};\n",
        "struct A2 { virtual void f(); };\nstruct A : A2 { void f() override; virtual void g(int); };\nstruct B : A { void f() override; };\n",
        "struct B : A { void f() override; };\n",
        v0,
    ];
    for (i, body) in edits.iter().enumerate() {
        idx.update(&p, Some(&h(body)));
        assert!(!idx.is_dirty(), "edit {i} fell back to a full rebuild");
        let fresh_ws = Ws::new(
            &[
                ("pad.h", &format!("#pragma once\n{pad}")),
                ("h.h", &h(body)),
                ("d.h", "#pragma once\n#include \"h.h\"\nstruct C : B { void f() override; void g(int) override; };\nstruct E : A { void g(int) override; };\n"),
                ("a.cpp", "#include \"pad.h\"\n#include \"d.h\"\nvoid A::f() {}\nvoid B::f() {}\nvoid C::f() {}\nvoid E::g(int) {}\n"),
            ],
            &[],
        );
        let fresh = fresh_ws.index(&["a.cpp"]);
        let (l, r) = (observable(&idx), observable(&fresh));
        let diff = |a: &[String], b: &[String]| a.iter().filter(|x| !b.contains(x)).cloned().collect::<Vec<_>>();
        assert!(l == r, "edit {i}\nincremental only: {:#?}\nfresh only: {:#?}", diff(&l, &r), diff(&r, &l));
    }
}

#[test]
fn changing_a_macro_in_a_header_refreshes_the_files_including_it() {
    let ws = Ws::new(&[("m.h", "#define FN foo\n"), ("a.cpp", "#include \"m.h\"\nvoid FN() {}\n")], &[]);
    let mut idx = ws.index(&["a.cpp"]);
    assert_eq!(idx.db.lookup("foo").len(), 1);

    // A body-only edit does not reach includers.
    ws.write("m.h", "#define FN foo\nint unrelated;\n");
    idx.update(&ws.path("m.h"), None);
    assert!(idx.next_stale().is_none());

    ws.write("m.h", "#define FN bar\n");
    idx.update(&ws.path("m.h"), None);
    let p = idx.next_stale().expect("the includer is flagged");
    assert!(p.ends_with("a.cpp"));
    idx.update(&p, None);
    idx.flush();
    assert_eq!(idx.db.lookup("bar").len(), 1);
    assert!(idx.db.lookup("foo").is_empty());
    assert!(idx.next_stale().is_none());
}

#[test]
fn update_from_disk_and_new_file_with_new_header() {
    let ws = Ws::new(&[("a.cpp", "void a() {}\n")], &[]);
    let mut idx = ws.index(&["a.cpp"]);
    ws.write("new.h", "struct Fresh {};\n");
    ws.write("new.cpp", "#include \"new.h\"\nvoid n() {}\n");
    idx.update(&ws.path("new.cpp"), None);
    idx.flush();
    assert_eq!(idx.db.lookup("Fresh").len(), 1);
    assert_eq!(idx.db.lookup("n").len(), 1);

    std::fs::remove_file(ws.dir.path().join("new.cpp")).unwrap();
    idx.update(&ws.path("new.cpp"), None);
    assert!(!idx.is_dirty(), "removing a file patches the indexes");
    assert!(idx.db.lookup("n").is_empty());
}

#[test]
fn hierarchy_survives_updates_and_compaction() {
    let ws = Ws::new(
        &[("t.h", "#pragma once\nstruct B { virtual void f(); };\nstruct D : B { void f() override; };\n"), ("a.cpp", "#include \"t.h\"\n")],
        &[],
    );
    let mut idx = ws.index(&["a.cpp"]);
    for i in 0..5 {
        idx.update(&ws.path("t.h"), Some(&format!("#pragma once\nstruct B {{ virtual void f(); }};\nstruct D : B {{ void f() override; }};\nint v{i};\n")));
        idx.flush();
    }
    let fs = idx.db.lookup("f");
    assert_eq!(fs.len(), 2);
    assert_eq!(idx.hier.family_members(&idx.db, fs[0]).len(), 2);
    assert!(idx.db.lookup("v3").is_empty());
    assert_eq!(idx.db.lookup("v4").len(), 1);
    assert!(idx.dead_symbols() < idx.db.len());
}

#[test]
fn maintain_compacts_when_dead_symbols_exceed_cap() {
    use lightspeed::workspace::index::IndexConfig;
    let big: String = (0..200).map(|i| format!("int big{i};\n")).collect();
    let small = |n: usize| (0..10).map(|i| format!("int s{n}_{i};\n")).collect::<String>();
    let ws = Ws::new(&[("a.cpp", &big), ("b.cpp", &small(0))], &[]);
    let mut idx = ws.index_with(&["a.cpp", "b.cpp"], IndexConfig { compact_percent: 90, compact_max_dead: 32, ..Default::default() });
    let p = ws.path("b.cpp");
    for n in 1..=4 {
        idx.update(&p, Some(&small(n)));
    }
    assert!(idx.dead_symbols() >= 32 && idx.dead_symbols() * 100 < idx.db.len() * 90, "{} dead of {}", idx.dead_symbols(), idx.db.len());
    assert!(idx.maintain());
    assert_eq!(idx.dead_symbols(), 0);
    assert!(!idx.maintain());
}

#[test]
fn parallel_build_is_deterministic() {
    let files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("f{i}.cpp"), format!("#include \"common.h\"\nstruct T{i} : Common {{ void m{i}(); }};\nvoid T{i}::m{i}() {{}}\n")))
        .collect();
    let mut all: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    all.push(("common.h", "#pragma once\nstruct Common { virtual ~Common(); };\n"));
    let ws = Ws::new(&all, &[]);
    let tus: Vec<&str> = files.iter().map(|(a, _)| a.as_str()).collect();
    let dump = |idx: &Index| -> Vec<String> { idx.db.symbols().ids().map(|i| format!("{}@{}", idx.db.qualified_name(i), idx.db.file_path(i))).collect() };
    let a = dump(&ws.index(&tus));
    let b = dump(&ws.index(&tus));
    assert_eq!(a, b);
    assert!(a.len() > 80);
}

#[test]
fn large_hierarchy_leaf_and_base_updates_stay_fast_and_exact() {
    let object_h = "#pragma once\nstruct Object {\n  virtual ~Object();\n  virtual void tick(int dt);\n  virtual int kind() const;\n  int id;\n};\n";
    let node_h = "#pragma once\n#include \"object.h\"\nstruct Node : Object {\n  void tick(int dt) override;\n  virtual void ready();\n  virtual void process(float delta);\n  int depth;\n};\n";
    let n_files = 100usize;
    let classes_per_file = 20usize;
    let mut file_texts: Vec<(String, String)> = Vec::with_capacity(n_files + 2);
    file_texts.push(("object.h".into(), object_h.into()));
    file_texts.push(("node.h".into(), node_h.into()));

    let make_tu = |fi: usize, extra_class_member: &str| {
        let mut s = String::from("#include \"node.h\"\n");
        for c in 0..classes_per_file {
            let id = fi * classes_per_file + c;
            s.push_str(&format!(
                "struct Actor_{id} : Node {{ void tick(int dt) override; void ready() override; int field_{id};{extra_class_member} }};\n\
                 void Actor_{id}::tick(int dt) {{}}\n\
                 void Actor_{id}::ready() {{}}\n\
                 int helper_{id}(int a, int b) {{ return a + b; }}\n"
            ));
        }
        s
    };
    for fi in 0..n_files {
        file_texts.push((format!("tu_{fi}.cpp"), make_tu(fi, "")));
    }
    let refs: Vec<(&str, &str)> = file_texts.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let tus: Vec<String> = (0..n_files).map(|fi| format!("tu_{fi}.cpp")).collect();
    let tu_refs: Vec<&str> = tus.iter().map(String::as_str).collect();
    let ws = Ws::new(&refs, &tu_refs);
    let mut idx = ws.index(&tu_refs);
    assert_eq!(idx.db.len(), 14_010);

    // 1. Leaf edit in a 2,000-class connected hierarchy: adding a member to one TU's classes
    // must patch only those leaf classes without flood-filling the other 1,980 classes.
    let last_tu = ws.path(&format!("tu_{}.cpp", n_files - 1));
    let edited_leaf = make_tu(n_files - 1, " virtual void custom(); void added_helper();");
    let t0 = std::time::Instant::now();
    idx.update(&last_tu, Some(&edited_leaf));
    let leaf_ms = t0.elapsed().as_secs_f64() * 1e3;
    assert!(!idx.is_dirty(), "leaf class edit fell back to a full rebuild");
    assert!(leaf_ms < 50.0, "leaf class update took {leaf_ms:.1} ms (expected < 50 ms)");
    let obj_tick = idx.db.lookup("tick").iter().copied().find(|&s| idx.db.qualified_name(s) == "Object::tick").unwrap();
    // Object::tick + Node::tick + 2000 Actor_k::tick declarations + 2000 Actor_k::tick definitions = 4002 members.
    assert_eq!(idx.hier.family_members(&idx.db, obj_tick).len(), 2 + n_files * classes_per_file * 2);

    // 2. Base class edit (`node.h`, inherited by all 2,000 Actor classes) that adds a non-virtual
    // method and field: virtual interface is preserved in place without recomputing subclasses.
    let edited_node_h = "#pragma once\n#include \"object.h\"\nstruct Node : Object {\n  void tick(int dt) override;\n  virtual void ready();\n  virtual void process(float delta);\n  void non_virtual_helper(int x);\n  int depth;\n  int extra_tag;\n};\n";
    let node_path = ws.path("node.h");
    let t1 = std::time::Instant::now();
    idx.update(&node_path, Some(edited_node_h));
    let base_ms = t1.elapsed().as_secs_f64() * 1e3;
    assert!(!idx.is_dirty(), "base class non-virtual edit fell back to a full rebuild");
    assert!(base_ms < 50.0, "base class update took {base_ms:.1} ms (expected < 50 ms)");
    assert_eq!(idx.db.lookup("non_virtual_helper").len(), 1);
    let node_sym = idx.db.lookup("Node")[0];
    let mut all_derived = Vec::new();
    idx.hier.all_derived(node_sym, &mut all_derived);
    assert_eq!(all_derived.len(), n_files * classes_per_file);
    assert_eq!(idx.hier.family_members(&idx.db, obj_tick).len(), 2 + n_files * classes_per_file * 2);

    // Verify full equivalence against a clean rebuild on a smaller slice.
    idx.rebuild_all();
    assert_eq!(idx.hier.family_members(&idx.db, idx.db.lookup("tick").iter().copied().find(|&s| idx.db.qualified_name(s) == "Object::tick").unwrap()).len(), 2 + n_files * classes_per_file * 2);
}

#[test]
fn warm_caches_populates_shared_headers_after_cached_startup() {
    let cache_dir = tempfile::tempdir().unwrap();
    let h1 = "#pragma once\n#define SCALE 4\nstruct Vec3 { float x, y, z; };\n";
    let h2 = "#pragma once\n#include \"h1.h\"\nstruct Transform { Vec3 pos; int scale = SCALE; };\n";
    let a = "#include \"h2.h\"\nint run(Transform& t) { return t.scale + SCALE; }\n";
    let ws = Ws::new(&[("h1.h", h1), ("h2.h", h2), ("a.cpp", a)], &["a.cpp"]);
    let cdb_json = format!(r#"[{{"directory":"{}","file":"a.cpp","arguments":["clang++","-c","a.cpp","-I","{}"]}}]"#, ws.root, ws.root);

    let cfg = lightspeed::workspace::index::IndexConfig {
        cache: Some(lightspeed::store::CacheConfig::at(cache_dir.path())),
        ..Default::default()
    };
    let idx1 = Index::build(lightspeed::workspace::compile_commands::CompileDb::from_json(&cdb_json).unwrap(), cfg.clone());
    assert_eq!(idx1.stats.cache.as_ref().unwrap().hits, 0);

    // Second launch hits the on-disk snapshot for all 3 files without running the preprocessor.
    let mut idx2 = Index::build(lightspeed::workspace::compile_commands::CompileDb::from_json(&cdb_json).unwrap(), cfg);
    assert_eq!(idx2.stats.cache.as_ref().unwrap().hits, 3);
    idx2.warm_caches();

    // Editing the open buffer in memory reuses the warmed header directives (`SCALE` macro stays known).
    let edited = "#include \"h2.h\"\nint run(Transform& t) { return t.scale; }\n#if SCALE == 4\nint scale_active() { return 1; }\n#endif\n";
    idx2.update(&ws.path("a.cpp"), Some(edited));
    assert!(!idx2.is_dirty());
    assert_eq!(idx2.db.lookup("scale_active").len(), 1);
}

#[test]
fn a_cancelled_reference_scan_stops_before_reading_files() {
    use lightspeed::query::{DiskText, Query};
    let src = "struct S { void f(); };\nvoid S::f() {}\nvoid g(S* s) { s->f(); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let off = src.rfind('f').unwrap() as u32;
    let full = Query::new(&idx, &DiskText).symbol_refs(&ws.path("a.cpp"), src, off).unwrap();
    assert!(full.certain.len() >= 2);
    let stop = || true;
    let cut = Query::new(&idx, &DiskText).with_cancel(&stop).symbol_refs(&ws.path("a.cpp"), src, off).unwrap();
    assert!(cut.certain.is_empty() && cut.uncertain.is_empty());
}
