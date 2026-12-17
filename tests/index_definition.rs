//! Go-to-definition: scope, qualifier, overload and alias resolution.

mod common;

use common::{Ws, cursor, names};
use lightspeed::query::{DiskText, Query};

#[test]
fn definition_picks_overload_by_arity_and_scope() {
    let src = "struct Foo { void f(int a); void f(int a, int b); void g(); };\n\
               void Foo::g() { f(1, 2); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let (text, off) = cursor("struct Foo { void f(int a); void f(int a, int b); void g(); };\nvoid Foo::g() { $f(1, 2); }\n");
    let defs = q.definition(&ws.path("a.cpp"), &text, off);
    assert_eq!(defs.len(), 1);
    assert_eq!(idx.db.signature(defs[0]).unwrap().arity, 2);
}

#[test]
fn definition_prefers_out_of_line_implementation() {
    let ws = Ws::new(
        &[
            ("foo.h", "#pragma once\nstruct Foo { void run(); };\n"),
            ("foo.cpp", "#include \"foo.h\"\nvoid Foo::run() {}\n"),
            ("use.cpp", "#include \"foo.h\"\nvoid go(Foo& f) { f.run(); }\n"),
        ],
        &[],
    );
    let idx = ws.index(&["foo.cpp", "use.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let text = std::fs::read_to_string(ws.path("use.cpp")).unwrap();
    let off = text.find("run").unwrap() as u32;
    let defs = q.definition(&ws.path("use.cpp"), &text, off);
    assert_eq!(defs.len(), 1);
    let loc = q.location(defs[0]).unwrap();
    assert!(idx.files[loc.file as usize].path.ends_with("foo.cpp"));
}

#[test]
fn qualified_name_selects_namespace() {
    let src = "namespace A { void g(); }\nnamespace B { void g(); }\nvoid h() { A::g(); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let off = src.rfind("g()").unwrap() as u32;
    let defs = q.definition(&ws.path("a.cpp"), src, off);
    assert_eq!(names(&idx, &defs), ["A::g"]);
}

#[test]
fn class_definition_beats_forward_declaration() {
    let src = "struct W;\nstruct W { int x; };\nvoid f(W* w);\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let off = src.find("(W*").unwrap() as u32 + 1;
    let defs = q.definition(&ws.path("a.cpp"), src, off);
    assert_eq!(defs.len(), 1);
    assert!(idx.db.symbol(defs[0]).flags.contains(lightspeed::symbols::SymbolFlags::DEFINITION));
}

#[test]
fn definition_skips_forward_declarations_across_files_and_scopes() {
    let ws = Ws::new(
        &[
            ("fwd.h", "#pragma once\nnamespace gfx { class Mesh; struct Vertex; enum class Kind : int; template <class T> class Vec; }\nclass Window;\n"),
            ("mesh.h", "#pragma once\nnamespace gfx {\nclass Mesh { public: int n; };\nstruct Vertex { float x; };\nenum class Kind : int { A, B };\ntemplate <class T> class Vec { T v; };\n}\n"),
            ("window.h", "#pragma once\nclass Window { public: void show(); };\n"),
            (
                "use.cpp",
                "#include \"fwd.h\"\n#include \"mesh.h\"\n#include \"window.h\"\nclass Window;\nnamespace gfx { class Mesh; }\n\
                 void go(gfx::Mesh* m, gfx::Vertex* v, gfx::Kind k, gfx::Vec<int>* ve, Window* w, class Window* w2) {}\n",
            ),
            ("only.cpp", "class Lonely;\nvoid f(Lonely* l);\n"),
        ],
        &[],
    );
    let idx = ws.index(&["use.cpp", "only.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("use.cpp");
    let text = std::fs::read_to_string(&p).unwrap();
    let go = text.find("void go").unwrap();
    let at = |s: &str, nth: usize| (go + text[go..].match_indices(s).nth(nth).unwrap().0) as u32;
    let is_def = |id| idx.db.symbol(id).flags.contains(lightspeed::symbols::SymbolFlags::DEFINITION);
    let file_of = |id| idx.files[q.location(id).unwrap().file as usize].path.rsplit('/').next().unwrap().to_owned();
    for (what, off, file) in [
        ("Mesh", at("Mesh", 0), "mesh.h"),
        ("Vertex", at("Vertex", 0), "mesh.h"),
        ("Kind", at("Kind", 0), "mesh.h"),
        ("Vec", at("Vec", 0), "mesh.h"),
        ("Window", at("Window*", 0), "window.h"),
        ("class Window", at("Window*", 1), "window.h"),
    ] {
        let defs = q.definition(&p, &text, off);
        assert!(!defs.is_empty(), "{what}");
        assert!(defs.iter().all(|&d| is_def(d)), "{what} resolved to a forward declaration: {:?}", names(&idx, &defs));
        assert!(defs.iter().all(|&d| file_of(d) == file), "{what} -> {:?}", defs.iter().map(|&d| file_of(d)).collect::<Vec<_>>());
    }

    // Clicking the forward declaration itself jumps to the definition too.
    let fwd = text.find("class Window;").unwrap() as u32 + 6;
    let defs = q.definition(&p, &text, fwd);
    assert!(defs.iter().all(|&d| is_def(d) && file_of(d) == "window.h"), "{:?}", names(&idx, &defs));
    let ns = text.find("class Mesh;").unwrap() as u32 + 6;
    let defs = q.definition(&p, &text, ns);
    assert!(defs.iter().all(|&d| is_def(d) && file_of(d) == "mesh.h"), "{:?}", names(&idx, &defs));

    // With no definition anywhere, the forward declaration is the answer.
    let only = std::fs::read_to_string(ws.path("only.cpp")).unwrap();
    let defs = q.definition(&ws.path("only.cpp"), &only, only.find("Lonely*").unwrap() as u32);
    assert_eq!(names(&idx, &defs), ["Lonely"]);
}

#[test]
fn variable_template_with_default_bool_param_does_not_leak_symbols() {
    let src = "#pragma warning(push)\n#pragma warning(disable : 4806) // no value\n\
               template <class _Elem1, class _Elem2,\n    bool = sizeof(_Elem1) == sizeof(_Elem2) && is_integral_v<_Elem1> && is_integral_v<_Elem2>>\n\
               constexpr bool _Can_memcmp_elements =\n    is_same_v<_Elem1, bool> || is_same_v<_Elem2, bool> || static_cast<_Elem1>(-1) == static_cast<_Elem2>(-1);\n\
               #pragma warning(pop)\nstruct After { int x; };\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let all: Vec<String> = idx.live_files().flat_map(|(f, _)| idx.file_symbols(f)).map(|s| format!("{:?} {}", idx.db.symbol(s).kind, idx.db.qualified_name(s))).collect();
    assert!(idx.db.lookup("static_cast").is_empty(), "{all:?}");
    assert_eq!(idx.db.lookup("_Can_memcmp_elements").len(), 1, "{all:?}");
    assert_eq!(idx.db.lookup("After").len(), 1, "{all:?}");
}

#[test]
fn unqualified_names_do_not_match_members_of_unrelated_scopes() {
    let src = "namespace Dummy { struct Test { unsigned long u64; }; }\n\
               namespace t { using u64 = unsigned long; enum Plain { Red }; enum class Strong { Blue }; }\n\
               namespace other { void helper(int); }\n\
               namespace { struct Hidden { int h; }; }\n\
               namespace t { void inside() { u64 a; } }\n\
               struct Outer { using Id = int; Id make(); struct Inner { Id x; }; };\n\
               int test_func() { u64 vv; Red; Hidden h; helper(1); }\n\
               void other_fn() { using namespace t; u64 w; Red; }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |s: &str, nth: usize| src.match_indices(s).nth(nth).unwrap().0 as u32;
    let func = at("int test_func", 0) as usize;
    let in_func = |s: &str| (func + src[func..].find(s).unwrap()) as u32;

    // Neither `Dummy::Test::u64` nor `t::u64` is visible from the global function.
    assert!(names(&idx, &q.definition(&p, src, in_func("u64 vv"))).is_empty());
    // Unscoped enumerators of a namespace aren't visible either; anonymous namespaces are.
    assert!(names(&idx, &q.definition(&p, src, in_func("Red"))).is_empty());
    assert_eq!(names(&idx, &q.definition(&p, src, in_func("Hidden"))).len(), 1);
    // Function calls stay lenient (argument-dependent lookup finds them).
    assert_eq!(names(&idx, &q.definition(&p, src, in_func("helper"))), ["other::helper"]);

    // Inside the namespace, and via `using namespace`, they resolve.
    assert_eq!(names(&idx, &q.definition(&p, src, at("u64 a", 0))), ["t::u64"]);
    let other = at("void other_fn", 0) as usize;
    assert_eq!(names(&idx, &q.definition(&p, src, (other + src[other..].find("u64 w").unwrap()) as u32)), ["t::u64"]);
    assert_eq!(names(&idx, &q.definition(&p, src, (other + src[other..].rfind("Red").unwrap()) as u32)), ["t::Plain::Red"]);
    // Declaration sites resolve to themselves, and class-scope names resolve in nested scopes.
    assert_eq!(names(&idx, &q.definition(&p, src, at("u64;", 0))), ["Dummy::Test::u64"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("Id x", 0))), ["Outer::Id"]);
}

#[test]
fn template_parameters_are_local_names() {
    let src = "struct T {};\ntemplate<class T, int N = 3> struct Box {\n T v; T get(T d) { return d; }\n int arr[N];\n};\n\
               template<typename U> U id(U x) { U y = x; return y; }\n\
               template<class T> struct Other { T w; };\nT global;\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |s: &str, nth: usize| src.match_indices(s).nth(nth).unwrap().0 as u32;
    // Box's T: header, `T v`, `T get`, `T d` = 4 uses; Other's T and the struct T are separate.
    let l = q.local_at(&p, src, at("T v", 0)).unwrap();
    assert_eq!(l.uses.len(), 4);
    assert!(q.local_at(&p, src, at("T v", 0)).is_some());
    assert_eq!(q.local_at(&p, src, at("U y", 0)).unwrap().uses.len(), 4);
    assert_eq!(q.local_at(&p, src, at("N]", 0)).unwrap().uses.len(), 2);
    assert_eq!(q.local_at(&p, src, at("T w", 0)).unwrap().uses.len(), 2);
    assert!(q.local_at(&p, src, at("T global", 0)).is_none());
    assert_eq!(q.hover(&p, src, at("T v", 0)).unwrap().kind, "template parameter");
}

#[test]
fn specializations_resolve_to_matching_template() {
    let src = "template<class T> struct X { void gen(); };\n\
               template<> struct X<int> { void ints(); };\n\
               template<class T> struct X<T*> { T deref(); };\n\
               struct Foo { void run(); };\n\
               void f(X<int> a, X<Foo*> b, X<float> c) { a.ints(); b.deref().run(); c.gen(); X<int> z; X<float> w; }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |s: &str| src.find(s).unwrap() as u32;
    let d = q.definition(&p, src, at("X<int> z"));
    assert_eq!(d.len(), 1);
    assert_eq!(idx.db.symbol(d[0]).name_offset, src.find("X<int> {").unwrap() as u32);
    let d = q.definition(&p, src, at("X<float> w"));
    assert_eq!(d.len(), 1);
    assert_eq!(idx.db.symbol(d[0]).name_offset, src.find("X {").unwrap() as u32);
    assert_eq!(names(&idx, &q.definition(&p, src, at("ints()"))), ["X::ints"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("c.gen") + 2)), ["X::gen"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("run(); c"))), ["Foo::run"]);
}

#[test]
fn alias_targets_resolve_in_their_enclosing_scope() {
    let src = "namespace a { struct Impl { void one(); }; using Alias = Impl; }\n\
               namespace b { struct Impl { void two(); }; using Alias = Impl; }\n\
               void f() { a::Alias x; x.one(); b::Alias y; y.two(); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |s: &str| (src.find(s).unwrap() + 2) as u32;
    assert_eq!(names(&idx, &q.definition(&p, src, at("x.one"))), ["a::Impl::one"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("y.two"))), ["b::Impl::two"]);
}

#[test]
fn free_function_overload_chosen_by_argument_type() {
    let main = "struct Guid {};\nstruct Name {};\nstruct SubGuid : Guid {};\nstruct SA { void memberA(); };\nstruct SB { void memberB(); };\nstruct SC { void memberC(); };\n\
         SA toString(const Name& n);\nSB toString(const Guid& g);\nSC toString(int a, int b);\nSA toString(float f);\n\
         void f(Guid guid, Name name, SubGuid sub) {\n\
          auto x = toString(guid);\n x.memberB();\n\
          auto y = toString(name);\n y.memberA();\n\
          auto z = toString(sub);\n z.memberB();\n\
          auto w = toString(1, 2);\n w.memberC();\n}\n";
    let ws = Ws::new(&[("a.cpp", main)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    for (v, want) in [("x", "SB::memberB"), ("y", "SA::memberA"), ("z", "SB::memberB"), ("w", "SC::memberC")] {
        let stmt = format!("{v}.member");
        let off = (main.find(&stmt).unwrap() + 3) as u32;
        assert_eq!(names(&idx, &q.definition(&p, main, off)), [want], "{v}");
    }
}

#[test]
fn alias_cycles_with_many_same_named_aliases_terminate() {
    let mut src = String::new();
    for i in 0..300 {
        src.push_str(&format!("namespace n{i} {{ using A = B; using B = A; }}\n"));
    }
    src.push_str("struct Foo { void run(); };\nvoid f() { A a; a.run(); Foo g; g.run(); }\n");
    let ws = Ws::new(&[("a.cpp", &src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let t = std::time::Instant::now();
    let off = (src.find("a.run").unwrap() + 2) as u32;
    let _ = q.definition(&p, &src, off);
    assert_eq!(names(&idx, &q.definition(&p, &src, (src.find("g.run").unwrap() + 2) as u32)), ["Foo::run"]);
    assert!(t.elapsed().as_secs() < 5, "alias resolution blew up");
}

#[test]
fn reserved_words_are_never_symbols() {
    let src = "struct static_cast_t {};\nint go(long x) { int y = static_cast<int>(x); return sizeof(y) + (this ? 1 : 0); }\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    for w in ["static_cast<", "int y", "return", "sizeof", "long x"] {
        let off = src.find(w).unwrap() as u32;
        assert!(q.definition(&p, src, off).is_empty(), "{w}");
        assert!(q.hover(&p, src, off).is_none(), "{w}");
    }
    assert_eq!(names(&idx, &q.definition(&p, src, src.find("static_cast_t").unwrap() as u32)), ["static_cast_t"]);
}

#[test]
fn using_directives_and_aliases_from_headers_and_namespace_aliases() {
    let types = "#pragma once\nnamespace gfx { using u64 = unsigned long; struct Mesh {}; }\nnamespace fs = gfx;\n\
                 inline void f() { using namespace other; }\nnamespace other { struct Leak {}; }\n";
    let hdr = "#pragma once\n#include \"types.h\"\nusing namespace gfx;\n";
    let main = "#include \"hdr.h\"\nvoid g() { u64 a; Mesh m; fs::Mesh n; Leak l; }\n";
    let ws = Ws::new(&[("types.h", types), ("hdr.h", hdr), ("a.cpp", main)], &[]);
    let mut idx = ws.index(&["a.cpp"]);
    let p = ws.path("a.cpp");
    {
        let q = Query::new(&idx, &DiskText);
        let at = |s: &str| main.find(s).unwrap() as u32;
        assert_eq!(names(&idx, &q.definition(&p, main, at("u64 a"))), ["gfx::u64"]);
        assert_eq!(names(&idx, &q.definition(&p, main, at("Mesh m"))), ["gfx::Mesh"]);
        assert_eq!(names(&idx, &q.definition(&p, main, at("Mesh n"))), ["gfx::Mesh"]);
        // A using inside a function body in a header doesn't leak into includers.
        assert!(names(&idx, &q.definition(&p, main, at("Leak"))).is_empty());
    }
    // Removing the using from the header must invalidate the cached closure.
    ws.write("hdr.h", "#pragma once\n#include \"types.h\"\n");
    idx.update(&ws.path("hdr.h"), None);
    idx.update(&p, None);
    idx.flush();
    let q = Query::new(&idx, &DiskText);
    let at = main.find("u64 a").unwrap() as u32;
    assert!(names(&idx, &q.definition(&p, main, at)).is_empty());
}

#[test]
fn typedef_struct_declarators_are_indexed() {
    let src = "typedef struct _SEC {\n int a;\n} SEC, *PSEC;\ntypedef union _U { int a; } U;\nvoid f(const SEC& s);\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    for n in ["_SEC", "SEC", "PSEC", "U"] {
        assert_eq!(idx.db.lookup(n).len(), 1, "{n}");
    }
    let q = Query::new(&idx, &DiskText);
    let defs = q.definition(&ws.path("a.cpp"), src, src.find("SEC&").unwrap() as u32);
    assert_eq!(defs.len(), 1);
}

#[test]
fn typedef_struct_with_anonymous_union_and_macro_attrs() {
    let src = "#define UNALIGNED\n#include \"w.h\"\nvoid f(const IMAGE_RELOCATION& r, PIMAGE_RELOCATION p);\n";
    let w = "typedef unsigned long DWORD; typedef unsigned short WORD;\n#pragma pack(push, 2)\n\
             typedef struct _IMAGE_RELOCATION {\n    union {\n        DWORD   VirtualAddress;\n        DWORD   RelocCount;   // c\n    } DUMMYUNIONNAME;\n    DWORD   SymbolTableIndex;\n    WORD    Type;\n} IMAGE_RELOCATION;\n\
             typedef IMAGE_RELOCATION UNALIGNED *PIMAGE_RELOCATION;\n#pragma pack(pop)\n";
    let ws = Ws::new(&[("a.cpp", src), ("w.h", w)], &[]);
    let idx = ws.index(&["a.cpp"]);
    for n in ["IMAGE_RELOCATION", "PIMAGE_RELOCATION", "SymbolTableIndex"] {
        assert_eq!(idx.db.lookup(n).len(), 1, "{n}");
    }
    let q = Query::new(&idx, &DiskText);
    let defs = q.definition(&ws.path("a.cpp"), src, src.find("IMAGE_RELOCATION&").unwrap() as u32);
    assert_eq!(defs.len(), 1);
}

#[test]
fn parameters_and_locals_bind_lexically() {
    let src = "struct S { int name; void find(const char* name) const; int get(int x); };\n\
int name;\n\
void S::find(const char* name) const {\n  use(name);\n  { int name = 1; name++; }\n  name;\n}\n\
int S::get(int x) {\n  int a = x, b = 2;\n  for (auto i = 0; i < b; ++i) { a += i; }\n  auto fn = [x](int y, int z) { return x + y + z; };\n  if (auto p = &a) return *p + this->name + o.name;\n  return a;\n}\n\
S::S(int name) : name(name) { }\n\
void decl_only(Foo& item, int);\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |needle: &str, nth: usize| src.match_indices(needle).nth(nth).unwrap().0 as u32 + 1;
    let uses = |needle: &str, nth: usize| q.local_at(&p, src, at(needle, nth)).map(|l| l.uses.len());

    // `name` occurrences: 0 field, 1 param in the class decl, 2 global, 3 param decl, 4 use, 5-6 inner local, 7 use of param, 8-9 member accesses.
    assert_eq!(uses("name", 0), None);
    assert_eq!(uses("name", 1), Some(1)); // declaration-only parameter
    assert_eq!(uses("name", 2), None);
    for n in [3, 4, 7] {
        assert_eq!(uses("name", n), Some(3), "param occurrence {n}"); // decl + use(name) + trailing `name;`
    }
    for n in [5, 6] {
        assert_eq!(uses("name", n), Some(2), "inner local occurrence {n}"); // `int name = 1; name++`
    }
    assert_eq!(uses("name", 8), None);
    assert_eq!(uses("name", 9), None);
    let h = q.hover(&p, src, at("name", 4)).unwrap();
    assert_eq!((h.signature.as_str(), h.kind.as_str(), h.container.as_str()), ("const char* name", "parameter", "S::find"));

    // Multiple declarators, for-init, lambda params, if-init.
    assert_eq!(uses("a = x", 0), Some(4)); // decl, a += i, &a, return a
    assert_eq!(uses("b = 2", 0), Some(2));
    assert_eq!(uses("i = 0", 0), Some(4));
    assert_eq!(uses(" x) {", 0), Some(4)); // param, `a = x`, lambda capture, lambda body use
    assert_eq!(uses(" y,", 0), Some(2));
    assert_eq!(uses("p = &a", 0), Some(2));
    let h = q.hover(&p, src, at("b = 2", 0)).unwrap();
    assert_eq!((h.signature.as_str(), h.kind.as_str()), ("int b", "local variable"));
    let h = q.hover(&p, src, at("p = &a", 0)).unwrap();
    assert_eq!(h.signature, "auto p");

    // Constructor initializer list: the member is not the parameter.
    let ctor = src.find("S::S(int name)").unwrap();
    let param = (ctor + "S::S(int ".len()) as u32;
    assert_eq!(q.local_at(&p, src, param).unwrap().uses.len(), 2); // decl + `(name)` argument
    let member = (ctor + "S::S(int name) : ".len()) as u32;
    assert!(q.local_at(&p, src, member).is_none());

    // Unnamed parameters are not declarations.
    assert_eq!(uses("item", 0), Some(1));
    assert!(q.local_at(&p, src, at("int)", 0)).is_none());
}

#[test]
fn definition_follows_auto_range_for_and_operators() {
    let src = "struct A { int val; };\nstruct B { int val; };\nstruct Vec { A* begin(); A* end(); };\nstruct H { B* operator->(); };\nVec make();\n\
               void f(H h, Vec v) {\n  for (auto& e : v) e.val;\n  auto k = *h.operator->();\n  h->val;\n  auto m = make();\n  for (auto& q : m) q.val;\n}\n";
    let ws = Ws::new(&[("a.cpp", src)], &[]);
    let idx = ws.index(&["a.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let p = ws.path("a.cpp");
    let at = |needle: &str, nth: usize| src.match_indices(needle).nth(nth).unwrap().0 as u32 + 1;
    // Occurrences of `val`: 0,1 decls; 2 in `e.val`; 3 in `h->val`; 4 in `q.val`.
    assert_eq!(names(&idx, &q.definition(&p, src, at("val", 2))), ["A::val"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("val", 3))), ["B::val"]);
    assert_eq!(names(&idx, &q.definition(&p, src, at("val", 4))), ["A::val"]);
}

#[test]
fn free_function_declarations_and_definitions_link_across_files() {
    let hdr = "#pragma once\n#define API\nnamespace fb {\n\
               struct DbObject {};\n\
               struct EventA {};\n\
               struct EventB {};\n\
               API DbObject encode(const EventA& ev);\n\
               API DbObject encode(const EventB& ev);\n\
               API bool decode(const DbObject& obj, EventA& out);\n\
               API bool decode(const DbObject& obj, EventB& out);\n\
               API void decodePaths(const DbObject& obj);\n\
               }\n";
    let cpp = "#include \"msgs.h\"\nnamespace fb {\n\
               DbObject encode(const EventA& ev) { return {}; }\n\
               DbObject encode(const EventB& ev) { return {}; }\n\
               bool decode(const DbObject& obj, EventA& out) { return true; }\n\
               bool decode(const DbObject& obj, EventB& out) { return true; }\n\
               void decodePaths(const DbObject& obj) {}\n\
               }\n";
    let caller = "#include \"msgs.h\"\nvoid use(const fb::EventA& a) { fb::encode(a); fb::decodePaths(fb::DbObject{}); }\n";
    let ws = Ws::new(&[("msgs.h", hdr), ("msgs.cpp", cpp), ("caller.cpp", caller)], &[]);
    let idx = ws.index(&["msgs.cpp", "caller.cpp"]);
    let q = Query::new(&idx, &DiskText);
    let hp = ws.path("msgs.h");
    let cp = ws.path("msgs.cpp");
    let up = ws.path("caller.cpp");
    let off = |text: &str, needle: &str| text.find(needle).unwrap() as u32;
    let loc = |ids: &[lightspeed::SymbolId]| -> Vec<(String, u32)> {
        ids.iter().map(|&id| (idx.db.file_path(id).to_string(), idx.db.symbol(id).name_offset)).collect()
    };

    // Header declaration -> exact matching .cpp definition.
    let h_enc_a = off(hdr, "encode(const EventA");
    let c_enc_a = off(cpp, "encode(const EventA");
    let h_enc_b = off(hdr, "encode(const EventB");
    let c_enc_b = off(cpp, "encode(const EventB");
    let h_dec_a = off(hdr, "decode(const DbObject& obj, EventA");
    let c_dec_a = off(cpp, "decode(const DbObject& obj, EventA");
    let h_dec_b = off(hdr, "decode(const DbObject& obj, EventB");
    let c_dec_b = off(cpp, "decode(const DbObject& obj, EventB");
    let h_paths = off(hdr, "decodePaths(");
    let c_paths = off(cpp, "decodePaths(");

    assert_eq!(loc(&q.definition(&hp, hdr, h_enc_a)), vec![(cp.clone(), c_enc_a)]);
    assert_eq!(loc(&q.definition(&hp, hdr, h_enc_b)), vec![(cp.clone(), c_enc_b)]);
    assert_eq!(loc(&q.definition(&hp, hdr, h_dec_a)), vec![(cp.clone(), c_dec_a)]);
    assert_eq!(loc(&q.definition(&hp, hdr, h_dec_b)), vec![(cp.clone(), c_dec_b)]);
    assert_eq!(loc(&q.definition(&hp, hdr, h_paths)), vec![(cp.clone(), c_paths)]);

    // .cpp definition -> exact matching .h declaration via textDocument/declaration.
    assert_eq!(loc(&q.declarations(&cp, cpp, c_enc_a)), vec![(hp.clone(), h_enc_a)]);
    assert_eq!(loc(&q.declarations(&cp, cpp, c_enc_b)), vec![(hp.clone(), h_enc_b)]);
    assert_eq!(loc(&q.declarations(&cp, cpp, c_dec_a)), vec![(hp.clone(), h_dec_a)]);
    assert_eq!(loc(&q.declarations(&cp, cpp, c_dec_b)), vec![(hp.clone(), h_dec_b)]);
    assert_eq!(loc(&q.declarations(&cp, cpp, c_paths)), vec![(hp.clone(), h_paths)]);

    // .cpp definition -> itself on definition (so LSP stay_put recognizes we're on the definition).
    assert_eq!(loc(&q.definition(&cp, cpp, c_enc_a)), vec![(cp.clone(), c_enc_a)]);
    assert_eq!(loc(&q.definition(&cp, cpp, c_paths)), vec![(cp.clone(), c_paths)]);

    // Call sites resolve to the .cpp definition, not the .h declaration.
    assert_eq!(loc(&q.definition(&up, caller, off(caller, "encode(a)"))), vec![(cp.clone(), c_enc_a)]);
    assert_eq!(loc(&q.definition(&up, caller, off(caller, "decodePaths("))), vec![(cp.clone(), c_paths)]);
}

#[test]
fn definition_drops_macro_expanded_forward_decl_from_relative_force_include() {
    use lightspeed::workspace::compile_commands::CompileDb;
    use lightspeed::workspace::index::{Index, IndexConfig};

    let pch = "#pragma once\n#define MY_INTERFACE struct\n";
    let def_h = "#pragma once\nnamespace ns { MY_INTERFACE Widget { int value; }; }\n";
    let fwd_h = "#pragma once\nnamespace ns { MY_INTERFACE Widget; void useWidget(const Widget*); }\n";
    let tu_cpp = "#include \"def.h\"\n#include \"fwd.h\"\nvoid f(const ns::Widget* w) { ns::useWidget(w); }\n";

    let ws = Ws::new(
        &[("pch_dir/pch.h", pch), ("inc/def.h", def_h), ("inc/fwd.h", fwd_h), ("src/tu.cpp", tu_cpp)],
        &[],
    );
    let build_dir = ws.path("build");
    std::fs::create_dir_all(&build_dir).unwrap();
    let json = serde_json::json!([{
        "directory": build_dir,
        "file": ws.path("src/tu.cpp"),
        "arguments": [
            "clang-cl",
            "/c",
            "/FI", "pch.h",
            format!("-I{}", ws.path("pch_dir")),
            format!("-I{}", ws.path("inc")),
            ws.path("src/tu.cpp")
        ]
    }])
    .to_string();
    let cdb = CompileDb::from_json(&json).unwrap();
    let idx = Index::build(cdb, IndexConfig::default());
    let q = Query::new(&idx, &DiskText);

    let tu_path = ws.path("src/tu.cpp");
    let def_path = ws.path("inc/def.h");
    let off = tu_cpp.find("Widget").unwrap() as u32;
    let defs = q.definition(&tu_path, tu_cpp, off);
    let hits: Vec<_> = defs.iter().map(|&id| (idx.db.file_path(id).to_string(), idx.db.symbol(id).kind)).collect();
    assert_eq!(hits, vec![(def_path, lightspeed::symbols::SymbolKind::Struct)]);
}

#[test]
fn definition_prefers_included_symbol_over_unincluded_third_party_macros() {
    let array_h = "#pragma once\ntemplate<typename T>\nclass TArray { public: T* data; };\n";
    let skia_h = "#pragma once\n#define TArray SKIA_TArray\n";
    let skia_cpp = "#include \"skia.h\"\n#define TArray SKIA_TArray\nint skia_fn() { return 0; }\n";
    let actor_h = "#pragma once\n#include \"Core/Array.h\"\nclass Actor { TArray<int> items; };\n";
    let actor_cpp = "#include \"Engine/Actor.h\"\nint actor_fn() { return 0; }\n";

    let ws = Ws::new(
        &[
            ("Core/Array.h", array_h),
            ("ThirdParty/skia.h", skia_h),
            ("ThirdParty/skia.cpp", skia_cpp),
            ("Engine/Actor.h", actor_h),
            ("Engine/Actor.cpp", actor_cpp),
        ],
        &["Core", "ThirdParty", "Engine"],
    );
    let idx = ws.index(&["ThirdParty/skia.cpp", "Engine/Actor.cpp"]);
    let q = Query::new(&idx, &DiskText);

    let actor_path = ws.path("Engine/Actor.h");
    let array_path = ws.path("Core/Array.h");
    let off = actor_h.find("TArray").unwrap() as u32;
    let defs = q.definition(&actor_path, actor_h, off);
    let hits: Vec<_> = defs.iter().map(|&id| (idx.db.file_path(id).to_string(), idx.db.symbol(id).kind)).collect();
    assert_eq!(hits, vec![(array_path, lightspeed::symbols::SymbolKind::Class)]);
}

#[test]
fn out_of_line_nested_class_pimpl_member_resolves() {
    let widget_h = "\
#pragma once
namespace app {
class Widget {
public:
    class Impl;
private:
    void render();
    Impl* m_impl;
};
}
";
    let widget_cpp = "\
#include \"widget.h\"
namespace app {
class Widget::Impl {
public:
    void render();
};

void Widget::Impl::render() {}

void Widget::render() {
    m_impl->render();
}
}
";
    let other_h = "\
#pragma once
namespace app {
class Other {
public:
    class Impl;
};
}
";
    let other_cpp = "\
#include \"other.h\"
namespace app {
class Other::Impl {
public:
    void render();
};
void Other::Impl::render() {}
}
";
    let ws = Ws::new(
        &[
            ("widget.h", widget_h),
            ("widget.cpp", widget_cpp),
            ("other.h", other_h),
            ("other.cpp", other_cpp),
        ],
        &[],
    );
    let idx = ws.index(&["widget.cpp", "other.cpp"]);
    let q = Query::new(&idx, &DiskText);

    // `m_impl->render()` inside `Widget::render()` must resolve to `app::Widget::Impl::render`
    // (its out-of-line definition in widget.cpp).
    let cpp_path = ws.path("widget.cpp");
    let call_off = widget_cpp.rfind("render()").unwrap() as u32;
    let defs = q.definition(&cpp_path, widget_cpp, call_off);
    let debug_defs: Vec<_> = defs
        .iter()
        .map(|&d| (idx.db.file_path(d), idx.db.symbol(d).name_offset, idx.db.qualified_name(d), idx.db.qualified_name(idx.hier.canonical(d))))
        .collect();
    assert_eq!(defs.len(), 1, "expected 1 definition for m_impl->render(), got {debug_defs:?}");
    assert_eq!(idx.db.qualified_name(idx.hier.canonical(defs[0])), "app::Widget::Impl::render");
    assert!(idx.db.symbol(defs[0]).flags.contains(lightspeed::symbols::SymbolFlags::DEFINITION));
    assert_eq!(idx.db.file_path(defs[0]), cpp_path);

    // `Impl` in `Impl* m_impl;` must resolve to `class Widget::Impl { ... }` in widget.cpp.
    let h_path = ws.path("widget.h");
    let field_ty_off = widget_h.find("Impl* m_impl").unwrap() as u32;
    let ty_defs = q.definition(&h_path, widget_h, field_ty_off);
    assert_eq!(ty_defs.len(), 1, "expected 1 definition for Impl*, got {:?}", names(&idx, &ty_defs));
    assert_eq!(idx.db.qualified_name(ty_defs[0]), "app::Widget::Impl");
    assert!(idx.db.symbol(ty_defs[0]).flags.contains(lightspeed::symbols::SymbolFlags::DEFINITION));
    assert_eq!(idx.db.file_path(ty_defs[0]), cpp_path);
}

#[test]
fn overloaded_method_declaration_resolves_to_exact_definition() {
    let scene_h = "\
#pragma once
struct NodeId { int v; };
struct Path { const char* s; };
struct Object {};
class Scene {
public:
    const Object* getItem(NodeId id) const;
    const Object* getItem(const Path& path) const;
};
";
    let scene_cpp = "\
#include \"scene.h\"
const Object* Scene::getItem(NodeId id) const {
    return nullptr;
}
const Object* Scene::getItem(const Path& path) const {
    return nullptr;
}
";
    let ws = Ws::new(&[("scene.h", scene_h), ("scene.cpp", scene_cpp)], &[]);
    let idx = ws.index(&["scene.cpp"]);
    let q = Query::new(&idx, &DiskText);

    let h_path = ws.path("scene.h");
    let cpp_path = ws.path("scene.cpp");

    let decl_id_off = scene_h.find("getItem(NodeId").unwrap() as u32;
    let def_id_off = scene_cpp.find("getItem(NodeId").unwrap() as u32;
    let defs_id = q.definition(&h_path, scene_h, decl_id_off);
    assert_eq!(defs_id.len(), 1, "expected only NodeId overload definition, got {}", defs_id.len());
    assert_eq!(idx.db.file_path(defs_id[0]), cpp_path);
    assert_eq!(idx.db.symbol(defs_id[0]).name_offset, def_id_off);

    let decl_path_off = scene_h.find("getItem(const Path&").unwrap() as u32;
    let def_path_off = scene_cpp.find("getItem(const Path&").unwrap() as u32;
    let defs_path = q.definition(&h_path, scene_h, decl_path_off);
    assert_eq!(defs_path.len(), 1, "expected only Path overload definition, got {}", defs_path.len());
    assert_eq!(idx.db.file_path(defs_path[0]), cpp_path);
    assert_eq!(idx.db.symbol(defs_path[0]).name_offset, def_path_off);
}

#[test]
fn overloaded_operators_goto_definition() {
    let math_h = "\
#pragma once
struct Vec2 {
    float x;
    float y;
    Vec2 operator+(const Vec2& rhs) const;
    Vec2 operator+(float scalar) const;
    float& operator[](int index);
    void operator()(int a);
    void operator()(const char* s);
};
bool operator==(const Vec2& a, const Vec2& b);
Vec2 operator*(float s, const Vec2& v);

struct SmartPtr {
    Vec2* ptr;
    Vec2* operator->() const;
};

struct Iter {
    int* p;
    int& operator*() const;
    Iter& operator++();
    Iter operator++(int);
};
";
    let math_cpp = "\
#include \"math.h\"
Vec2 Vec2::operator+(const Vec2& rhs) const { return {x + rhs.x, y + rhs.y}; }
Vec2 Vec2::operator+(float scalar) const { return {x + scalar, y + scalar}; }
float& Vec2::operator[](int index) { return index == 0 ? x : y; }
void Vec2::operator()(int a) {}
void Vec2::operator()(const char* s) {}
bool operator==(const Vec2& a, const Vec2& b) { return a.x == b.x && a.y == b.y; }
Vec2 operator*(float s, const Vec2& v) { return {s * v.x, s * v.y}; }
Vec2* SmartPtr::operator->() const { return ptr; }
int& Iter::operator*() const { return *p; }
Iter& Iter::operator++() { ++p; return *this; }
Iter Iter::operator++(int) { Iter tmp = *this; ++p; return tmp; }

void use(Vec2 a, Vec2 b, SmartPtr sp, Iter it) {
    Vec2 c = a + b;
    Vec2 d = a + 1.0f;
    bool eq = a == b;
    Vec2 sc = 2.0f * a;
    float v = a[0];
    a(42);
    a(\"hi\");
    float px = sp->x;
    int val = *it;
    ++it;
    it++;
    int prim = 1 + 2;
}
";
    let ws = Ws::new(&[("math.h", math_h), ("math.cpp", math_cpp)], &[]);
    let idx = ws.index(&["math.cpp"]);
    let q = Query::new(&idx, &DiskText);

    let h_path = ws.path("math.h");
    let cpp_path = ws.path("math.cpp");

    let check = |src: &str, file: &str, needle: &str, tok_in_needle: &str, expected_def_needle: &str| {
        let off = (src.find(needle).unwrap() + needle.find(tok_in_needle).unwrap()) as u32;
        let expected_off = math_cpp.find(expected_def_needle).unwrap() as u32;
        let defs = q.definition(file, src, off);
        assert_eq!(defs.len(), 1, "expected 1 def for {needle:?} ({tok_in_needle:?}), got {:?}", names(&idx, &defs));
        assert_eq!(idx.db.file_path(defs[0]), cpp_path);
        assert_eq!(
            idx.db.symbol(defs[0]).name_offset,
            expected_off,
            "wrong overload for {needle:?} ({tok_in_needle:?})"
        );
    };

    // Binary member operator overloads (Vec2 vs float)
    check(math_cpp, &cpp_path, "a + b;", "+", "operator+(const Vec2& rhs)");
    check(math_cpp, &cpp_path, "a + 1.0f;", "+", "operator+(float scalar)");

    // Free / non-member binary operators
    check(math_cpp, &cpp_path, "a == b;", "==", "operator==(const Vec2& a, const Vec2& b)");
    check(math_cpp, &cpp_path, "2.0f * a;", "*", "operator*(float s, const Vec2& v)");

    // Subscript operator (on `[` and on `]`)
    check(math_cpp, &cpp_path, "a[0];", "[", "operator[](int index)");
    check(math_cpp, &cpp_path, "a[0];", "]", "operator[](int index)");

    // Overloaded call operator
    check(math_cpp, &cpp_path, "a(42);", "(", "operator()(int a)");
    check(math_cpp, &cpp_path, "a(\"hi\");", "(", "operator()(const char* s)");

    // Arrow operator
    check(math_cpp, &cpp_path, "sp->x;", "->", "operator->() const");

    // Unary deref, prefix ++, postfix ++
    check(math_cpp, &cpp_path, "*it;", "*", "operator*() const");
    check(math_cpp, &cpp_path, "++it;", "++", "operator++()");
    check(math_cpp, &cpp_path, "it++;", "++", "operator++(int)");

    // Operator declaration in header -> out-of-line definition in cpp (on `operator` and on `+`)
    check(math_h, &h_path, "operator+(const Vec2& rhs)", "operator", "operator+(const Vec2& rhs)");
    check(math_h, &h_path, "operator+(const Vec2& rhs)", "+", "operator+(const Vec2& rhs)");

    // Built-in primitive operator returns nothing
    let prim_off = (math_cpp.find("1 + 2;").unwrap() + 2) as u32;
    assert!(q.definition(&cpp_path, math_cpp, prim_off).is_empty(), "primitive + should not resolve to class operator+");
}

