//! Hover, signature help, completion, references and symbol search.

mod common;

use common::{Ws, cursor};
use lightspeed::query::{DiskText, Query};

#[test]
fn hover_evaluates_constants_macros_and_enums() {
    let hdr = "#pragma once\nnamespace cfg { constexpr int Base = 40; }\n#define BASE_MACRO (cfg::Base + 2)\n";
    let src = "#include \"h.h\"\n\
        #define TWICE (BASE_MACRO * 2)\n#define FN(x) (x)\n\
        const int a = 5 + cfg::Base;\nstatic constexpr unsigned mask = 1u << 4 | sizeof(int);\n\
        const int cyc1 = cyc2;\nconst int cyc2 = cyc1;\nint plain = 3;\nconst double d = 1.5 * 2;\n\
        enum E { A, B = 10, C, D = B + 5, F };\n\
        struct S { static constexpr int K = a + 1; };\nconst int viaS = S::K * 2;\nconst int call = foo(1);\n\
        const int u0 = a; const int u1 = TWICE; const int u2 = mask; const int u3 = cyc1; const int u4 = plain;\n\
        const int u5 = d; const int u6 = C; const int u7 = F; const int u8 = viaS; const int u9 = call; const int u10 = FN;\n";
    let ws = Ws::new(&[("a.cpp", src), ("h.h", hdr)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let note = |name: &str| {
        let off = src.find(&format!("= {name};")).unwrap() as u32 + 2;
        q.hover(&p, src, off).and_then(|h| h.notes.into_iter().find(|n| n.starts_with("value: ")))
    };
    assert_eq!(note("a").as_deref(), Some("value: 45 (0x2D)"));
    assert_eq!(note("TWICE").as_deref(), Some("value: 84 (0x54)"));
    assert_eq!(note("mask").as_deref(), Some("value: 20 (0x14)"));
    assert_eq!(note("cyc1"), None);
    assert_eq!(note("plain"), None);
    assert_eq!(note("d").as_deref(), Some("value: 3.0"));
    assert_eq!(note("C").as_deref(), Some("value: 11"));
    assert_eq!(note("F").as_deref(), Some("value: 16 (0x10)"));
    assert_eq!(note("viaS").as_deref(), Some("value: 92 (0x5C)"));
    assert_eq!(note("call"), None);
    assert_eq!(note("FN"), None);
}

#[test]
fn signature_help_ranks_overloads_by_typed_arguments() {
    let src = "struct Guid {}; struct Name {};\n\
        void put(); void put(int a); void put(Guid g, int n); void put(Name n, int k, bool f); void put(Name n, Guid g);\n\
        struct W { W(); W(int x); W(Guid g, Name n); };\n\
        void use(Guid guid) {\n  put(\n  put(guid, \n  put(guid, 1, \n  W(\n}\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let after = |s: &str| (src.find(s).unwrap() + s.len()) as u32;

    let h = q.signature_help(&p, src, after("  put("), 3).unwrap();
    let labels: Vec<&str> = h.signatures.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(labels, ["put()", "put(int a)", "put(Guid g, int n)"]);
    assert_eq!((h.active_param, h.more), (0, 2));

    // A typed `Guid` first argument selects the Guid overloads, shortest first.
    let h = q.signature_help(&p, src, after("put(guid, "), 3).unwrap();
    assert_eq!(h.active_param, 1);
    assert_eq!(h.signatures[0].label, "put(Guid g, int n)");
    let (a, b) = h.signatures[0].params[1];
    assert_eq!(&h.signatures[0].label[a as usize..b as usize], "int n");

    let h = q.signature_help(&p, src, after("put(guid, 1, "), 1).unwrap();
    assert_eq!(h.active_param, 2);
    assert_eq!(h.signatures.len(), 1);

    let h = q.signature_help(&p, src, after("  W("), 2).unwrap();
    assert_eq!(h.signatures[0].label, "W()");
    assert!(q.signature_help(&p, src, after("struct Guid {}"), 3).is_none());
}

#[test]
fn signature_help_comparisons_templates_and_brace_init() {
    let src = concat!(
        "template <class A, class B> struct Pair { Pair(A a, B b); };\n",
        "struct Widget {\n",
        "  /// Default widget.\n",
        "  Widget();\n",
        "  /// One-arg widget.\n",
        "  Widget(int a);\n",
        "  /// Two-arg widget.\n",
        "  Widget(int a, int b);\n",
        "};\n",
        "void foo(int a, int b, int c);\n",
        "void f(int a, int b, int c, int d, int e, int x) {\n",
        "  foo(a < b, c\n",
        "  foo(a < b, c > d, e\n",
        "  foo(Pair<int, int>{1, 2}, x\n",
        "  Widget{1, \n",
        "  Widget w{1, \n",
        "}\n",
        "auto trail() -> Widget { \n",
    );
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let after = |s: &str| (src.find(s).unwrap() + s.len()) as u32;

    assert_eq!(q.signature_help(&p, src, after("foo(a < b, c"), 3).unwrap().active_param, 1);
    assert_eq!(q.signature_help(&p, src, after("foo(a < b, c > d, e"), 3).unwrap().active_param, 2);
    assert_eq!(q.signature_help(&p, src, after("foo(Pair<int, int>{1, 2}, x"), 3).unwrap().active_param, 1);

    let h = q.signature_help(&p, src, after("Widget{1, "), 3).unwrap();
    assert_eq!(h.active_param, 1);
    assert_eq!(h.signatures[0].label, "Widget(int a, int b)");
    assert_eq!(h.signatures[0].doc.as_deref(), Some("Two-arg widget."));

    let h = q.signature_help(&p, src, after("Widget w{1, "), 3).unwrap();
    assert_eq!(h.active_param, 1);
    assert_eq!(h.signatures[0].label, "Widget(int a, int b)");

    // Sticky selection via signature_help_with keeps a viable user-selected overload.
    let sticky = q.signature_help_with(&p, src, after("Widget{"), 3, Some("Widget(int a, int b)")).unwrap();
    assert_eq!(sticky.signatures[sticky.active_signature].label, "Widget(int a, int b)");

    assert!(q.signature_help(&p, src, after("struct Widget {"), 3).is_none());
    assert!(q.signature_help(&p, src, after("auto trail() -> Widget { "), 3).is_none());
}

#[test]
fn references_cover_base_and_overrides() {
    let ws = Ws::new(
        &[
            ("shapes.h", "#pragma once\nstruct Shape { virtual float area(); };\nstruct Sq : Shape { float area() override; };\n"),
            ("a.cpp", "#include \"shapes.h\"\nfloat Sq::area() { return 1; }\nfloat total(Shape* s) { return s->area(); }\n"),
            ("b.cpp", "int unrelated() { return 0; }\n"),
        ],
        &[],
    );
    let idx = ws.index(&["a.cpp", "b.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let refs = q.references("area");
    assert_eq!(refs.len(), 4);
    let files: std::collections::BTreeSet<_> = refs.iter().map(|r| idx.files[r.file as usize].path.rsplit('/').next().unwrap().to_owned()).collect();
    assert_eq!(files.into_iter().collect::<Vec<_>>(), ["a.cpp", "shapes.h"]);
}

#[test]
fn references_ignore_comments_and_strings() {
    let src = "// area\nconst char* s = \"area\";\nint area;\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    assert_eq!(Query::new(&idx, &DiskText).references("area").len(), 1);
}

#[test]
fn completion_scope_receiver_and_this() {
    let decl = "struct Base { int inherited; };\n\
                struct Foo : Base { int alpha; void beta(); void run(); };\n\
                void Foo::run() { this->$ }\n";
    let ws = Ws::new(&[("a.cpp", &decl.replace('$', ""))], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    let (t, o) = cursor(decl);
    let (items, _) = q.completions(&p, &t, o, 100);
    let n: std::collections::BTreeSet<_> = items.iter().map(|&i| idx.db.name(i).to_owned()).collect();
    assert!(n.contains("alpha") && n.contains("beta") && n.contains("inherited"), "{n:?}");

    let local = "struct Foo { int alpha; void beta(); };\nvoid f() { Foo x; x.al$ }\n";
    let ws2 = Ws::new(&[("a.cpp", &local.replace('$', ""))], &[]);
    let idx2 = ws2.index(&["a.cpp"]);
    let (t, o) = cursor(local);
    let (items, _) = Query::new(&idx2, &DiskText).completions(&ws2.path("a.cpp"), &t, o, 100);
    assert_eq!(items.iter().map(|&i| idx2.db.name(i)).collect::<Vec<_>>(), ["alpha"]);

    let qual = "namespace N { struct S {}; void fn(); }\nvoid g() { N::$ }\n";
    let ws3 = Ws::new(&[("a.cpp", &qual.replace('$', ""))], &[]);
    let idx3 = ws3.index(&["a.cpp"]);
    let (t, o) = cursor(qual);
    let (items, _) = Query::new(&idx3, &DiskText).completions(&ws3.path("a.cpp"), &t, o, 100);
    let n: std::collections::BTreeSet<_> = items.iter().map(|&i| idx3.db.name(i).to_owned()).collect();
    assert_eq!(n.into_iter().collect::<Vec<_>>(), ["S", "fn"]);
}

#[test]
fn completion_ranked_tiers_and_locals_in_scope() {
    use lightspeed::query::LocalKind;

    let decl = "int global_z = 0;\n\
                struct Base { int base_z; };\n\
                struct Derived : Base {\n\
                  int direct_z;\n\
                  template <typename TArg>\n\
                  void run(int param_z) {\n\
                    int local_z = 1;\n\
                    for (int loop_z = 0; loop_z < 1; ++loop_z) {\n\
                      auto [bind_z, bind_w] = local_z;\n\
                      $\n\
                    }\n\
                    int after_z = 2;\n\
                  }\n\
                };\n";
    let ws = Ws::new(&[("a.cpp", &decl.replace('$', ""))], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let (t, o) = cursor(decl);

    // Ranked symbols: direct_z is tier 1, base_z is tier 2, empty unqualified sets is_incomplete = true.
    let (ranked, incomplete) = q.completions_ranked(&p, &t, o, 100);
    assert!(incomplete, "empty unqualified prefix must mark incomplete");
    let tier_of = |name: &str| ranked.iter().find(|&&(id, _)| idx.db.name(id) == name).map(|&(_, tier)| tier);
    assert_eq!(tier_of("direct_z"), Some(1));
    assert_eq!(tier_of("base_z"), Some(2));

    // Locals in scope include bind_z, loop_z, local_z, param_z, TArg, and exclude after_z.
    let locals = q.locals_in_scope(&p, &t, o, "");
    let by_name = |n: &str| locals.iter().find(|l| l.name == n);
    assert_eq!(by_name("bind_z").map(|l| l.kind), Some(LocalKind::Variable));
    assert_eq!(by_name("loop_z").map(|l| l.kind), Some(LocalKind::Variable));
    assert_eq!(by_name("local_z").map(|l| l.kind), Some(LocalKind::Variable));
    assert_eq!(by_name("param_z").map(|l| l.kind), Some(LocalKind::Param));
    assert_eq!(by_name("TArg").map(|l| l.kind), Some(LocalKind::TemplateParam));
    assert!(by_name("after_z").is_none(), "declaration after cursor must not be suggested");

    // Prefix matching global_z ranks global_z at tier 3.
    let with_prefix = decl.replace('$', "global_$");
    let ws2 = Ws::new(&[("a.cpp", &with_prefix.replace('$', ""))], &[]);
    let idx2 = ws2.index(&["a.cpp"]);
    let (t2, o2) = cursor(&with_prefix);
    let (ranked2, incomplete2) = Query::new(&idx2, &DiskText).completions_ranked(&ws2.path("a.cpp"), &t2, o2, 100);
    assert!(!incomplete2);
    assert_eq!(
        ranked2.iter().find(|&&(id, _)| idx2.db.name(id) == "global_z").map(|&(_, tier)| tier),
        Some(3)
    );
}

#[test]
fn completion_unknown_receiver_empty_and_namespace_requires_prefix() {
    let src = "\
struct Other { void unrelated_fn(); int unrelated_field; };
namespace app {
    void ns_helper();
    int ns_global = 1;
    void run(int* my_int_ptr) {
        my_int_ptr->$
    }
}
";
    let ws = Ws::new(&[("a.cpp", &src.replace('$', ""))], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let (t, o) = cursor(src);

    // Primitive/unknown receiver (`int* ->`) must not dump unrelated class members.
    let (ranked, _) = q.completions_ranked(&p, &t, o, 100);
    assert!(ranked.is_empty(), "unknown/primitive receiver should yield no completions");

    // Inside a namespace with empty prefix, namespace symbols must not be dumped.
    let ns_empty = src.replace("my_int_ptr->$", "$");
    let ws2 = Ws::new(&[("a.cpp", &ns_empty.replace('$', ""))], &[]);
    let idx2 = ws2.index(&["a.cpp"]);
    let (t2, o2) = cursor(&ns_empty);
    let (ranked2, incomplete2) = Query::new(&idx2, &DiskText).completions_ranked(&ws2.path("a.cpp"), &t2, o2, 100);
    assert!(incomplete2, "empty prefix in namespace must mark incomplete");
    assert!(
        !ranked2.iter().any(|&(id, _)| matches!(idx2.db.name(id), "ns_helper" | "ns_global")),
        "namespace symbols should not appear on empty prefix"
    );

    // Once the user types a prefix character, namespace symbols appear.
    let ns_pref = src.replace("my_int_ptr->$", "ns_$");
    let ws3 = Ws::new(&[("a.cpp", &ns_pref.replace('$', ""))], &[]);
    let idx3 = ws3.index(&["a.cpp"]);
    let (t3, o3) = cursor(&ns_pref);
    let (ranked3, _) = Query::new(&idx3, &DiskText).completions_ranked(&ws3.path("a.cpp"), &t3, o3, 100);
    assert!(
        ranked3.iter().any(|&(id, _)| idx3.db.name(id) == "ns_helper"),
        "namespace symbols should appear after typing a prefix"
    );
}

#[test]
fn completion_resolves_auto_local_types() {
    let src = "\
struct Editor { int id; };
Editor* getEditor();
const Editor& getEditorRef();
void run() {
    auto ed = getEditor();
    const auto* ed_ptr = getEditor();
    const auto& ed_ref = getEditorRef();
    $
}
";
    let ws = Ws::new(&[("a.cpp", &src.replace('$', ""))], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let (t, o) = cursor(src);
    let locals = q.locals_in_scope(&ws.path("a.cpp"), &t, o, "");
    let detail_of = |name: &str| locals.iter().find(|l| l.name == name).map(|l| l.detail.as_str());
    assert_eq!(detail_of("ed"), Some("Editor* ed"));
    assert_eq!(detail_of("ed_ptr"), Some("const Editor* ed_ptr"));
    assert_eq!(detail_of("ed_ref"), Some("const Editor& ed_ref"));
}

#[test]
fn completion_summaries_show_types_and_signatures() {
    let src = "struct T { virtual const char* name(int a, float b = 1.0f) const = 0; static constexpr int kMax = 4; eastl::vector<int> items; T(int x) : v(x) {} int v; };\n\
               #define MAX_ITEMS 16\nenum class E { One = 1, Two };\nclass Foo : public T { };\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let by = |n: &str| idx.db.lookup(n).to_vec();
    let summary = |n: &str| {
        let ids = by(n);
        q.summaries(&ids[..1]).remove(0).unwrap_or_else(|| panic!("no summary for {n}"))
    };
    assert_eq!(summary("name"), "virtual const char* name(int a, float b = 1.0f) const = 0");
    assert_eq!(summary("kMax"), "static constexpr int kMax");
    assert_eq!(summary("items"), "eastl::vector<int> items");
    assert_eq!(summary("v"), "int v");
    assert_eq!(summary("Foo"), "class Foo");
    assert_eq!(summary("MAX_ITEMS"), "#define MAX_ITEMS 16");
}

#[test]
fn symbol_refs_follow_the_symbol_not_the_spelling() {
    let src = "struct Base { virtual void tick(int dt); int count; Base(); ~Base(); };\n\
struct Other { void tick(int dt); int count; };\n\
struct Thing : Base { void tick(int dt) override; };\n\
Base::Base() {}\nBase::~Base() {}\n\
void Base::tick(int dt) { count += dt; }\n\
void Thing::tick(int dt) { Base::tick(dt); }\n\
int use(Thing* t, Other& o, Base* b) { b->tick(1); t->tick(2); o.tick(3); o.count; return t->count; }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let nth = |needle: &str, n: usize| src.match_indices(needle).nth(n).unwrap().0 as u32;
    let starts = |r: &lightspeed::query::SymbolRefs| r.certain.iter().map(|l| l.start).collect::<Vec<_>>();

    // Virtual family: base, override, both out-of-line definitions, qualified call and virtual calls; not Other::tick.
    for from in [0, 2, 3, 6] {
        let r = q.symbol_refs(&p, src, nth("tick", from) + 1).unwrap();
        let want: Vec<u32> = [0, 2, 3, 4, 5, 6, 7].iter().map(|&n| nth("tick", n)).collect();
        assert_eq!(starts(&r), want, "from occurrence {from}");
        assert!(r.uncertain.is_empty(), "{:?}", r.uncertain);
    }
    let r = q.symbol_refs(&p, src, nth("tick", 1) + 1).unwrap();
    assert_eq!(starts(&r), [nth("tick", 1), nth("tick", 8)]);

    // Fields: Base::count is used unqualified in Base::tick and through Thing*; Other::count is separate.
    let r = q.symbol_refs(&p, src, nth("count", 0) + 1).unwrap();
    assert_eq!(starts(&r), [nth("count", 0), nth("count", 2), nth("count", 4)]);

    // A class renames together with its constructor and destructor.
    let r = q.symbol_refs(&p, src, nth("Base", 0) + 1).unwrap();
    let want: Vec<u32> = (0..11).map(|n| nth("Base", n)).collect();
    assert_eq!(starts(&r), want);

    // Parameters are not symbols.
    assert!(q.symbol_refs(&p, src, nth("dt", 0) + 1).is_none());
}

#[test]
fn references_to_a_method_only_return_methods() {
    let src = "struct Job { void done(); int n; };\n\
struct Flags { bool done; };\n\
void done();\n\
void Job::done() { n = 1; }\n\
void run(Job& j, Flags& f, int k) {\n  j.done(); f.done = true; done();\n  int done = 0; done++;\n  if (k) goto done;\n  k = 2;\ndone:\n  return;\n}\n\
void other(Job* j) { j->done(); auto done = [] {}; done(); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let nth = |needle: &str, n: usize| src.match_indices(needle).nth(n).unwrap().0 as u32;
    let r = q.symbol_refs(&p, src, nth("done", 0) + 1).unwrap();
    let all: Vec<u32> = r.certain.iter().chain(&r.uncertain).map(|l| l.start).collect();
    let want = [nth("done();", 0), nth("Job::done", 0) + 5, nth("j.done", 0) + 2, nth("j->done", 0) + 3];
    let mut want = want.to_vec();
    want.sort_unstable();
    assert_eq!(all.iter().copied().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>(), want, "certain {:?} uncertain {:?}", r.certain.iter().map(|l| l.start).collect::<Vec<_>>(), r.uncertain.iter().map(|l| l.start).collect::<Vec<_>>());
}

#[test]
fn references_never_cross_symbol_kinds() {
    // (source, [(occurrence of `zed` to click, occurrences that must be returned)])
    type Case = (&'static str, &'static [(usize, &'static [usize])]);
    let cases: &[Case] = &[
        // type vs function
        ("struct zed { int a; };\nint zed(int);\nvoid f() { struct zed v; zed(1); }\n", &[(0, &[0, 2]), (1, &[1, 3])]),
        // global variable vs field
        ("int zed;\nstruct S { int zed; void m(); };\nvoid S::m() { zed = 1; }\nvoid g(S& s) { zed = 2; s.zed = 3; }\n", &[(0, &[0, 3]), (1, &[1, 2, 4])]),
        // enum constant vs field
        ("enum E { zed };\nstruct T { int zed; };\nint f(T t) { return zed + t.zed; }\n", &[(0, &[0, 2]), (1, &[1, 3])]),
        // namespace vs field
        ("namespace zed { int q; }\nint f() { return zed::q; }\nstruct S { int zed; };\n", &[(0, &[0, 1]), (2, &[2])]),
        // alias vs field
        ("using zed = int;\nstruct S { int zed; };\nzed a;\n", &[(0, &[0, 2]), (1, &[1])]),
        // functions in different namespaces
        ("namespace A { void zed(); }\nnamespace B { void zed(); }\nvoid f() { A::zed(); B::zed(); }\n", &[(0, &[0, 2]), (1, &[1, 3])]),
        // class with its constructor and destructor vs a method of another class
        ("struct zed { zed(); ~zed(); };\nzed::zed() {}\nzed::~zed() {}\nstruct O { void zed(); };\nvoid f(O& o) { zed a; o.zed(); }\n", &[(0, &[0, 1, 2, 3, 4, 5, 6, 8]), (7, &[7, 9])]),
        // method vs field of another class vs label
        ("struct A { void zed(); };\nstruct B { int zed; };\nvoid f(A& a, B& b, int k) { a.zed(); b.zed = 1; if (k) goto zed; k = 2;\nzed: return; }\n", &[(0, &[0, 2]), (1, &[1, 3])]),
    ];
    for (n, (src, clicks)) in cases.iter().enumerate() {
        let ws = Ws::new(&[("a.cpp", src)], &[]);
        let idx = ws.index(&["a.cpp"]);
        let q = Query::new(&idx, &DiskText);
        let p = ws.path("a.cpp");
        let at: Vec<u32> = src.match_indices("zed").map(|(o, _)| o as u32).collect();
        for &(click, want) in *clicks {
            let r = q.symbol_refs(&p, src, at[click] + 1).unwrap_or_else(|| panic!("case {n}: nothing at occurrence {click}"));
            let mut got: Vec<usize> = r.certain.iter().chain(&r.uncertain).map(|l| at.iter().position(|&o| o == l.start).unwrap()).collect();
            got.sort_unstable();
            assert_eq!(got, want, "case {n}, from occurrence {click}: {src}");
        }
    }
}

#[test]
fn symbol_refs_cover_macros_and_enum_constants() {
    let hdr = "#pragma once\n#define MAX_ITEMS 16\n#define SQUARE(x) ((x) * (x))\nenum class Mode { Fast, Slow };\nenum Plain { Fast, Other };\n";
    let src = "#include \"h.h\"\nint a[MAX_ITEMS];\nint f(int v) { return SQUARE(v) + MAX_ITEMS; }\n\
Mode m = Mode::Fast; Plain p = Fast; int g(Mode x) { switch (x) { case Mode::Slow: return 1; case Mode::Fast: return 2; } return 0; }\n\
#ifdef MAX_ITEMS\nint y;\n#endif\n#undef MAX_ITEMS\n";
    let ws = Ws::new(&[("a.cpp", src), ("h.h", hdr)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let (p, hp) = (ws.path("a.cpp"), ws.path("h.h"));
    let nth = |s: &str, needle: &str, n: usize| s.match_indices(needle).nth(n).unwrap().0 as u32;
    let count = |r: &lightspeed::query::SymbolRefs| r.certain.len();

    // From the use and from the definition, every spelling in code, #ifdef and #undef is covered.
    for (path, text, n) in [(&p, src, 0), (&p, src, 1), (&hp, hdr, 0)] {
        let r = q.symbol_refs(path, text, nth(text, "MAX_ITEMS", n) + 1).unwrap();
        assert_eq!(count(&r), 5, "from {n}: {r:?}", r = r.certain);
    }
    let r = q.symbol_refs(&p, src, nth(src, "SQUARE", 0) + 1).unwrap();
    assert_eq!(count(&r), 2);

    // Enum constants of different enums stay apart.
    let r = q.symbol_refs(&p, src, nth(src, "Mode::Fast", 0) + 7).unwrap();
    assert_eq!(count(&r), 3, "{:?}", r.certain);
    let r = q.symbol_refs(&p, src, nth(src, "Fast;", 1) + 1).unwrap();
    assert_eq!(count(&r), 2, "{:?}", r.certain);
}

#[test]
fn macro_after_elaborated_type_keyword_resolves_def_refs_hover_and_semantic() {
    let hdr = "#pragma once\n#define EA_NODISCARD [[nodiscard]]\n#define MY_API\n";
    let src = "#include \"attrs.h\"\nclass EA_NODISCARD AsyncHandle {};\nstruct MY_API Widget {};\nenum class EA_NODISCARD Status { Ok };\n";
    let ws = Ws::new(&[("a.cpp", src), ("attrs.h", hdr)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let (p, hp) = (ws.path("a.cpp"), ws.path("attrs.h"));
    let nth = |s: &str, needle: &str, n: usize| s.match_indices(needle).nth(n).unwrap().0 as u32;

    // Go-to-definition and hover work on attribute/export macros right after `class`/`struct`/`enum class`.
    for (needle, occ) in [("EA_NODISCARD", 0), ("EA_NODISCARD", 1), ("MY_API", 0)] {
        let off = nth(src, needle, occ) + 1;
        let defs = q.definition(&p, src, off);
        assert_eq!(defs.len(), 1, "definition for {needle}#{occ}");
        assert_eq!(idx.db.symbol(defs[0]).kind, lightspeed::symbols::SymbolKind::Macro);
        assert_eq!(idx.db.name(defs[0]), needle);
        let hov = q.hover(&p, src, off).expect("hover should resolve macro");
        assert_eq!(hov.kind, "macro");
        assert!(hov.signature.contains(needle), "hover for {needle}: {}", hov.signature);
    }

    // References from both usage and #define find all 3 occurrences of EA_NODISCARD (1 def + 2 uses).
    for (path, text, off) in [
        (&p, src, nth(src, "EA_NODISCARD", 0) + 1),
        (&hp, hdr, nth(hdr, "EA_NODISCARD", 0) + 1),
    ] {
        let r = q.symbol_refs(path, text, off).expect("symbol_refs for EA_NODISCARD");
        assert_eq!(r.certain.len(), 3, "refs: {:?}", r.certain);
    }

    // Semantic tokens still classify EA_NODISCARD and MY_API as macros.
    let toks = q.semantic_tokens(&p, src, None);
    let has_macro_tok = |needle: &str, occ: usize| {
        let off = nth(src, needle, occ);
        toks.iter().any(|t| t.start == off && lightspeed::query::SEMANTIC_TYPES[t.ty as usize] == "macro")
    };
    assert!(has_macro_tok("EA_NODISCARD", 0));
    assert!(has_macro_tok("EA_NODISCARD", 1));
    assert!(has_macro_tok("MY_API", 0));
}

#[test]
fn symbol_search_matches_terms_in_any_order() {
    let src = "namespace gfx { struct Renderer { void draw_mesh(); void keyword(); }; }\n\
void key_word(); void KeyWord(); void word_key(); void keyboard(); void unrelated();\n\
struct RigidBody { int mass; };\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let found = |s: &str| q.search_symbols(s, 20).iter().map(|&i| idx.db.qualified_name(i)).collect::<Vec<_>>();

    // Joined spellings rank first, then the same words in other orders / positions.
    let r = found("key word");
    assert_eq!(r.len(), 4, "{r:?}");
    assert!(r[..3].iter().all(|n| n.ends_with("keyword") || n.ends_with("key_word") || n.ends_with("KeyWord")), "{r:?}");
    assert_eq!(r[3], "word_key", "{r:?}");
    assert_eq!(found("word key")[0], "word_key");

    // Case-insensitive, any order, container terms.
    assert_eq!(found("MESH draw"), ["gfx::Renderer::draw_mesh"]);
    assert_eq!(found("renderer mesh"), ["gfx::Renderer::draw_mesh"]);
    assert_eq!(found("gfx keyword"), ["gfx::Renderer::keyword"]);
    assert!(found("mesh nothing").is_empty() && found("   ").is_empty());
    assert_eq!(found("rigid"), ["RigidBody"]);
    assert_eq!(q.search_symbols("key", 2).len(), 2);
}

#[test]
fn forward_declarations_are_not_listed_and_do_not_change_colour() {
    let hdr = "class Widget;\nstruct Gadget;\nstruct Orphan;\n";
    let src = "#include \"h.h\"\nstruct Widget { int a; };\nclass Gadget { int b; };\nWidget* w; Gadget* g; Orphan* o;\n";
    let ws = Ws::new(&[("a.cpp", src), ("h.h", hdr)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let found = |s: &str| q.search_symbols(s, 20).iter().map(|&i| (idx.db.qualified_name(i), idx.db.file_path(i).ends_with("a.cpp"))).collect::<Vec<_>>();
    assert_eq!(found("Widget"), [("Widget".to_string(), true)]);
    assert_eq!(found("Gadget"), [("Gadget".to_string(), true)]);
    // Without a definition the forward declaration is all there is.
    assert_eq!(found("Orphan"), [("Orphan".to_string(), false)]);

    let toks = q.semantic_tokens(&ws.path("a.cpp"), src, None);
    let ty_at = |needle: &str, nth_hit: usize| {
        let at = src.match_indices(needle).nth(nth_hit).unwrap().0 as u32;
        toks.iter().find(|t| t.start == at).map(|t| t.ty)
    };
    // `Widget` is declared `class` in the header but defined as a struct.
    assert_eq!(ty_at("Widget", 1), ty_at("Widget", 0));
    assert_eq!(ty_at("Gadget", 1), ty_at("Gadget", 0));
    assert_eq!(ty_at("Widget", 1), ty_at("Gadget", 1), "struct and class definitions share a colour");
}

#[test]
fn hover_reports_declaration_docs_and_hierarchy() {
    let src = "// Base of all things.\n// Second line.\nstruct Base { virtual void tick(int dt); };\n\
               /** Derived thing. */\nstruct Thing : Base { void tick(int dt) override; int count; };\n\
               void use(Thing* t) { t->tick(1); t->count; }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |needle: &str, nth: usize| src.match_indices(needle).nth(nth).unwrap().0 as u32 + 1;

    let h = q.hover(&p, src, at("tick", 2)).unwrap();
    assert_eq!(h.signature, "virtual void tick(int dt)");
    assert_eq!(h.container, "Base");
    assert!(h.notes.iter().any(|n| n == "virtual") && h.notes.iter().any(|n| n.contains("family of 2")), "{:?}", h.notes);

    let h = q.hover(&p, src, at("count", 1)).unwrap();
    assert_eq!(h.signature, "int count");

    let h = q.hover(&p, src, at("Thing", 1)).unwrap();
    assert_eq!(h.signature, "struct Thing");
    assert_eq!(h.doc.as_deref(), Some("Derived thing."));
    assert!(h.notes.iter().any(|n| n == "bases: Base"), "{:?}", h.notes);

    let h = q.hover(&p, src, at("Base {", 0)).unwrap();
    assert_eq!(h.doc.as_deref(), Some("Base of all things.\nSecond line."));
    assert!(h.notes.iter().any(|n| n.contains("1 direct subclass")), "{:?}", h.notes);

    assert!(q.hover(&p, "   ", 1).is_none());
}

#[test]
fn forward_declared_names_stay_types_next_to_their_constructors() {
    let a = "class Ctx;\nstruct Both;\nCtx::Ctx() {}\nBoth::Both() {}\nenum class E;\nvoid f(Ctx* c, Both* b, E e);\n";
    let b = "class Ctx { public: Ctx(); };\nstruct Both { Both(); };\nenum class E { X };\n";
    let ws = Ws::new(&[("a.cpp", a), ("b.cpp", b)], &[]);
    let idx = ws.index(&["a.cpp", "b.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let toks = q.semantic_tokens(&ws.path("a.cpp"), a, None);
    let ty_at = |needle: &str, nth: usize| {
        let at = a.match_indices(needle).nth(nth).unwrap().0 as u32;
        toks.iter().find(|t| t.start == at).map(|t| t.ty)
    };
    let (class, strukt, enm) = (Some(1), Some(1), Some(3));
    // Forward declarations and parameter types are types, never the constructor's method colour.
    assert_eq!((ty_at("Ctx", 0), ty_at("Ctx", 3)), (class, class));
    assert_eq!((ty_at("Both", 0), ty_at("Both", 3)), (strukt, strukt));
    assert_eq!(ty_at("E;", 0), enm);
    assert_eq!(ty_at("E e", 0), enm);
}

#[test]
fn same_named_symbols_elsewhere_do_not_change_a_typedef_colour() {
    let a = "namespace ns {\ntypedef unsigned u32;\nstruct V { u32 x[4]; };\nu32 f(u32 a);\n}\n";
    let b = "struct Other { int u32; };\nnamespace lib { int u32; }\nenum { u32 = 1 };\n";
    for order in [["a.cpp", "b.cpp"], ["b.cpp", "a.cpp"]] {
        let ws = Ws::new(&[("a.cpp", a), ("b.cpp", b)], &[]);
        let idx = ws.index(&order);
        let q = Query::new(&idx, &DiskText);
        let toks = q.semantic_tokens(&ws.path("a.cpp"), a, None);
        // Declaration, member type, return type and parameter type all name `ns::u32`.
        for n in 0..4 {
            let at = a.match_indices("u32").nth(n).unwrap().0 as u32;
            assert_eq!(toks.iter().find(|t| t.start == at).map(|t| t.ty), Some(9), "use {n}, order {order:?}");
        }
    }
}

#[test]
fn include_names_are_one_string_token() {
    let src = "namespace core { int utils; }\n#include <pkg.core/utils.h>\n  # include \"core/utils.h\"\nint x = utils;\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let toks = q.semantic_tokens(&ws.path("a.cpp"), src, None);
    let at = |needle: &str| src.find(needle).unwrap() as u32;
    let strings: Vec<_> = toks.iter().filter(|t| t.ty == 13).map(|t| (t.start, t.len)).collect();
    assert_eq!(strings, [(at("pkg.core"), 16), (at("core/utils.h\""), 12)]);
    // Nothing inside the directives is classified separately; later code is unaffected.
    assert!(toks.iter().all(|t| t.ty == 13 || t.start < at("#include") || t.start > at("int x")), "{toks:?}");
    assert!(toks.windows(2).all(|w| w[0].start < w[1].start));
    assert!(toks.iter().any(|t| t.start == at("utils;")));
}

#[test]
fn include_lookalikes_in_comments_and_raw_strings_are_not_strings() {
    let src = "/*\n#include <in_block.h>\n*/\nconst char* a = R\"x(\n#include <in_raw.h>\n)x\";\nconst char* b = \"\\\n#include <in_str.h>\";\n// #include <in_line.h>\n// continued \\\n#include <in_cont.h>\n#include <real.h> // #include <tail.h>\nint z;\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let toks = q.semantic_tokens(&ws.path("a.cpp"), src, None);
    let at = |needle: &str| src.find(needle).unwrap() as u32;
    let strings: Vec<_> = toks.iter().filter(|t| t.ty == 13).map(|t| t.start).collect();
    assert_eq!(strings, [at("real.h")]);
}

#[test]
fn semantic_tokens_colour_ctor_member_initializers_as_properties() {
    let hdr = "\
struct Base { Base(int v); };
int helper(int v);
int m_log(int v);
struct Runner : Base {
    int m_executionMode;
    int m_log;
    int m_dependencies;
    int m_accessLevel;
    Runner(int executionMode, int log, int dependencies, int accessLevel)
        : Base(executionMode)
        , m_executionMode(executionMode)
        , m_log(helper(log))
        , m_dependencies(dependencies)
        , m_accessLevel{accessLevel}
    {}
    Runner(int log);
};
";
    let src = "\
#include \"h.h\"
Runner::Runner(int log)
    : Base(0)
    , m_executionMode(0)
    , m_log(log)
    , m_dependencies(0)
    , m_accessLevel(0)
{}
";
    let ws = Ws::new(&[("h.h", hdr), ("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);

    let ty_at = |text: &str, toks: &[lightspeed::query::SemTok], needle: &str, occ: usize| {
        let off = text.match_indices(needle).nth(occ).unwrap().0 as u32;
        toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize])
    };

    let h_toks = q.semantic_tokens(&ws.path("h.h"), hdr, None);
    assert_eq!(ty_at(hdr, &h_toks, "Base", 3), Some("class"));
    assert_eq!(ty_at(hdr, &h_toks, "m_executionMode", 1), Some("property"));
    assert_eq!(ty_at(hdr, &h_toks, "m_log", 2), Some("property"));
    assert_eq!(ty_at(hdr, &h_toks, "helper", 1), Some("function"));
    assert_eq!(ty_at(hdr, &h_toks, "m_dependencies", 1), Some("property"));
    assert_eq!(ty_at(hdr, &h_toks, "m_accessLevel", 1), Some("property"));
    assert_eq!(ty_at(hdr, &h_toks, "executionMode", 2), Some("parameter"));
    assert_eq!(ty_at(hdr, &h_toks, "log", 2), Some("parameter"));
    assert_eq!(ty_at(hdr, &h_toks, "log", 4), Some("parameter"));

    let c_toks = q.semantic_tokens(&ws.path("a.cpp"), src, None);
    assert_eq!(ty_at(src, &c_toks, "Base", 0), Some("class"));
    assert_eq!(ty_at(src, &c_toks, "m_executionMode", 0), Some("property"));
    assert_eq!(ty_at(src, &c_toks, "m_log", 0), Some("property"));
    assert_eq!(ty_at(src, &c_toks, "m_dependencies", 0), Some("property"));
    assert_eq!(ty_at(src, &c_toks, "m_accessLevel", 0), Some("property"));
    assert_eq!(ty_at(src, &c_toks, "log", 2), Some("parameter"));
}

#[test]
fn semantic_tokens_colour_non_call_member_fields_as_properties() {
    let hdr = "\
struct Arena { void alloc(); };
struct Thing {};
struct CreateInfo {
    const char* name;
    bool isLegacy;
    Arena* arena;
    int count;
    void (*onEvent)();
};
struct Initializer {
    Arena arena;
    int count;
};
struct Realm {
    template <typename T>
    T* createObject(int x) { return nullptr; }
};
struct Unrelated {
    const char* name() const { return \"\"; }
    bool isLegacy() const { return false; }
    Arena* arena() const { return nullptr; }
    int count() const { return 0; }
    int createObject;
};
";
    let src = "\
#include \"h.h\"
void setup(Initializer& init, Realm& realm) {
    CreateInfo createInfo;
    createInfo.name = \"Realm\";
    createInfo.isLegacy = true;
    createInfo.arena = &init.arena;
    createInfo.arena->alloc();
    if (createInfo.count < init.count) {
        realm.createObject<Thing>(1);
    }
    createInfo.onEvent();
}
";
    let ws = Ws::new(&[("h.h", hdr), ("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);

    let toks = q.semantic_tokens(&ws.path("a.cpp"), src, None);
    let ty_at = |needle: &str, occ: usize| {
        let off = src.match_indices(needle).nth(occ).unwrap().0 as u32;
        toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize])
    };

    assert_eq!(ty_at("name", 0), Some("property"));
    assert_eq!(ty_at("isLegacy", 0), Some("property"));
    assert_eq!(ty_at("arena", 0), Some("property"));
    assert_eq!(ty_at("arena", 1), Some("property"));
    assert_eq!(ty_at("arena", 2), Some("property"));
    assert_eq!(ty_at("alloc", 0), Some("method"));
    assert_eq!(ty_at("count", 0), Some("property"));
    assert_eq!(ty_at("count", 1), Some("property"));
    assert_eq!(ty_at("createObject", 0), Some("method"));
    assert_eq!(ty_at("onEvent", 0), Some("property"));
}

#[test]
fn function_local_struct_params_hover_semantic_locals_and_no_leak() {
    let color_h = "struct Color { unsigned char b, g, r, a; };\n";
    let attr_h = "struct Attr { int compare(const Attr* x, const Attr* y) const; };\n";
    let src = "\
#include \"color.h\"
#include \"attr.h\"
void outer() {
    if (true) {
        struct LessAttribute {
            int weight;
            bool operator()(const Attr* a, const Attr* b) const {
                return a->compare(a, b) < 0;
            }
            bool eq(const Attr* a, const Attr* b) const {
                return a == b;
            }
        };
    }
    int after = 0;
}
void unrelated() {
    int u1 = LessAttribute;
    int u2 = weight;
}
";
    let other_cpp = "void other_file() {\n    int x = LessAttribute;\n    int y = weight;\n}\n";

    let ws = Ws::new(
        &[("color.h", color_h), ("attr.h", attr_h), ("a.cpp", src), ("b.cpp", other_cpp)],
        &[],
    );
    let idx = ws.index(&["a.cpp", "b.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    let toks = q.semantic_tokens(&p, src, None);
    let ty_at = |text: &str, toks: &[lightspeed::query::SemTok], needle: &str, occ: usize| {
        let off = text.match_indices(needle).nth(occ).unwrap().0 as u32;
        toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize])
    };
    let off_after = |haystack: &str, anchor: &str, needle: &str| {
        let base = haystack.find(anchor).unwrap();
        (base + haystack[base..].find(needle).unwrap()) as u32
    };
    let ty_at_off = |toks: &[lightspeed::query::SemTok], off: u32| {
        toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize])
    };

    // LessAttribute is classified as class.
    assert_eq!(ty_at(src, &toks, "LessAttribute", 0), Some("class"));

    // Parameter declarations and body uses of `a` and `b` in `operator()` and `eq()` are "parameter", not "property".
    let op_a_decl = off_after(src, "operator()(const Attr* ", "a,");
    let op_b_decl = off_after(src, "operator()(const Attr* a, const Attr* ", "b)");
    let op_a_use1 = off_after(src, "return ", "a->compare");
    let op_a_use2 = off_after(src, "a->compare(", "a, b)");
    let op_b_use = off_after(src, "a->compare(a, ", "b)");
    let eq_a_decl = off_after(src, "eq(const Attr* ", "a,");
    let eq_b_decl = off_after(src, "eq(const Attr* a, const Attr* ", "b)");
    let eq_a_use = off_after(src, "return ", "a == b");
    let eq_b_use = off_after(src, "return a == ", "b;");

    for (label, off) in [
        ("op_a_decl", op_a_decl),
        ("op_b_decl", op_b_decl),
        ("op_a_use1", op_a_use1),
        ("op_a_use2", op_a_use2),
        ("op_b_use", op_b_use),
        ("eq_a_decl", eq_a_decl),
        ("eq_b_decl", eq_b_decl),
        ("eq_a_use", eq_a_use),
        ("eq_b_use", eq_b_use),
    ] {
        assert_eq!(ty_at_off(&toks, off), Some("parameter"), "{label}");
    }

    // Hover on `a` and `b` in `operator()` body returns parameter, not Color's field.
    let ha = q.hover(&p, src, op_a_use1).expect("hover on a");
    assert_eq!(ha.kind, "parameter");
    assert!(ha.signature.contains("const Attr* a"), "sig: {}", ha.signature);
    let hb = q.hover(&p, src, op_b_use).expect("hover on b");
    assert_eq!(hb.kind, "parameter");
    assert!(hb.signature.contains("const Attr* b"), "sig: {}", hb.signature);

    // locals_in_scope inside operator() includes a and b as Param and does not leak outside.
    let locals_in_op = q.locals_in_scope(&p, src, op_a_use1, "");
    assert!(locals_in_op.iter().any(|l| l.name == "a" && l.kind == lightspeed::query::LocalKind::Param), "{locals_in_op:?}");
    assert!(locals_in_op.iter().any(|l| l.name == "b" && l.kind == lightspeed::query::LocalKind::Param), "{locals_in_op:?}");
    let after_off = src.find("int after").unwrap() as u32;
    let locals_after = q.locals_in_scope(&p, src, after_off, "");
    assert!(!locals_after.iter().any(|l| l.name == "a" || l.name == "b"), "{locals_after:?}");

    // No visibility leakage in another function in the same file.
    let unrel_la = off_after(src, "int u1 = ", "LessAttribute");
    let unrel_w = off_after(src, "int u2 = ", "weight");
    assert!(q.definition(&p, src, unrel_la).is_empty(), "LessAttribute leaked in definition");
    assert!(q.definition(&p, src, unrel_w).is_empty(), "weight leaked in definition");
    assert_eq!(ty_at_off(&toks, unrel_la), None, "LessAttribute leaked in semantic_tokens");
    assert_eq!(ty_at_off(&toks, unrel_w), None, "weight leaked in semantic_tokens");

    // No visibility leakage in another file.
    let pb = ws.path("b.cpp");
    let b_toks = q.semantic_tokens(&pb, other_cpp, None);
    let b_la = off_after(other_cpp, "int x = ", "LessAttribute");
    let b_w = off_after(other_cpp, "int y = ", "weight");
    assert!(q.definition(&pb, other_cpp, b_la).is_empty(), "LessAttribute leaked to other file");
    assert!(q.definition(&pb, other_cpp, b_w).is_empty(), "weight leaked to other file");
    assert_eq!(ty_at_off(&b_toks, b_la), None, "LessAttribute leaked to other file semantic_tokens");
    assert_eq!(ty_at_off(&b_toks, b_w), None, "weight leaked to other file semantic_tokens");
}

#[test]
fn function_local_struct_search_ranking_and_out_of_line_scope() {
    let src = "\
struct LessAttributeGlobal {};
struct Foo {
    struct Entry { int v; };
    void bar();
};
void Foo::bar() {
    struct LessAttribute {
        void m() {
            Entry e;
        }
    };
}
";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    // Workspace search finds LessAttribute and ranks global ahead of function-local.
    let hits: Vec<String> = q
        .search_symbols("LessAttribute", 20)
        .into_iter()
        .map(|id| idx.db.qualified_name(id))
        .collect();
    let idx_global = hits.iter().position(|n| n == "LessAttributeGlobal").expect("global hit");
    let idx_local = hits.iter().position(|n| n.ends_with("::LessAttribute")).expect("local hit");
    assert!(idx_global < idx_local, "global should rank ahead of function-local: {hits:?}");

    // Out-of-line method scope preservation: Entry inside Foo::bar::LessAttribute::m resolves to Foo::Entry.
    let entry_use = src.find("Entry e;").unwrap() as u32;
    let defs = q.definition(&p, src, entry_use);
    assert_eq!(defs.len(), 1, "expected Foo::Entry definition, got {defs:?}");
    assert_eq!(idx.db.qualified_name(defs[0]), "Foo::Entry");
}

#[test]
fn function_local_struct_completion_and_receiver_types_do_not_leak() {
    let src = "\
void f() {
    struct LocalCfg { static int secret; };
    struct Visitor { int from_f; };
    struct Node { int only_in_f; };
    int a = LocalCfg::
    Visitor vf;
    vf.
}
void g() {
    struct Visitor { int from_g; };
    int b = LocalCfg::
    Visitor vg;
    vg.
}
void h(Node* n) {
    n->
}
";
    let other = "void k() {\n    int c = LocalCfg::\n}\n";
    let ws = Ws::new(&[("a.cpp", src), ("b.cpp", other)], &[]);
    let idx = ws.index(&["a.cpp", "b.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let pa = ws.path("a.cpp");
    let pb = ws.path("b.cpp");

    let comp_names = |path: &str, text: &str, anchor: &str| -> Vec<String> {
        let off = (text.find(anchor).unwrap() + anchor.len()) as u32;
        q.completions_ranked(path, text, off, 50)
            .0
            .into_iter()
            .map(|(id, _)| idx.db.name(id).to_owned())
            .collect()
    };

    // 1. Qualified `LocalCfg::` works inside `f()`, but does NOT leak into `g()` or `b.cpp`.
    assert!(comp_names(&pa, src, "int a = LocalCfg::").contains(&"secret".to_string()));
    assert!(!comp_names(&pa, src, "int b = LocalCfg::").contains(&"secret".to_string()));
    assert!(!comp_names(&pb, other, "int c = LocalCfg::").contains(&"secret".to_string()));

    // 2. Same-named local structs `f::Visitor` and `g::Visitor` do not collide on `v.` completion.
    let vf = comp_names(&pa, src, "vf.");
    assert!(vf.contains(&"from_f".to_string()), "expected from_f: {vf:?}");
    assert!(!vf.contains(&"from_g".to_string()), "g::Visitor leaked into f(): {vf:?}");

    let vg = comp_names(&pa, src, "vg.");
    assert!(vg.contains(&"from_g".to_string()), "expected from_g: {vg:?}");
    assert!(!vg.contains(&"from_f".to_string()), "f::Visitor leaked into g(): {vg:?}");

    // 3. Unindexed `Node* n` in `h()` does NOT resolve to `f::Node`.
    let nh = comp_names(&pa, src, "n->");
    assert!(!nh.contains(&"only_in_f".to_string()), "f::Node leaked into h(): {nh:?}");
}

#[test]
fn if_condition_logical_and_call_is_not_local_variable() {
    let src = "\
struct Item { bool ok; Item(int v); };
bool checkItem(int x);
Item* getItem(int x);
Item makeItem();

bool g_flag = true;

void run(bool flag, int x, bool extra) {
    if (flag && checkItem(x) && extra) {
        (void)x;
    }
    if (flag && checkItem(x)) {
        (void)x;
    }
    if (g_flag && checkItem(x)) {
        (void)x;
    }
    while (flag && checkItem(x)) {
        break;
    }
    if (Item* ptr = getItem(x)) {
        (void)ptr;
    }
    if (Item initVal(x); initVal.ok) {
        (void)initVal;
    }
    Item&& rref(makeItem());
    (void)rref;
}
";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    let toks = q.semantic_tokens(&p, src, None);
    let kind_at = |needle: &str, name: &str| {
        let base = src.find(needle).unwrap_or_else(|| panic!("missing {needle:?}"));
        let off = (base + needle.find(name).unwrap()) as u32;
        let loc = q.local_at(&p, src, off);
        let sem = toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize]);
        (loc.map(|l| l.kind), sem)
    };

    // Logical-AND calls inside `if`/`while` conditions must NOT be parsed as `Type&& var(args)`.
    assert_eq!(kind_at("if (flag && checkItem(x) && extra)", "checkItem"), (None, Some("function")));
    assert_eq!(kind_at("if (flag && checkItem(x))", "checkItem"), (None, Some("function")));
    assert_eq!(kind_at("if (g_flag && checkItem(x))", "checkItem"), (None, Some("function")));
    assert_eq!(kind_at("while (flag && checkItem(x))", "checkItem"), (None, Some("function")));

    // Genuine declarations in conditions, init-statements, and rvalue-ref statements still work.
    assert_eq!(kind_at("if (Item* ptr = getItem(x))", "ptr").0, Some(lightspeed::query::LocalKind::Variable));
    assert_eq!(kind_at("if (Item initVal(x); initVal.ok)", "initVal").0, Some(lightspeed::query::LocalKind::Variable));
    assert_eq!(kind_at("Item&& rref(makeItem());", "rref").0, Some(lightspeed::query::LocalKind::Variable));
}

#[test]
fn local_var_after_ifdef_directive_is_not_coloured_as_method() {
    let src = "\
#define FEATURE_DRAW 1
struct Buffer {};
struct Unrelated {
    void dst();
};
void pushItem(Buffer& b);

struct Renderer {
    Buffer m_a;
    Buffer m_b;
    void draw(bool flag) {
#ifdef FEATURE_DRAW
        auto& dst = flag ? m_a : m_b;
        pushItem(dst);
#else
        (void)flag;
#endif
    }
};
";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    let toks = q.semantic_tokens(&p, src, None);
    let check_local = |needle: &str| {
        let base = src.find(needle).unwrap();
        let off = (base + needle.find("dst").unwrap()) as u32;
        let loc = q.local_at(&p, src, off);
        let sem = toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize]);
        assert_eq!(loc.map(|l| l.kind), Some(lightspeed::query::LocalKind::Variable), "expected local var at {needle:?}");
        assert_eq!(sem, Some("variable"), "expected variable semantic token at {needle:?}, got {sem:?}");
    };

    check_local("auto& dst = flag");
    check_local("pushItem(dst);");
}

#[test]
fn preprocessor_directives_and_defined_are_not_coloured_as_cpp_symbols() {
    let src = "\
#define FEATURE_A 1
struct Helper {
    bool defined(int);
    void pragma();
    void warning(int);
    void push();
    void ifdef();
    void endif();
    void UNDEF_NAME();
};
#if defined(FEATURE_A) || defined(UNDEF_NAME)
int activeValue = 1;
#endif
#ifdef FEATURE_A
#pragma warning(push)
#endif
";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");

    let toks = q.semantic_tokens(&p, src, None);
    let tok_at = |needle: &str, ident: &str| {
        let base = src.find(needle).unwrap();
        let off = (base + needle.find(ident).unwrap()) as u32;
        toks.iter().find(|t| t.start == off).map(|t| lightspeed::query::SEMANTIC_TYPES[t.ty as usize])
    };

    assert_eq!(tok_at("defined(FEATURE_A)", "defined"), None);
    assert_eq!(tok_at("defined(UNDEF_NAME)", "defined"), None);
    assert_eq!(tok_at("defined(FEATURE_A)", "FEATURE_A"), Some("macro"));
    assert_eq!(tok_at("defined(UNDEF_NAME)", "UNDEF_NAME"), None);
    assert_eq!(tok_at("#ifdef FEATURE_A", "ifdef"), None);
    assert_eq!(tok_at("#ifdef FEATURE_A", "FEATURE_A"), Some("macro"));
    assert_eq!(tok_at("#pragma warning(push)", "pragma"), None);
    assert_eq!(tok_at("#pragma warning(push)", "warning"), None);
    assert_eq!(tok_at("#pragma warning(push)", "push"), None);
    assert_eq!(tok_at("#endif\n#ifdef", "endif"), None);
}




