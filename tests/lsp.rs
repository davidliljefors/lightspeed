//! Protocol-level tests: drive the server with JSON-RPC messages.

mod common;

use std::io::{BufReader, Read, Write};
use std::process::{Command, Stdio};

use lightspeed::lsp::{Server, offset_to_position, path_to_uri, position_to_offset, read_frame, uri_to_path, write_frame};
use lightspeed::base::source::LineIndex;
use serde_json::{Value, json};

struct Client {
    server: Server,
    next: i64,
}

impl Client {
    fn new(root: &str) -> Self {
        Self::with_caps(root, json!({}))
    }

    fn with_caps(root: &str, capabilities: Value) -> Self {
        let mut c = Self { server: Server::new(None), next: 1 };
        let r = c.request("initialize", json!({"rootUri": path_to_uri(root), "capabilities": capabilities}));
        assert!(r["result"]["capabilities"]["definitionProvider"].as_bool().unwrap());
        c.notify("initialized", json!({}));
        c
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let mut out = Vec::new();
        self.server.handle(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}), &mut out);
        out.into_iter().find(|m| m["id"] == id).expect("response")
    }

    fn notify(&mut self, method: &str, params: Value) {
        let mut out = Vec::new();
        self.server.handle(json!({"jsonrpc": "2.0", "method": method, "params": params}), &mut out);
    }

    fn open(&mut self, path: &str, text: &str) {
        self.notify("textDocument/didOpen", json!({"textDocument": {"uri": path_to_uri(path), "languageId": "cpp", "version": 1, "text": text}}));
    }

    fn change(&mut self, path: &str, text: &str) {
        self.notify("textDocument/didChange", json!({"textDocument": {"uri": path_to_uri(path)}, "contentChanges": [{"text": text}]}));
    }
}

fn pos_of(text: &str, needle: &str, nth: usize) -> Value {
    let off = text.match_indices(needle).nth(nth).unwrap().0 as u32;
    let (line, character) = offset_to_position(text, &LineIndex::new(text), off);
    json!({"line": line, "character": character})
}

fn tmp() -> (tempfile::TempDir, String) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path().to_str().unwrap().replace('\\', "/");
    (d, r)
}

#[test]
fn uri_roundtrip_and_decoding() {
    let decoded = uri_to_path("file:///c%3A/dev/My%20Proj/a.cpp").unwrap();
    assert_eq!(decoded, if cfg!(windows) { "c:/dev/My Proj/a.cpp" } else { "/c:/dev/My Proj/a.cpp" });
    for p in ["C:/dev/lightspeed/src/a b.cpp", "C:/dev/ünï/x.h", "/usr/include/a#b.h"] {
        let back = uri_to_path(&path_to_uri(p)).unwrap();
        assert_eq!(back, p, "{p}");
    }
    assert!(uri_to_path("http://x").is_none());
}

#[test]
fn utf16_columns() {
    let t = "a😀b\nñx";
    let li = LineIndex::new(t);
    let b = t.find('b').unwrap() as u32;
    assert_eq!(offset_to_position(t, &li, b), (0, 3));
    assert_eq!(position_to_offset(t, &li, 0, 3), b);
    assert_eq!(position_to_offset(t, &li, 1, 1), t.find('x').unwrap() as u32);
    assert_eq!(position_to_offset(t, &li, 0, 99), t.find('\n').unwrap() as u32);
    assert_eq!(position_to_offset(t, &li, 9, 0), t.len() as u32);
}

#[test]
fn frames_roundtrip() {
    let mut buf = Vec::new();
    write_frame(&mut buf, &json!({"a": 1})).unwrap();
    write_frame(&mut buf, &json!({"b": "é"})).unwrap();
    let mut r = BufReader::new(&buf[..]);
    assert_eq!(serde_json::from_slice::<Value>(&read_frame(&mut r).unwrap().unwrap()).unwrap(), json!({"a": 1}));
    assert_eq!(serde_json::from_slice::<Value>(&read_frame(&mut r).unwrap().unwrap()).unwrap(), json!({"b": "é"}));
    assert!(read_frame(&mut r).unwrap().is_none());
}

#[test]
fn definition_references_and_live_edits() {
    let (_d, root) = tmp();
    let h = format!("{root}/shape.h");
    let a = format!("{root}/a.cpp");
    let htxt = "#pragma once\nstruct Shape { virtual float area(); };\n";
    let atxt = "#include \"shape.h\"\nfloat Shape::area() { return 1; }\nfloat use(Shape* s) { return s->area(); }\n";
    std::fs::write(&h, htxt).unwrap();
    std::fs::write(&a, atxt).unwrap();
    common::write_cdb(&root, true);

    let mut c = Client::new(&root);
    c.open(&a, atxt);

    // s->area() jumps to the out-of-line implementation.
    let r = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(atxt, "area", 1)}));
    let locs = r["result"].as_array().unwrap();
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0]["uri"], path_to_uri(&a));
    assert_eq!(locs[0]["range"]["start"]["line"], 1);

    let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(atxt, "area", 1), "context": {"includeDeclaration": true}}));
    assert_eq!(r["result"].as_array().unwrap().len(), 3);

    // An unsaved edit is visible to the very next request.
    let edited = atxt.replace("float use", "int newfn() { return 0; }\nfloat use");
    c.change(&a, &edited);
    let r = c.request("workspace/symbol", json!({"query": "newfn"}));
    assert_eq!(r["result"].as_array().unwrap().len(), 1);
    let r = c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let names: Vec<&str> = r["result"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"newfn") && names.contains(&"use"), "{names:?}");

    // Closing reverts to disk contents.
    c.notify("textDocument/didClose", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let r = c.request("workspace/symbol", json!({"query": "newfn"}));
    assert!(r["result"].as_array().unwrap().is_empty());
}

#[test]
fn incremental_changes_edit_the_buffer_in_place() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let atxt = "int one() { return 1; }\nint two() { return 2; }\n";
    std::fs::write(&a, atxt).unwrap();
    common::write_cdb(&root, true);
    let mut c = Client::new(&root);
    c.open(&a, atxt);

    // Two ranged changes in one message apply in order: rename `two`, then insert a new function.
    c.notify(
        "textDocument/didChange",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "contentChanges": [
            {"range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}}, "text": "three"},
            {"range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 0}}, "text": "int four() { return 4; }\n"},
        ]}),
    );
    let r = c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let mut names: Vec<&str> = r["result"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["four", "one", "three"]);

    // A full replacement still works after incremental ones.
    c.change(&a, "int only() {}\n");
    let r = c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    assert_eq!(r["result"].as_array().unwrap().len(), 1);
}

#[test]
fn find_text_over_rpc() {
    let (_d, root) = tmp();
    let h = format!("{root}/shape.h");
    let a = format!("{root}/a.cpp");
    let htxt = "#pragma once\nstruct Shape { virtual float area(); };\n";
    let atxt = "#include \"shape.h\"\nfloat Shape::area() { return 1; }\n// ünï shape\n";
    std::fs::write(&h, htxt).unwrap();
    std::fs::write(&a, atxt).unwrap();
    common::write_cdb(&root, true);
    let mut c = Client::new(&root);

    let r = c.request("lightspeed/findText", json!({"query": "area"}));
    let m = r["result"]["matches"].as_array().unwrap();
    assert_eq!(m.len(), 2, "{r}");
    // Sorted by path: a.cpp before shape.h.
    assert_eq!(m[0]["uri"], path_to_uri(&a));
    assert_eq!(m[0]["range"]["start"], json!({"line": 1, "character": 13}));
    assert_eq!(m[0]["preview"], "float Shape::area() { return 1; }");
    assert_eq!(m[1]["uri"], path_to_uri(&h));

    // Case-insensitive, whole word, regex; UTF-16 columns after a non-ASCII char.
    let r = c.request("lightspeed/findText", json!({"query": "SHAPE", "caseSensitive": false, "wholeWord": true}));
    assert_eq!(r["result"]["matches"].as_array().unwrap().len(), 4);
    let r = c.request("lightspeed/findText", json!({"query": "ünï (\\w+)", "regex": true}));
    assert_eq!(r["result"]["matches"][0]["range"]["end"]["character"], 12);
    let r = c.request("lightspeed/findText", json!({"query": "area", "maxResults": 1}));
    assert_eq!(r["result"]["matches"].as_array().unwrap().len(), 1);
    assert_eq!(r["result"]["truncated"], true);

    // Unsaved buffers are searched, not the disk.
    c.open(&a, atxt);
    c.change(&a, &atxt.replace("return 1", "return needle"));
    let r = c.request("lightspeed/findText", json!({"query": "needle"}));
    assert_eq!(r["result"]["matches"].as_array().unwrap().len(), 1);

    assert!(c.request("lightspeed/findText", json!({"query": "(", "regex": true}))["error"].is_object());
    assert!(c.request("lightspeed/findText", json!({"query": ""}))["result"]["matches"].as_array().unwrap().is_empty());
}

/// Ctrl-click on a function that is defined right where the cursor is has nowhere to go.
/// Answering with its own location makes editors start a find-references search instead.
#[test]
fn definition_on_the_definition_itself_returns_nothing() {
    let (_d, root) = tmp();
    let h = format!("{root}/example.h");
    let htxt = "#pragma once\nclass Example {\npublic:\n  static Example* create() { return new Example(); }\n  int count(int n) { int local = n; return local; }\n  void declared_only();\n};\nExample* make() { return Example::create(); }\n";
    std::fs::write(&h, htxt).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    std::fs::write(format!("{root}/a.cpp"), "#include \"example.h\"\n").unwrap();

    let mut c = Client::new(&root);
    c.open(&h, htxt);
    let mut def = |needle: &str, nth: usize| c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&h)}, "position": pos_of(htxt, needle, nth)}))["result"].clone();
    assert_eq!(def("create()", 0), json!([]), "inline definition");
    assert_eq!(def("local =", 0), json!([]), "local declaration");
    assert_eq!(def("declared_only", 0), json!([]), "declaration without an implementation");
    // From a use, it still jumps.
    assert_eq!(def("create()", 1).as_array().unwrap().len(), 1);
    assert_eq!(def("local;", 0).as_array().unwrap().len(), 1);
}

#[test]
fn references_certain_only_drops_unresolved_occurrences() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct A { int f(); };\nstruct B { int f(); };\ntemplate <class T> int g(T t) { return t.f(); }\nint h(A a) { return a.f(); }\n";
    std::fs::write(&a, txt).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let refs = |c: &mut Client| {
        let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(txt, "f()", 0), "context": {"includeDeclaration": true}}));
        r["result"].as_array().unwrap().len()
    };
    let strict = refs(&mut c);
    c.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": false}}}));
    let loose = refs(&mut c);
    assert_eq!((loose, strict), (3, 2), "declaration and a.f() stay; the call through T is dropped");
}

/// Real hits that `references.certainOnly` must keep. Lines ending in `//=` must be returned,
/// no other line may be. The cursor is on the first `f` in the text.
mod strict_recall {
    use super::*;
    use std::collections::BTreeSet;

    fn check(src: &str) {
        let (_d, root) = tmp();
        let a = format!("{root}/a.cpp");
        std::fs::write(&a, src).unwrap();
        write_cdb_for(&root, &["a.cpp"]);
        let mut c = Client::new(&root);
        c.open(&a, src);
        c.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": true}}}));
        let at = src.find("f(").unwrap();
        let (line, character) = offset_to_position(src, &LineIndex::new(src), at as u32);
        let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}}));
        let got: BTreeSet<usize> = r["result"].as_array().unwrap().iter().map(|l| l["range"]["start"]["line"].as_u64().unwrap() as usize).collect();
        let lines: Vec<&str> = src.lines().collect();
        let want: BTreeSet<usize> = (0..lines.len()).filter(|&i| lines[i].trim_end().ends_with("//=")).collect();
        let mut errors = Vec::new();
        errors.extend(want.difference(&got).map(|&i| format!("missing: {}", lines[i].trim())));
        errors.extend(got.difference(&want).map(|&i| format!("extra:   {}", lines[i].trim())));
        assert!(errors.is_empty(), "\n{}", errors.join("\n"));
    }

    #[test]
    fn local_declared_with_a_derived_pointer_type() {
        check(
            "struct Node { Node* f();  //=\n};\nstruct Viewport : Node { };\nstruct Tree { Tree* f(); };\nViewport* get_vp();\nvoid t() {\n  Viewport* vp = get_vp();\n  vp->f();  //=\n  Tree* tr = nullptr; tr->f();\n}\n",
        );
    }

    #[test]
    fn local_used_in_a_return_statement_first() {
        check(
            "struct Node { Node* f();  //=\n};\nstruct Tree { Tree* f(); };\nNode* get_n();\nNode* t(bool b) {\n  Node* vp = get_n();\n  if (b) {\n    return vp;\n  }\n  vp->f();  //=\n  return vp;\n}\n",
        );
    }

    #[test]
    fn members_of_an_anonymous_struct_variable() {
        check(
            "struct Node { void f();  //=\n};\nstruct Control : Node { };\nstruct Other { void f(); };\nstruct View {\n  struct { Control* popup = nullptr; Other* o; } gui;\n  void t() {\n    gui.popup->f();  //=\n    gui.o->f();\n  }\n};\n",
        );
    }

    #[test]
    fn append_on_a_templated_container_local() {
        check(
            "template <class T> struct Vec { bool f(T v); void g();  //=\n};\nstruct Map { void f(int); };\nenum Flag { FILL = 1 };\nvoid t(Vec<int>& a) {\n  Vec<int> flags;\n  flags.f(FILL);  //=\n  flags.f(2);  //=\n  Map m; m.f(1);\n}\n",
        );
    }

    #[test]
    fn call_chain_through_an_inherited_function() {
        check(
            "struct Vp { int f();  //=\n};\nstruct Other { int f(); };\nstruct Node { Vp* get_vp(); };\nstruct Item : Node {\n  void t() {\n    get_vp()->f();  //=\n  }\n};\nvoid u(Item* i) { i->get_vp()->f();  //=\n}\n",
        );
    }

    #[test]
    fn type_alias_used_as_a_qualifier() {
        check(
            "struct Server { static Server* f();  //=\n};\nstruct Other { static Other* f(); };\nusing SV = Server;\ntypedef Server SV2;\n#define SV3 Server\nvoid t() {\n  SV::f();  //=\n  SV2::f();  //=\n  SV3::f();  //=\n  Other::f();\n}\n",
        );
    }

    #[test]
    fn nested_struct_member_of_the_enclosing_class() {
        check(
            "struct Tex { bool f();  //=\n};\nstruct Other { bool f(); };\nstruct Box {\n  struct Cache { Tex* icon; Other* o; } cache;\n  void t() {\n    cache.icon->f();  //=\n    cache.o->f();\n  }\n};\n",
        );
    }

    #[test]
    fn members_reached_through_a_smart_pointer() {
        check(
            "template <class T> struct Ref { T* operator->() const; bool ok() const; };\nstruct Imp { bool f();  //=\n};\nstruct Other { bool f(); };\nstruct Params { Ref<Imp> imp; Other* o; };\nvoid t(Ref<Params> params, const Ref<Params>& cp) {\n  params->imp->f();  //=\n  cp->imp->f();  //=\n  params->o->f();\n}\n",
        );
    }

    #[test]
    fn const_reference_to_a_template_parameter() {
        check(
            "struct Elem { int f();  //=\n};\nstruct Other { int f(); };\ntemplate <class T> struct List { T* front() const; T& back(); };\nvoid t(const List<Elem>& l, List<Other>* o) {\n  l.front()->f();  //=\n  l.back().f();  //=\n  o->front()->f();\n}\n",
        );
    }
}

/// What "find references" of `Example::create` must and must not return in ordinary code.
/// Every body line ending in `//=` is an expected hit; any other line is an expected miss.
/// Bodies are checked once with `std` and once with `eastl` standing in for `NS`.
mod ref_precision {
    use super::*;
    use std::collections::BTreeSet;

    const STUBS: &str = r#"
namespace NS {
template<class T> struct vector {
  T* begin(); T* end(); T& back(); T& front(); T& operator[](int i); T& at(int i);
  void push_back(const T& v); T& emplace_back(); int size();
};
template<class A, class B> struct pair { A first; B second; };
template<class K, class V> struct map {
  struct iterator { pair<const K, V>& operator*(); pair<const K, V>* operator->(); iterator& operator++(); bool operator!=(const iterator& o); };
  iterator begin(); iterator end(); iterator find(const K& k); V& operator[](const K& k); V& at(const K& k);
};
template<class T> struct unique_ptr { T* operator->(); T& operator*(); T* get(); };
template<class T> struct shared_ptr { T* operator->(); T& operator*(); T* get(); };
template<class T> struct optional { T* operator->(); T& operator*(); T& value(); };
template<class T, class... A> unique_ptr<T> make_unique(A... a);
template<class T, class... A> shared_ptr<T> make_shared(A... a);
}
struct Other { static Other* create(); Other* self(); int create_count; };
"#;

    fn check(body: &str, cursor: &str) {
        let mut errors = Vec::new();
        for ns in ["std", "eastl"] {
            let src = format!("{}{}", STUBS.replace("NS", ns), body.replace("NS", ns));
            let (_d, root) = tmp();
            let a = format!("{root}/a.cpp");
            std::fs::write(&a, &src).unwrap();
            write_cdb_for(&root, &["a.cpp"]);
            let mut c = Client::new(&root);
            c.open(&a, &src);
            let at = src.find(cursor).unwrap() + cursor.find("create").unwrap();
            let (line, character) = offset_to_position(&src, &LineIndex::new(&src), at as u32);
            let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}}));
            let got: BTreeSet<usize> = r["result"].as_array().unwrap().iter().map(|l| l["range"]["start"]["line"].as_u64().unwrap() as usize).collect();
            let lines: Vec<&str> = src.lines().collect();
            let want: BTreeSet<usize> = (0..lines.len()).filter(|&i| lines[i].trim_end().ends_with("//=")).collect();
            for &i in want.difference(&got) {
                errors.push(format!("[{ns}] missing: {}", lines[i].trim()));
            }
            for &i in got.difference(&want) {
                errors.push(format!("[{ns}] extra:   {}", lines[i].trim()));
            }
        }
        assert!(errors.is_empty(), "\n{}", errors.join("\n"));
    }

    #[test]
    fn receivers_through_containers() {
        check(
            r#"
struct Example { static Example* create();  //=
  Example* self(); };
Example& get();
Other& other();
void t(NS::vector<Example> xs, NS::vector<Example*> ps, NS::vector<Other> os, NS::map<int, Example> m, NS::pair<int, Example> pr, Example* p, Example& r, const Example& cr) {
  Example::create();  //=
  Other::create();
  xs[0].create();  //=
  xs.back().create();  //=
  xs.at(1).create();  //=
  xs.emplace_back().create();  //=
  auto x = xs.back(); x.create();  //=
  auto& y = xs.front(); y.create();  //=
  auto it = xs.begin(); it->create();  //=
  ps[0]->create();  //=
  for (auto e : ps) e->create();  //=
  for (auto& e : xs) e.create();  //=
  for (const auto& e : xs) e.create();  //=
  for (auto& o : os) o.create();
  os[0].create();
  m[1].create();  //=
  m.at(1).create();  //=
  m.find(1)->second.create();  //=
  auto f = m.find(1); f->second.create();  //=
  pr.second.create();  //=
  p->create();  //=
  r.create();  //=
  cr.create();  //=
  get().create();  //=
  other().create();
  p->self()->create();  //=
  auto z = os.back(); z.create();
  auto q = Example::create(); q->create();  //=
}
"#,
            "Example* create(",
        );
    }

    #[test]
    fn structured_bindings_and_lambdas() {
        check(
            r#"
struct Example { static Example* create();  //=
};
void t(NS::map<int, Example> m, NS::map<int, Other> mo, NS::vector<Example> xs, NS::pair<int, Example> pr) {
  for (auto& [k, v] : m) v.create();  //=
  for (const auto& [k, v] : m) v.create();  //=
  for (auto& [k, v] : mo) v.create();
  auto [a, b] = pr; b.create();  //=
  auto& [c, d] = pr; d.create();  //=
  auto cb = [](Example& e) { e.create(); };  //=
  auto cb2 = [&](int i) { xs[i].create(); };  //=
  auto cb3 = [&]() { for (auto& [k, v] : m) v.create(); };  //=
  if (auto it = m.find(2); it != m.end()) it->second.create();  //=
  if (auto* e = &xs[0]) e->create();  //=
}
"#,
            "Example* create(",
        );
    }

    #[test]
    fn smart_pointers_and_factories() {
        check(
            r#"
struct Example { static Example* create();  //=
  static NS::unique_ptr<Example> make(); };
void t(NS::unique_ptr<Example> up, NS::shared_ptr<Example> sp, NS::optional<Example> op, NS::unique_ptr<Other> uo) {
  up->create();  //=
  sp->create();  //=
  op->create();  //=
  op.value().create();  //=
  (*up).create();  //=
  up.get()->create();  //=
  uo->create();
  auto mu = NS::make_unique<Example>(); mu->create();  //=
  auto ms = NS::make_shared<Example>(); ms->create();  //=
  auto mo = NS::make_unique<Other>(); mo->create();
  Example::make()->create();  //=
  auto f = Example::make(); f->create();  //=
}
"#,
            "Example* create(",
        );
    }

    #[test]
    fn overloads_by_arguments() {
        check(
            r#"
struct Example { static Example* create(int n);  //=
  static Example* create(const char* s);
  static Example* create(); };
void t(int n, const char* s, long l) {
  Example::create(1);  //=
  Example::create(n);  //=
  Example::create(n + 1);  //=
  Example::create(l);  //=
  Example::create("x");
  Example::create(s);
  Example::create();
}
"#,
            "create(int",
        );
    }

    /// Overloads differing only in pointer-ness are told apart.
    #[test]
    fn overloads_by_pointer_ness() {
        check(
            r#"
struct Example { static Example* create(int n);  //=
  static Example* create(int* p); };
void t(int n, int* p) {
  Example::create(n);  //=
  Example::create(5);  //=
  Example::create(p);
  Example::create(&n);
}
"#,
            "Example* create(",
        );
    }

    /// Arguments fit a parameter through implicit conversions (converting constructor,
    /// conversion operator).
    #[test]
    fn overloads_by_implicit_conversion() {
        check(
            r#"
struct Name { Name(const char* s); };
struct Meters { operator int() const; };
struct Example { static Example* create(Name n);  //=
  static Example* create(int n); };
void t(Meters m, Name nm) {
  Example::create("x");  //=
  Example::create(nm);  //=
  Example::create(m);
  Example::create(3);
}
"#,
            "Example* create(",
        );
    }

    #[test]
    fn scopes_inheritance_and_aliases() {
        check(
            r#"
namespace a { struct Example { static Example* create();  //=
  void run() { create(); }  //=
  void run2() { Example::create(); }  //=
  void run3() { this->create(); }  //=
}; }
namespace b { struct Example { static Example* create(); void run() { create(); } }; void f(Example e) { e.create(); } }
namespace a { void f(Example e) { e.create(); }  //=
}
struct Derived : a::Example { void go() { create(); }  //=
};
struct Unrelated { void create(); void go() { create(); } };
using Alias = a::Example;
typedef a::Example Typedef;
namespace c { using a::Example; void f() { Example::create(); } }  //=
void t(Derived d, Alias al, Typedef td, b::Example be, Unrelated u) {
  a::Example::create();  //=
  b::Example::create();
  Derived::create();  //=
  d.create();  //=
  Alias::create();  //=
  al.create();  //=
  Typedef::create();  //=
  td.create();  //=
  be.create();
  u.create();
  a::Example e; e.create();  //=
  b::Example f; f.create();
  Other::create();
}
"#,
            "Example* create(",
        );
    }
}

/// Like `common::write_cdb`, but lists every given translation unit.
fn write_cdb_for(root: &str, files: &[&str]) {
    let cdb: Vec<Value> = files.iter().map(|f| json!({"directory": root, "file": f, "arguments": ["clang++", "-c", f, "-I", root]})).collect();
    std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();
}

#[test]
fn includes_are_document_links() {
    let (_d, root) = tmp();
    let (q, s) = (format!("{root}/q.h"), format!("{root}/sys.h"));
    std::fs::write(&q, "#pragma once\n").unwrap();
    std::fs::write(&s, "#pragma once\n").unwrap();
    let a = format!("{root}/a.cpp");
    let txt = "#include \"q.h\"\n  #  include <sys.h>\n#include \"missing.h\"\n#define H \"q.h\"\n#include H\n#if 0\n#include \"q.h\"\n#endif\nint x;\n";
    std::fs::write(&a, txt).unwrap();
    common::write_cdb(&root, true);

    let mut c = Client::new(&root);
    c.open(&a, txt);
    let r = c.request("textDocument/documentLink", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let links = r["result"].as_array().unwrap();
    assert_eq!(links.len(), 2, "{r}");
    let span = |l: &Value| {
        let (line, s, e) = (l["range"]["start"]["line"].as_u64().unwrap() as usize, l["range"]["start"]["character"].as_u64().unwrap() as usize, l["range"]["end"]["character"].as_u64().unwrap() as usize);
        txt.lines().nth(line).unwrap()[s..e].to_owned()
    };
    assert_eq!((span(&links[0]), links[0]["target"].clone()), ("q.h".to_owned(), json!(path_to_uri(&q))));
    assert_eq!((span(&links[1]), links[1]["target"].clone()), ("sys.h".to_owned(), json!(path_to_uri(&s))));

    // Edits shift the links with the buffer.
    let edited = format!("// new\n{txt}");
    c.change(&a, &edited);
    let r = c.request("textDocument/documentLink", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    assert_eq!(r["result"][0]["range"]["start"]["line"], 1, "{r}");
}

#[test]
fn type_hierarchy_and_inheritance_graph_over_rpc() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct A {};\nstruct B : A {};\nstruct C : B {};\nstruct D : B {};\nstruct Other {};\nB* make();\n";
    std::fs::write(&a, txt).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let at = json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(txt, "B* make", 0)});

    let r = c.request("textDocument/prepareTypeHierarchy", at.clone());
    let item = r["result"][0].clone();
    assert_eq!(item["name"], "B");
    let names = |v: &Value| -> Vec<String> { let mut n: Vec<String> = v["result"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_owned()).collect(); n.sort(); n };
    assert_eq!(names(&c.request("typeHierarchy/supertypes", json!({"item": item}))), ["A"]);
    assert_eq!(names(&c.request("typeHierarchy/subtypes", json!({"item": item}))), ["C", "D"]);

    let g = c.request("lightspeed/inheritanceGraph", at)["result"].clone();
    assert_eq!(g["nodes"].as_array().unwrap().len(), 4);
    assert_eq!(g["edges"].as_array().unwrap().len(), 3);
    assert_eq!(g["truncated"], false);
    let g = c.request("lightspeed/inheritanceGraph", json!({"typeName": "B", "maxNodes": 2}))["result"].clone();
    assert_eq!(g["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(g["truncated"], true);

    // Cursor on a declaration, in a namespace, with `public` bases and a template base.
    let t2 = "namespace n {\ntemplate<class T> struct Base { virtual void f(); };\nclass Mid : public Base<int> {};\nclass Leaf final : public Mid {};\n}\n";
    let b = format!("{root}/b.cpp");
    std::fs::write(&b, t2).unwrap();
    c.open(&b, t2);
    for (needle, want) in [("Mid :", "Mid"), ("Leaf final", "Leaf"), ("Base {", "Base"), ("Base<int>", "Base")] {
        let r = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&b)}, "position": pos_of(t2, needle, 0)}));
        assert_eq!(r["result"][0]["name"], want, "{needle}: {r}");
    }
    let r = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&b)}, "position": pos_of(t2, "Mid :", 0)}));
    let item = r["result"][0].clone();
    assert_eq!(names(&c.request("typeHierarchy/supertypes", json!({"item": item}))), ["Base"]);
    assert_eq!(names(&c.request("typeHierarchy/subtypes", json!({"item": item}))), ["Leaf"]);

    // Classes typed into an open buffer are visible to the very next request.
    let t3 = format!("{t2}struct Typed : n::Mid {{}};\nstruct Typed2 : Typed {{}};\n");
    c.change(&b, &t3);
    let pos = |needle: &str| json!({"textDocument": {"uri": path_to_uri(&b)}, "position": pos_of(&t3, needle, 0)});
    let r = c.request("textDocument/prepareTypeHierarchy", pos("Typed :"));
    assert_eq!(r["result"][0]["name"], "Typed", "{r}");
    let item = r["result"][0].clone();
    assert_eq!(names(&c.request("typeHierarchy/supertypes", json!({"item": item}))), ["Mid"]);
    assert_eq!(names(&c.request("typeHierarchy/subtypes", json!({"item": item}))), ["Typed2"]);

    // Typing a new class character by character in a file that includes a header
    // (and in a header no translation unit includes).
    let hh = format!("{root}/h.h");
    let h_txt = "#pragma once\nstruct HBase { virtual void f(); };\n";
    let m = format!("{root}/m.cpp");
    let m_txt = "#include \"h.h\"\nstruct Existing : HBase {};\n";
    std::fs::write(&hh, h_txt).unwrap();
    std::fs::write(&m, m_txt).unwrap();
    c.open(&m, m_txt);
    let orphan = format!("{root}/orphan.h");
    std::fs::write(&orphan, "").unwrap();
    c.open(&orphan, "");
    let mut buf = m_txt.to_owned();
    let mut obuf = String::new();
    let otyped = "struct Orph {};\n";
    let typed = "struct Fresh : public HBase {};\n";
    for (ch, och) in typed.chars().zip(otyped.chars().chain(std::iter::repeat('\n'))) {
        buf.push(ch);
        obuf.push(och);
        c.change(&m, &buf);
        c.change(&orphan, &obuf);
        let r = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&m)}, "position": pos_of(&buf, "HBase", 0)}));
        assert!(r["result"].is_array() || r["result"].is_null(), "{r}");
    }
    let r = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&m)}, "position": pos_of(&buf, "Fresh", 0)}));
    assert_eq!(r["result"][0]["name"], "Fresh", "{r}");
    let item = r["result"][0].clone();
    assert_eq!(names(&c.request("typeHierarchy/supertypes", json!({"item": item}))), ["HBase"]);
    let hb = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&m)}, "position": pos_of(&buf, "HBase", 0)}));
    let subs = names(&c.request("typeHierarchy/subtypes", json!({"item": hb["result"][0]})));
    assert_eq!(subs, ["Existing", "Fresh"]);
    let r = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&orphan)}, "position": pos_of(&obuf, "Orph", 0)}));
    assert_eq!(r["result"][0]["name"], "Orph", "orphan header: {r}");

    // An edit between prepare and the follow-up request renumbers symbols; the item still resolves.
    let hb_item = hb["result"][0].clone();
    let shifted = format!("struct Inserted {{}};\nstruct Inserted2 : HBase {{}};\n{buf}");
    c.change(&m, &shifted);
    let subs = names(&c.request("typeHierarchy/subtypes", json!({"item": hb_item})));
    assert!(subs.contains(&"Inserted2".to_owned()) && subs.contains(&"Fresh".to_owned()), "{subs:?}");
}

#[test]
fn declaration_implementation_and_type_definition_over_rpc() {
    let (_d, root) = tmp();
    let h = "#pragma once\nstruct Shape { virtual void draw() = 0; void name(); };\nstruct Circle : Shape { void draw() override; };\nstruct Sq : Shape { void draw() override; };\n";
    let a = "#include \"h.h\"\nvoid Circle::draw() {}\nvoid Shape::name() {}\nShape g;\nvoid use(Shape* s, Circle& c) {\n  s->draw();\n  c.name();\n  auto loc = c;\n  loc.draw();\n  g.name();\n}\n";
    let (hp, ap) = (format!("{root}/h.h"), format!("{root}/a.cpp"));
    std::fs::write(&hp, h).unwrap();
    std::fs::write(&ap, a).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&ap, a);
    let at = |needle: &str, nth: usize, delta: usize| {
        let mut p = pos_of(a, needle, nth);
        p["character"] = json!(p["character"].as_u64().unwrap() + delta as u64);
        json!({"textDocument": {"uri": path_to_uri(&ap)}, "position": p})
    };
    let places = |r: Value| -> Vec<String> {
        let mut v: Vec<String> = r["result"].as_array().unwrap().iter().map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"])).collect();
        v.sort();
        v
    };

    // Overrides of a pure virtual called through the base: Circle's body and Sq's declaration.
    assert_eq!(places(c.request("textDocument/implementation", at("draw();", 0, 0))), ["a.cpp:1", "h.h:3"]);
    // Classes: the derived ones.
    assert_eq!(places(c.request("textDocument/implementation", at("Shape* s", 0, 0))), ["h.h:2", "h.h:3"]);
    // A non-virtual function: its body.
    assert_eq!(places(c.request("textDocument/implementation", at("name();", 0, 0))), ["a.cpp:2"]);

    // Declaration: from a use and from the out-of-line definition, the in-class one.
    assert_eq!(places(c.request("textDocument/declaration", at("name();", 0, 0))), ["h.h:1"]);
    assert_eq!(places(c.request("textDocument/declaration", at("Circle::draw", 0, 8))), ["h.h:2"]);
    // Definition still prefers the body.
    assert_eq!(places(c.request("textDocument/definition", at("name();", 0, 0))), ["a.cpp:2"]);

    // Type definition of a global, a parameter, an `auto` local, and a member call's receiver.
    assert_eq!(places(c.request("textDocument/typeDefinition", at("g;", 0, 0))), ["h.h:1"]);
    assert_eq!(places(c.request("textDocument/typeDefinition", at("c.name", 0, 0))), ["h.h:2"]);
    assert_eq!(places(c.request("textDocument/typeDefinition", at("loc.draw", 0, 0))), ["h.h:2"]);
    assert_eq!(places(c.request("textDocument/typeDefinition", at("Circle& c", 0, 0))), ["h.h:2"]);
}

/// Decodes `semanticTokens` data into `(line, col, len, type name, modifier bits)`.
fn decode_tokens(r: &Value) -> Vec<(u32, u32, u32, String, u32)> {
    let legend = ["namespace", "class", "struct", "enum", "enumMember", "function", "method", "property", "macro", "type", "variable", "parameter", "typeParameter", "string"];
    let d: Vec<u32> = r["result"]["data"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u32).collect();
    let (mut line, mut col) = (0, 0);
    d.chunks(5)
        .map(|c| {
            line += c[0];
            col = if c[0] == 0 { col + c[1] } else { c[1] };
            (line, col, c[2], legend[c[3] as usize].to_owned(), c[4])
        })
        .collect()
}

#[test]
fn semantic_tokens_over_rpc() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "#define LIMIT 4\nnamespace N { struct S { static int count; virtual void run() = 0; int v; }; enum E { One }; }\nint f(N::S& s) {\n  /* é */ int x = LIMIT + N::One;\n  s.run(); s.v = f(s); return N::S::count;\n}\nint g(int v) { int run = v; return run; }\n";
    std::fs::write(&a, txt).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    let caps = c.request("initialize", json!({"rootUri": path_to_uri(&root), "capabilities": {}}));
    assert_eq!(caps["result"]["capabilities"]["semanticTokensProvider"]["legend"]["tokenTypes"][5], "function");
    c.open(&a, txt);
    let doc = json!({"uri": path_to_uri(&a)});
    let all = decode_tokens(&c.request("textDocument/semanticTokens/full", json!({"textDocument": doc})));
    let find = |line: u32, col: u32| all.iter().find(|t| t.0 == line && t.1 == col).unwrap_or_else(|| panic!("no token at {line}:{col}: {all:?}"));
    assert_eq!(find(1, 10).3, "namespace");
    assert_eq!(find(1, 21).3, "class"); // structs share the class colour
    assert_eq!((find(1, 36).3.as_str(), find(1, 36).4), ("variable", 1 | 8)); // static data member `count`, declared here
    assert_eq!((find(1, 56).3.as_str(), find(1, 56).4), ("method", 4 | 8)); // pure virtual run, declared here
    assert_eq!(find(3, 18).3, "macro"); // after the multi-byte comment, still the right UTF-16 column
    assert_eq!(find(3, 29).3, "enumMember");
    assert_eq!(find(4, 4).3, "method");
    assert_eq!(find(4, 13).3, "property");
    assert_eq!(find(4, 17).3, "function");
    // Locals and parameters win over same-named members.
    assert_eq!(find(2, 12).3, "parameter");
    // Only the declaration carries the `declaration` bit; uses do not. Unused `x` also gets `unused` (16).
    assert_eq!((find(2, 12).4, find(4, 2).4), (8, 0));
    assert_eq!((find(3, 14).4, find(6, 19).4, find(6, 35).4), (8 | 16, 8, 0));
    assert_eq!((find(4, 4).4, find(4, 17).4), (4, 0), "uses of members: run is pure virtual, f is a use");
    assert_eq!(find(3, 14).3, "variable");
    assert_eq!(find(4, 2).3, "parameter");
    assert_eq!(find(6, 10).3, "parameter");
    assert_eq!(find(6, 19).3, "variable");
    assert_eq!(find(6, 25).3, "parameter");
    assert_eq!(find(6, 35).3, "variable");
    assert!(all.windows(2).all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)), "tokens must be ordered");

    let part = decode_tokens(&c.request("textDocument/semanticTokens/range", json!({"textDocument": doc, "range": {"start": {"line": 4, "character": 0}, "end": {"line": 5, "character": 0}}})));
    assert!(!part.is_empty() && part.iter().all(|t| t.0 == 4), "{part:?}");
}

#[test]
fn semantic_tokens_template_parameters_shadow_same_named_types() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct T {};\ntemplate <typename T, int N> struct Box { T items[N]; };\ntemplate <class T> T first(T a) { T x = a; return x; }\nT global;\n";
    std::fs::write(&a, txt).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let all = decode_tokens(&c.request("textDocument/semanticTokens/full", json!({"textDocument": {"uri": path_to_uri(&a)}})));
    let ty = |line: u32, col: u32| all.iter().find(|t| t.0 == line && t.1 == col).unwrap_or_else(|| panic!("no token at {line}:{col}: {all:?}")).3.clone();
    assert_eq!(ty(0, 7), "class");
    assert_eq!(all.iter().find(|t| (t.0, t.1) == (1, 19)).unwrap().4, 8, "template parameter declaration");
    assert_eq!(all.iter().find(|t| (t.0, t.1) == (1, 42)).unwrap().4, 0, "template parameter use");
    for (l, c) in [(1, 19), (1, 26), (1, 42), (1, 50), (2, 16), (2, 19), (2, 27), (2, 34)] {
        assert_eq!(ty(l, c), "typeParameter", "{l}:{c}");
    }
    assert_eq!(ty(2, 36), "variable");
    assert_eq!(ty(3, 0), "class", "outside the template the global type is meant");
}

#[test]
fn semantic_tokens_delta_applies_to_previous_result() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct S { int v; };\nint f(S& s) { return s.v; }\nint g(S& t) { return t.v; }\n";
    std::fs::write(&a, txt).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let doc = json!({"uri": path_to_uri(&a)});
    let ints = |v: &Value| -> Vec<u64> { v.as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect() };
    let full = c.request("textDocument/semanticTokens/full", json!({"textDocument": doc}))["result"].clone();
    let mut data = ints(&full["data"]);
    let mut prev = full["resultId"].as_str().unwrap().to_owned();

    // Unchanged: no edits.
    let r = c.request("textDocument/semanticTokens/full/delta", json!({"textDocument": doc, "previousResultId": prev}))["result"].clone();
    assert_eq!(r["edits"].as_array().map(Vec::len), Some(0), "{r}");
    prev = r["resultId"].as_str().unwrap().to_owned();

    // Rename a parameter and its use, and add a line: the splice reproduces the new full data.
    let edited = "struct S { int v; };\nint f(S& s) { return s.v; }\nint g(S& tt) { return tt.v; }\nint h(int q) { return q; }\n";
    c.change(&a, edited);
    c.server.apply_pending();
    let r = c.request("textDocument/semanticTokens/full/delta", json!({"textDocument": doc, "previousResultId": prev}))["result"].clone();
    for e in r["edits"].as_array().unwrap() {
        let (start, del) = (e["start"].as_u64().unwrap() as usize, e["deleteCount"].as_u64().unwrap() as usize);
        data.splice(start..start + del, ints(&e["data"]));
    }
    let fresh = c.request("textDocument/semanticTokens/full", json!({"textDocument": doc}))["result"]["data"].clone();
    assert_eq!(data, ints(&fresh));

    // A stale or unknown id falls back to the full data.
    let r = c.request("textDocument/semanticTokens/full/delta", json!({"textDocument": doc, "previousResultId": "nope"}))["result"].clone();
    assert_eq!(ints(&r["data"]), ints(&fresh));
}

#[test]
fn apply_pending_reports_whether_anything_changed() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, "int a;\n").unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, "int a;\n");
    c.server.apply_pending();
    assert!(!c.server.apply_pending(), "nothing pending");
    c.change(&a, "int a; int b;\n");
    assert!(c.server.apply_pending());
    assert!(!c.server.apply_pending());
}

#[test]
fn completion_over_rpc_and_unknown_method() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct Engine { int power; void start(); };\nvoid f(Engine e) { e.\n}\n";
    std::fs::write(&a, txt).unwrap();
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let off = txt.find("e.\n").unwrap() + 2;
    let (line, character) = offset_to_position(txt, &LineIndex::new(txt), off as u32);
    let r = c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}));
    let mut labels: Vec<&str> = r["result"]["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    labels.sort();
    assert_eq!(labels, ["power", "start"]);

    let r = c.request("textDocument/notAThing", json!({}));
    assert_eq!(r["error"]["code"], -32601);
}

#[test]
fn requests_before_initialize_fail_cleanly_and_garbage_params_do_not_panic() {
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "textDocument/definition", "params": {}}), &mut out);
    assert_eq!(out[0]["error"]["code"], -32002);
    out.clear();
    s.handle(json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": null}), &mut out);
    for m in ["textDocument/definition", "textDocument/references", "textDocument/completion", "textDocument/documentSymbol", "workspace/symbol"] {
        out.clear();
        s.handle(json!({"jsonrpc": "2.0", "id": 3, "method": m, "params": {"textDocument": {"uri": "file:///nope/x.cpp"}, "position": {"line": 5, "character": 5}, "query": 7}}), &mut out);
        assert!(out[0]["result"].is_null(), "{m}");
    }
}

#[test]
fn requests_after_shutdown_return_invalid_request() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, "int x = 1;\n").unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, "int x = 1;\n");
    assert!(c.request("shutdown", Value::Null)["error"].is_null());
    let r = c.request("textDocument/hover", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": 0, "character": 4}}));
    assert_eq!(r["error"]["code"], -32600, "{r}");
    for m in ["initialize", "shutdown"] {
        let r = c.request(m, json!({"capabilities": {}}));
        assert_eq!(r["error"]["code"], -32600, "{m}: {r}");
    }
    c.notify("exit", Value::Null);
    assert_eq!(c.server.exit_code, Some(0));
}

/// A real server process with a private cache, talking over stdio.
struct Proc {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<Value>,
    uri: String,
    _cache: tempfile::TempDir,
}

impl Proc {
    fn start(root: &str, file: &str) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .arg("lsp")
            .env("LOCALAPPDATA", cache.path())
            .env("XDG_CACHE_HOME", cache.path())
            .env("LIGHTSPEED_CACHE_DIR", cache.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(Some(buf)) = read_frame(&mut stdout) {
                let v: Value = serde_json::from_slice(&buf).unwrap();
                if v.get("id").is_some() && v.get("method").is_none() && tx.send(v).is_err() {
                    return;
                }
            }
        });
        let mut p = Self { child, stdin, rx, uri: path_to_uri(file), _cache: cache };
        p.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(root)}}));
        p.next();
        p
    }

    fn send(&mut self, v: Value) {
        write_frame(&mut self.stdin, &v).unwrap();
        self.stdin.flush().unwrap();
    }

    fn next(&mut self) -> Value {
        self.rx.recv_timeout(std::time::Duration::from_secs(60)).expect("server response")
    }

    fn hover(&mut self, id: i64) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "textDocument/hover", "params": {"textDocument": {"uri": self.uri}, "position": {"line": 0, "character": 5}}}));
        self.next()
    }

    fn cancel(&mut self, id: i64) {
        self.send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}}));
    }

    /// Hovers until the background index has landed.
    fn ready(&mut self) {
        for n in 0..400 {
            let r = self.hover(100 + n);
            if r["result"].to_string().contains("foo") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("index never became ready");
    }

    fn finish(mut self) {
        self.send(json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown"}));
        self.next();
        self.send(json!({"jsonrpc": "2.0", "method": "exit"}));
        let t = std::time::Instant::now();
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                assert!(s.success());
                return;
            }
            assert!(t.elapsed() < std::time::Duration::from_secs(30), "server did not exit");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

fn foo_project() -> (tempfile::TempDir, Proc) {
    let (d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, "int foo() { return 1; }\n").unwrap();
    common::write_cdb(&root, false);
    let mut p = Proc::start(&root, &a);
    p.ready();
    (d, p)
}

#[test]
fn late_cancel_does_not_poison_reused_id() {
    let (_d, mut p) = foo_project();
    assert!(p.hover(77)["result"].to_string().contains("foo"));
    p.cancel(77);
    let r = p.hover(77);
    assert!(r["error"].is_null() && r["result"].to_string().contains("foo"), "{r}");
    p.finish();
}

#[test]
fn late_cancel_after_many_requests_and_duplicate_cancels_are_harmless() {
    let (_d, mut p) = foo_project();
    assert!(p.hover(77)["result"].to_string().contains("foo"));
    for n in 0..300 {
        assert!(p.hover(1000 + n)["error"].is_null());
    }
    p.cancel(77);
    p.cancel(77);
    let r = p.hover(77);
    assert!(r["error"].is_null(), "{r}");
    // A cancel that precedes its request still applies, once, however often it is repeated.
    p.cancel(5);
    p.cancel(5);
    assert_eq!(p.hover(5)["error"]["code"], -32800);
    p.cancel(5);
    let r = p.hover(5);
    assert!(r["error"].is_null(), "{r}");
    p.finish();
}

/// Real-world checks against a Godot checkout at `C:/dev/godot` (with a
/// `compile_commands.json`). Opt in with
/// `cargo test --release --test lsp godot -- --ignored --nocapture`.
mod godot {
    use super::*;

    const ROOT: &str = "C:/dev/godot";

    fn open() -> (Client, String, String) {
        let cdb = format!("{ROOT}/compile_commands.json");
        assert!(std::path::Path::new(&cdb).is_file(), "{cdb} not found");
        let mut c = Client { server: Server::new(Some(cdb.into())), next: 1 };
        c.request("initialize", json!({"rootUri": path_to_uri(ROOT), "capabilities": {}}));
        c.server.apply_pending();
        let file = format!("{ROOT}/core/object/ref_counted.cpp");
        let text = std::fs::read_to_string(&file).unwrap();
        c.open(&file, &text);
        (c, file, text)
    }

    fn definition(c: &mut Client, file: &str, text: &str, off: usize) -> Value {
        let (line, character) = offset_to_position(text, &LineIndex::new(text), off as u32);
        c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(file)}, "position": {"line": line, "character": character}}))
    }

    #[test]
    #[ignore = "needs a Godot checkout"]
    fn godot_definitions_resolve_across_headers() {
        let (mut c, file, text) = open();
        let at = text.find("ClassDB::bind_method").unwrap();
        let r = definition(&mut c, &file, &text, at);
        assert!(r["result"][0]["uri"].as_str().unwrap().ends_with("class_db.h"), "{r}");

        // The base class resolves into another header.
        let hdr = format!("{ROOT}/core/object/ref_counted.h");
        let htext = std::fs::read_to_string(&hdr).unwrap();
        c.open(&hdr, &htext);
        let at = htext.find("class RefCounted : public Object").unwrap() + "class RefCounted : public ".len();
        let r = definition(&mut c, &hdr, &htext, at);
        assert!(r["result"].as_array().unwrap().iter().any(|l| l["uri"].as_str().unwrap().ends_with("object.h")), "{r}");

        // And after an edit through the incremental path.
        let edited = format!("{text}\nint appended_symbol;\n");
        c.change(&file, &edited);
        let r = definition(&mut c, &file, &edited, edited.find("ClassDB::bind_method").unwrap());
        assert!(r["result"][0]["uri"].as_str().unwrap().ends_with("class_db.h"), "{r}");
    }

    #[test]
    #[ignore = "needs a Godot checkout and --release"]
    fn godot_references_latency() {
        let (mut c, file, text) = open();
        for needle in ["ClassDB::bind_method", "RefCounted::reference", "RefCounted::unreference", "RefCounted::get_reference_count", "RefCounted::RefCounted", "init_ref"] {
            let at = text.find(needle).unwrap() + needle.find("::").map_or(0, |i| i + 2);
            let (line, character) = offset_to_position(&text, &LineIndex::new(&text), at as u32);
            let t0 = std::time::Instant::now();
            let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&file)}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}}));
            eprintln!("references {needle}: {} locations in {:?}", r["result"].as_array().map_or(0, Vec::len), t0.elapsed());
        }
    }

    /// Compares find-references with and without `references.certainOnly` on a spread of
    /// Godot symbols. Prints counts and a sample of the occurrences strict mode drops.
    #[test]
    #[ignore = "needs a Godot checkout and --release"]
    fn godot_references_certain_only_diff() {
        let (mut c, _, _) = open();
        let symbols = [
            ("scene/main/node.h", "void add_child(", "add_child"),
            ("scene/main/node.h", "Node *get_parent() const", "get_parent"),
            ("scene/main/node.h", "Node *get_child(int", "get_child"),
            ("scene/main/node.h", "void queue_free()", "queue_free"),
            ("core/templates/vector.h", "bool push_back(T", "push_back"),
            ("core/templates/vector.h", "bool append(T", "append"),
            ("core/templates/vector.h", "void clear()", "clear"),
            ("core/string/ustring.h", "int length() const", "length"),
            ("core/string/ustring.h", "bool is_empty() const", "is_empty"),
            ("core/variant/variant.h", "Type get_type() const", "get_type"),
            ("core/variant/variant.h", "void clear()", "clear"),
            ("core/object/ref_counted.h", "bool reference()", "reference"),
            ("core/object/ref_counted.h", "bool init_ref()", "init_ref"),
        ];
        let line_of = |loc: &Value| {
            let path = uri_to_path(loc["uri"].as_str().unwrap()).unwrap();
            let line = loc["range"]["start"]["line"].as_u64().unwrap() as usize;
            let text = std::fs::read_to_string(&path).unwrap_or_default().lines().nth(line).unwrap_or("").trim().to_string();
            (format!("{}:{}", path.trim_start_matches(&format!("{ROOT}/")), line + 1), text)
        };
        for (file, needle, name) in symbols {
            let path = format!("{ROOT}/{file}");
            let text = std::fs::read_to_string(&path).unwrap();
            c.open(&path, &text);
            let at = text.find(needle).unwrap_or_else(|| panic!("{needle} not in {file}")) + needle.find(name).unwrap();
            let (line, character) = offset_to_position(&text, &LineIndex::new(&text), at as u32);
            let params = json!({"textDocument": {"uri": path_to_uri(&path)}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}});
            let run = |c: &mut Client, strict: bool| {
                c.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": strict}}}));
                let t0 = std::time::Instant::now();
                let r = c.request("textDocument/references", params.clone());
                (r["result"].as_array().cloned().unwrap_or_default(), t0.elapsed())
            };
            let (all, t_all) = run(&mut c, false);
            let (strict, t_strict) = run(&mut c, true);
            let key = |l: &Value| l.to_string();
            let keep: std::collections::HashSet<String> = strict.iter().map(key).collect();
            assert!(strict.iter().all(|l| all.iter().any(|a| key(a) == key(l))), "{name}: strict is not a subset");
            let dropped: Vec<&Value> = all.iter().filter(|l| !keep.contains(&key(l))).collect();
            eprintln!("\n== {file} {name}: all {} ({t_all:?}) -> certain {} ({t_strict:?}), dropped {}", all.len(), strict.len(), dropped.len());
            let step = (dropped.len() / 6).max(1);
            for l in dropped.iter().step_by(step).take(6) {
                let (loc, src) = line_of(l);
                eprintln!("   dropped {loc}: {src}");
            }
        }
    }

    #[test]
    #[ignore = "needs a Godot checkout and --release"]
    fn godot_typing_and_semantic_token_latency() {
        let (mut c, file, text) = open();
        let doc = json!({"uri": path_to_uri(&file)});
        let t0 = std::time::Instant::now();
        let r = c.request("textDocument/semanticTokens/full", json!({"textDocument": doc}));
        let dt = t0.elapsed();
        eprintln!("semantic tokens: {} tokens in {dt:?}", decode_tokens(&r).len());
        assert!(dt.as_millis() < 200, "semantic tokens: {dt:?}");

        // Every keystroke is a didChange followed by a query.
        let at = text.find("ClassDB::bind_method").unwrap();
        let ins = text[..at].rfind('\n').unwrap() + 1;
        let mut worst = std::time::Duration::ZERO;
        for i in 0..30 {
            let line = format!("int typed_{i};\n");
            let edited = format!("{}{line}{}", &text[..ins], &text[ins..]);
            let t0 = std::time::Instant::now();
            c.change(&file, &edited);
            c.server.apply_pending();
            let r = definition(&mut c, &file, &edited, at + line.len());
            worst = worst.max(t0.elapsed());
            assert!(r["result"][0]["uri"].as_str().unwrap().ends_with("class_db.h"), "iteration {i}: {r}");
        }
        eprintln!("typing: worst {worst:?}");
        assert!(worst.as_millis() < 100, "keystroke latency too high: {worst:?}");
    }
}

#[test]
fn definition_on_class_name_prefers_class_over_constructors() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let txt = "struct Base { Base(); ~Base(); };\nBase::Base() {}\nBase::~Base() {}\nstruct Derived : public Base {};\n";
    std::fs::write(&a, txt).unwrap();
    let mut c = Client::new(&root);
    c.open(&a, txt);
    let r = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(txt, "Base {};", 0)}));
    let locs = r["result"].as_array().unwrap();
    assert_eq!(locs.len(), 1, "{r}");
    assert_eq!(locs[0]["range"]["start"]["line"], 0, "{r}");
}

#[test]
fn rename_class_members_and_refuse_outside_workspace_over_rpc() {
    let (_d, root) = tmp();
    let h = format!("{root}/shape.h");
    let a = format!("{root}/a.cpp");
    let htxt = "#pragma once\nstruct Shape { virtual float area(); int sides; };\nstruct Sq : Shape { float area() override; };\n";
    let atxt = "#include \"shape.h\"\nfloat Shape::area() { return sides; }\nfloat Sq::area() { return 4; }\nfloat use(Shape* s, Sq q) { return s->area() + q.area() + s->sides; }\n";
    std::fs::write(&h, htxt).unwrap();
    std::fs::write(&a, atxt).unwrap();
    common::write_cdb(&root, true);
    let mut c = Client::new(&root);
    c.open(&a, atxt);
    let rename = |c: &mut Client, pos: Value, name: &str| {
        c.request("textDocument/rename", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos, "newName": name}))
    };

    let r = rename(&mut c, pos_of(atxt, "area", 2), "surface");
    let changes = r["result"]["changes"].as_object().unwrap_or_else(|| panic!("{r}"));
    let count = |f: &str| changes.get(&path_to_uri(f)).map_or(0, |e| e.as_array().unwrap().len());
    assert_eq!(count(&h), 2, "{r}"); // Shape::area, Sq::area
    assert_eq!(count(&a), 4, "{r}"); // two definitions, two calls
    assert!(changes.values().flat_map(|e| e.as_array().unwrap()).all(|e| e["newText"] == "surface"));

    let r = rename(&mut c, pos_of(atxt, "sides", 0), "edges");
    assert_eq!(r["result"]["changes"][path_to_uri(&h)].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["result"]["changes"][path_to_uri(&a)].as_array().unwrap().len(), 2, "{r}");

    let r = rename(&mut c, pos_of(atxt, "sides", 0), "not valid");
    assert!(r["error"]["message"].as_str().unwrap().contains("not a valid identifier"), "{r}");
    let r = c.request("textDocument/prepareRename", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(atxt, "area", 2)}));
    assert_eq!(r["result"]["placeholder"], "area", "{r}");
}

#[test]
fn rename_macros_and_enum_constants_over_rpc() {
    let (_d, root) = tmp();
    let h = format!("{root}/cfg.h");
    let a = format!("{root}/a.cpp");
    let htxt = "#pragma once\n#define LIMIT 8\n#define CLAMP(v) ((v) < LIMIT ? (v) : LIMIT)\nenum class Mode { Fast, Slow };\n";
    let atxt = "#include \"cfg.h\"\nint a[LIMIT];\nint f(int v) { return CLAMP(v); }\nMode m = Mode::Fast;\nint LIMITS = 1;\n";
    std::fs::write(&h, htxt).unwrap();
    std::fs::write(&a, atxt).unwrap();
    common::write_cdb(&root, true);
    let mut c = Client::new(&root);
    c.open(&a, atxt);
    let mut rename = |pos: Value, name: &str| {
        c.request("textDocument/rename", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos, "newName": name}))
    };

    let r = rename(pos_of(atxt, "LIMIT", 0), "MAX_LIMIT");
    let ch = r["result"]["changes"].as_object().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(ch[&path_to_uri(&h)].as_array().unwrap().len(), 3, "{r}"); // define + two uses in CLAMP
    assert_eq!(ch[&path_to_uri(&a)].as_array().unwrap().len(), 1, "{r}"); // `LIMITS` is a different identifier

    let r = rename(pos_of(atxt, "Fast", 0), "Quick");
    let ch = r["result"]["changes"].as_object().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(ch[&path_to_uri(&h)].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(ch[&path_to_uri(&a)].as_array().unwrap().len(), 1, "{r}");
}

#[test]
fn parameters_navigate_and_rename_over_rpc() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = "struct Mod { void* find(const char* name) const; int name; };\n\
void* Mod::find(const char* name) const {\n  auto n = name;\n  return lookup(name, n);\n}\n";
    std::fs::write(&a, src).unwrap();
    common::write_cdb(&root, false);
    let mut c = Client::new(&root);
    c.open(&a, src);
    let doc = json!({"uri": path_to_uri(&a)});
    let at = |nth: usize| json!({"textDocument": doc, "position": pos_of(src, "name", nth)});

    // Hover on a parameter shows it as a parameter, not the same-named field.
    let r = c.request("textDocument/hover", at(2));
    let md = r["result"]["contents"]["value"].as_str().unwrap();
    assert!(md.contains("const char* name") && md.contains("parameter"), "{md}");

    // Definition of a use jumps to the parameter in the same definition (line 1), not the field.
    let r = c.request("textDocument/definition", at(4));
    assert_eq!(r["result"][0]["range"]["start"]["line"], 1, "{r}");
    // References and rename cover exactly this function's parameter.
    let r = c.request("textDocument/references", at(3));
    assert_eq!(r["result"].as_array().unwrap().len(), 3, "{r}");
    let r = c.request("textDocument/prepareRename", at(3));
    assert_eq!(r["result"]["placeholder"], "name");
    let mut p = at(3);
    p["newName"] = json!("key");
    let r = c.request("textDocument/rename", p);
    let edits = r["result"]["changes"][path_to_uri(&a)].as_array().unwrap();
    assert_eq!(edits.len(), 3, "{r}");
    assert!(edits.iter().all(|e| e["newText"] == "key"));
    // Renaming the same-named field leaves every parameter alone.
    let mut p = at(1);
    p["newName"] = json!("label");
    let r = c.request("textDocument/rename", p);
    assert_eq!(r["result"]["changes"][path_to_uri(&a)].as_array().unwrap().len(), 1, "{r}");
}

#[test]
fn missing_cdb_hint_falls_back_to_workspace_and_warns_when_none() {
    let (_d, root) = tmp();
    std::fs::write(format!("{root}/a.cpp"), "struct Found {};\n").unwrap();
    common::write_cdb(&root, false);
    let mut s = Server::new(Some("C:/path/to/nowhere.json".into()));
    let mut out = Vec::new();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root)}}), &mut out);
    assert!(out.iter().any(|m| m["method"] == "window/showMessage"));
    assert_eq!(s.index().unwrap().db.lookup("Found").len(), 1);

    let (_e, empty) = tmp();
    let mut s = Server::new(None);
    out.clear();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&empty)}}), &mut out);
    assert!(out.iter().any(|m| m["method"] == "window/showMessage"));
}

#[test]
fn stdio_smoke_test() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, "struct Widget {};\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root)}})).unwrap();
    let mut next = || -> Value {
        loop {
            let v: Value = serde_json::from_slice(&read_frame(&mut stdout).unwrap().unwrap()).unwrap();
            if v.get("id").is_some() {
                return v;
            }
        }
    };
    let init = next();
    assert!(init["result"]["capabilities"]["referencesProvider"].as_bool().unwrap());
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": path_to_uri(&a), "text": "struct Widget {};\n"}}})).unwrap();
    // Indexing runs in the background; requests answer empty until it lands.
    let mut r = Value::Null;
    for n in 0..200 {
        write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "id": 100 + n, "method": "workspace/symbol", "params": {"query": "widget"}})).unwrap();
        r = next();
        assert!(r.get("error").is_none(), "requests during startup must not error: {r}");
        if r["result"][0]["name"] == "Widget" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(r["result"][0]["name"], "Widget", "{r}");
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 7}})).unwrap();
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "id": 7, "method": "workspace/symbol", "params": {"query": "widget"}})).unwrap();
    let r = next();
    assert_eq!(r["error"]["code"], -32800, "{r}");
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown"})).unwrap();
    let _ = next();
    write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "method": "exit"})).unwrap();
    stdin.flush().unwrap();
    let mut rest = String::new();
    let _ = stdout.read_to_string(&mut rest);
    assert!(child.wait().unwrap().success());
}

/// Find-references on the symbol at the `/*@*/` marker. Lines ending in `//=` are the only lines that may be returned.
mod exact_refs {
    use super::*;
    use std::collections::BTreeSet;

    fn check(src: &str, certain_only: bool) {
        let at = src.find("/*@*/").expect("marker");
        let src = src.replacen("/*@*/", "", 1);
        let (_d, root) = tmp();
        let a = format!("{root}/a.cpp");
        std::fs::write(&a, &src).unwrap();
        write_cdb_for(&root, &["a.cpp"]);
        let mut c = Client::new(&root);
        c.open(&a, &src);
        c.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": certain_only}}}));
        let (line, character) = offset_to_position(&src, &LineIndex::new(&src), at as u32);
        let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}}));
        let got: BTreeSet<usize> = r["result"].as_array().unwrap().iter().map(|l| l["range"]["start"]["line"].as_u64().unwrap() as usize).collect();
        let lines: Vec<&str> = src.lines().collect();
        let want: BTreeSet<usize> = (0..lines.len()).filter(|&i| lines[i].trim_end().ends_with("//=")).collect();
        let mut errors = Vec::new();
        errors.extend(want.difference(&got).map(|&i| format!("missing: {}", lines[i].trim())));
        errors.extend(got.difference(&want).map(|&i| format!("extra:   {}", lines[i].trim())));
        assert!(errors.is_empty(), "certainOnly={certain_only}\n{}", errors.join("\n"));
    }

    fn both(src: &str) {
        check(src, true);
        check(src, false);
    }

    const ENUMS: &str = "enum class X { /*@*/SomeEnumeration,  //=\n  Other };\nenum class Y { SomeEnumeration, Other2 };\nenum Plain { PlainOne, SomeEnumerationPlain };\nstruct S { int SomeEnumeration; static const int Other = 1; };\nnamespace n { enum class X { SomeEnumeration }; }\n";

    #[test]
    fn enum_class_constant_from_its_declaration() {
        both(&format!(
            "{ENUMS}int a = (int)X::SomeEnumeration;  //=\nint b = (int)Y::SomeEnumeration;\nint c(S s) {{ return s.SomeEnumeration; }}\nbool d(X x) {{ return x == X::SomeEnumeration; }}  //=\nint e = (int)n::X::SomeEnumeration;\nint f(Y y) {{ switch (y) {{ case Y::SomeEnumeration: return 1; default: return 0; }} }}\nint g(X x) {{ switch (x) {{ case X::SomeEnumeration: return 1; default: return 0; }} }}  //=\n"
        ));
    }

    #[test]
    fn enum_class_constant_from_a_use() {
        both(&format!(
            "{}int a = (int)X::/*@*/SomeEnumeration;  //=\nint b = (int)Y::SomeEnumeration;\nint c(S s) {{ return s.SomeEnumeration; }}\nint e = (int)n::X::SomeEnumeration;\nusing XA = X;\nint h = (int)XA::SomeEnumeration;  //=\n",
            ENUMS.replacen("/*@*/", "", 1)
        ));
    }

    #[test]
    fn enum_constant_inside_a_class_is_not_the_global_enums() {
        both(
            "enum class X { SomeEnumeration };\nstruct Q {\n  enum class X { /*@*/SomeEnumeration };  //=\n  int f() { return (int)X::SomeEnumeration; }  //=\n};\nint a = (int)X::SomeEnumeration;\nint b = (int)Q::X::SomeEnumeration;  //=\n",
        );
    }

    /// A call through something only known at instantiation time is not proven to be the method.
    const NESTED: &str = "struct A { void /*@*/f();  //=\n};\nstruct B { void f(); };\n\
template <class T> struct W1 { T v; };\ntemplate <class T> struct W2 { W1<T> v; };\ntemplate <class T> struct W3 { W2<W1<T>> v; };\ntemplate <class T, class U> struct Pair { T first; U second; };\n\
template <class T> struct Traits { using Value = typename T::Value; };\ntemplate <class T> T make();\n";

    #[test]
    fn calls_through_deeply_nested_template_arguments_are_not_certain() {
        check(
            &format!(
                "{NESTED}template <class T> void g1(W3<T>& w) {{ w.v.v.v.f(); }}\ntemplate <class T> void g2(Pair<T, Pair<T, W2<T>>>& p) {{ p.second.second.v.v.f(); }}\ntemplate <class T> void g3() {{ typename Traits<W2<T>>::Value v; v.f(); }}\ntemplate <class T> void g4() {{ auto x = make<W3<T>>(); x.v.v.v.f(); }}\ntemplate <class T> void g5(T t) {{ t->f(); t.f(); }}\nvoid ok(A a) {{ a.f(); }}  //=\n"
            ),
            true,
        );
    }
}
/// A type written in a header is told apart from same-named ones by the files that header can see,
/// whatever order the files were indexed in.
#[test]
fn member_type_of_a_header_is_judged_by_that_headers_includes() {
    let (_d, root) = tmp();
    let files = [
        ("empty.h", "#pragma once\n"),
        ("x.h", "#pragma once\nstruct Foo { void go(); };\n"),
        ("y.h", "#pragma once\nstruct Foo { void go(); };\n"),
        ("holder.h", "#pragma once\n#include \"x.h\"\nstruct Holder { Foo f; };\n"),
        ("a.cpp", "#include \"empty.h\"\n#include \"holder.h\"\nvoid a(Holder h) { h.f.go(); }\n"),
        ("b.cpp", "#include \"y.h\"\nvoid b(Foo f) { f.go(); }\n"),
    ];
    for (n, t) in files {
        std::fs::write(format!("{root}/{n}"), t).unwrap();
    }
    write_cdb_for(&root, &["a.cpp", "b.cpp"]);
    let mut c = Client::new(&root);
    let x = format!("{root}/x.h");
    let r = c.request("textDocument/references", json!({"textDocument": {"uri": path_to_uri(&x)}, "position": pos_of(files[1].1, "go", 0), "context": {"includeDeclaration": true}}));
    let paths: Vec<String> = r["result"].as_array().unwrap().iter().map(|l| l["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_owned()).collect();
    assert!(paths.contains(&"a.cpp".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"b.cpp".to_owned()), "{paths:?}");
}

/// Navigation answers from the index while an edit is still pending, mapped through the edit.
mod pending_edits {
    use super::*;
    use lightspeed::base::hash::hash_bytes;

    fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, Client, String) {
        let (d, root) = tmp();
        for (n, t) in files {
            std::fs::write(format!("{root}/{n}"), t).unwrap();
        }
        let tus: Vec<&str> = files.iter().map(|f| f.0).filter(|n| n.ends_with(".cpp")).collect();
        write_cdb_for(&root, &tus);
        let mut c = Client::new(&root);
        for (n, t) in files {
            c.open(&format!("{root}/{n}"), t);
        }
        (d, c, root)
    }

    fn indexed(c: &Client, path: &str, text: &str) -> bool {
        let idx = c.server.index().unwrap();
        idx.file_index(path).is_some_and(|i| idx.files[i].content_hash == hash_bytes(text.as_bytes()))
    }

    fn at(path: &str, text: &str, needle: &str, nth: usize) -> Value {
        json!({"textDocument": {"uri": path_to_uri(path)}, "position": pos_of(text, needle, nth), "context": {"includeDeclaration": true}})
    }

    fn lines(r: &Value) -> Vec<(String, u64)> {
        let mut v: Vec<_> = r["result"].as_array().unwrap().iter().map(|l| (l["uri"].as_str().unwrap().to_owned(), l["range"]["start"]["line"].as_u64().unwrap())).collect();
        v.sort();
        v
    }

    const SRC: &str = "void target() {}\nvoid other() {}\nvoid caller() { target(); other(); }\n";

    #[test]
    fn lines_added_above_shift_the_answer_without_reindexing() {
        let (_d, mut c, root) = setup(&[("a.cpp", SRC)]);
        let a = format!("{root}/a.cpp");
        let edited = format!("// one\n// two\n{SRC}");
        c.change(&a, &edited);
        let r = c.request("textDocument/definition", at(&a, &edited, "target", 1));
        assert_eq!(lines(&r), [(path_to_uri(&a), 2)]);
        assert!(!indexed(&c, &a, &edited), "the request must not have waited for the edit to be indexed");
        let r = c.request("textDocument/references", at(&a, &edited, "target", 1));
        assert_eq!(lines(&r), [(path_to_uri(&a), 2), (path_to_uri(&a), 4)]);
        assert!(!indexed(&c, &a, &edited));
    }

    #[test]
    fn cross_file_unsaved_header_edit_visible_immediately() {
        let h = "#pragma once\nstruct S { int x; };\n";
        let cpp = "#include \"foo.h\"\nint use(S s) { return s.y; }\n";
        let (_d, mut c, root) = setup(&[("foo.h", h), ("bar.cpp", cpp)]);
        let (foo, bar) = (format!("{root}/foo.h"), format!("{root}/bar.cpp"));
        c.change(&foo, "#pragma once\nstruct S { int x; int y; };\n");
        let r = c.request("textDocument/definition", at(&bar, cpp, "y", 0));
        assert_eq!(lines(&r), [(path_to_uri(&foo), 1)], "{r}");
    }

    #[test]
    fn hover_from_another_file_shows_an_edited_doc_comment_at_once() {
        let h = "#pragma once\n/// old doc\nstruct S { int x; };\n";
        let cpp = "#include \"foo.h\"\nS s;\n";
        let (_d, mut c, root) = setup(&[("foo.h", h), ("bar.cpp", cpp)]);
        let (foo, bar) = (format!("{root}/foo.h"), format!("{root}/bar.cpp"));
        c.change(&foo, &h.replace("old doc", "new doc"));
        let r = c.request("textDocument/hover", at(&bar, cpp, "S s", 0));
        let s = r["result"].to_string();
        assert!(s.contains("new doc") && !s.contains("old doc"), "{r}");
    }

    #[test]
    fn a_clean_open_file_stale_beyond_the_eager_limit_is_refreshed_by_a_request() {
        let h = "#pragma once\n#define K 1\n";
        let t0_text = "#include \"h.h\"\n#ifdef FRESH\nint fresh_present;\n#endif\nint use() { return fresh_present; }\n";
        let (_d, root) = tmp();
        std::fs::write(format!("{root}/h.h"), h).unwrap();
        std::fs::write(format!("{root}/t0.cpp"), t0_text).unwrap();
        let mut tus = vec!["t0.cpp".to_string()];
        for i in 1..270 {
            std::fs::write(format!("{root}/t{i}.cpp"), "#include \"h.h\"\n").unwrap();
            tus.push(format!("t{i}.cpp"));
        }
        write_cdb_for(&root, &tus.iter().map(String::as_str).collect::<Vec<_>>());
        let mut c = Client::new(&root);
        let (hp, t0) = (format!("{root}/h.h"), format!("{root}/t0.cpp"));
        c.open(&hp, h);
        c.open(&t0, t0_text);
        // The header changes its macros on disk; closing it makes the server re-read it.
        std::fs::write(&hp, "#pragma once\n#define K 1\n#define FRESH 1\n").unwrap();
        c.notify("textDocument/didClose", json!({"textDocument": {"uri": path_to_uri(&hp)}}));
        let r = c.request("textDocument/definition", at(&t0, t0_text, "fresh_present", 1));
        assert_eq!(lines(&r), [(path_to_uri(&t0), 2)], "{r}");
        let idx = c.server.index().unwrap();
        assert!(!idx.files[idx.file_index(&t0).unwrap()].stale);
    }

    #[test]
    fn a_declaration_that_was_deleted_is_not_answered() {
        let (_d, mut c, root) = setup(&[("a.cpp", SRC)]);
        let a = format!("{root}/a.cpp");
        let edited = SRC.replace("void target() {}\n", "");
        c.change(&a, &edited);
        let r = c.request("textDocument/definition", at(&a, &edited, "other", 1));
        assert_eq!(lines(&r), [(path_to_uri(&a), 0)], "an unrelated declaration moved up");
        let r = c.request("textDocument/definition", at(&a, &edited, "caller", 0));
        assert!(lines(&r).is_empty(), "a definition has nowhere to go");
        c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
        assert!(indexed(&c, &a, &edited), "other requests index the edit first");
    }

    #[test]
    fn an_edit_on_the_cursor_line_is_indexed_first() {
        let (_d, mut c, root) = setup(&[("a.cpp", SRC)]);
        let a = format!("{root}/a.cpp");
        let edited = SRC.replace("target(); other();", "other(); target();");
        c.change(&a, &edited);
        let r = c.request("textDocument/definition", at(&a, &edited, "target", 1));
        assert_eq!(lines(&r), [(path_to_uri(&a), 0)]);
        assert!(indexed(&c, &a, &edited));
    }

    #[test]
    fn a_pending_edit_in_a_header_moves_locations_found_from_another_file() {
        let h = "#pragma once\nstruct S { int field; };\n";
        let a = "#include \"s.h\"\nint get(S* s) { return s->field; }\n";
        let (_d, mut c, root) = setup(&[("s.h", h), ("a.cpp", a)]);
        let (hp, ap) = (format!("{root}/s.h"), format!("{root}/a.cpp"));
        let edited = "#pragma once\n// doc\n// doc\nstruct S { int field; };\n".to_string();
        c.change(&hp, &edited);
        let r = c.request("textDocument/definition", at(&ap, a, "field", 0));
        assert_eq!(lines(&r), [(path_to_uri(&hp), 3)]);
        assert!(!indexed(&c, &hp, &edited));
    }

    /// Whatever a request answers while the index lags must be part of the answer once it has caught up.
    #[test]
    fn deferred_answers_are_never_wrong() {
        type Edit = fn(&str) -> String;
        let edits: [(&str, Edit); 7] = [
            ("lines above", |s| format!("// a\n// b\n{s}")),
            ("a line deleted", |s| s.replace("void other() {}\n", "")),
            ("a body edited", |s| s.replace("void target() {}", "void target() { int x = 0; }")),
            ("a name changed", |s| s.replace("void other()", "void another()")),
            ("an identifier extended", |s| s.replace("void target()", "void targetX()")),
            ("a call swapped", |s| s.replace("target(); other();", "other(); target();")),
            ("a declaration added between", |s| s.replace("void other() {}\n", "void other() {}\nint added;\n")),
        ];
        for (what, edit) in edits {
            for needle in ["target", "other", "caller"] {
                let (_d, mut c, root) = setup(&[("a.cpp", SRC)]);
                let a = format!("{root}/a.cpp");
                let edited = edit(SRC);
                c.change(&a, &edited);
                for nth in 0..edited.matches(needle).count() {
                    for method in ["textDocument/definition", "textDocument/references"] {
                        let mut c2 = Client::new(&root);
                        c2.open(&a, SRC);
                        c2.change(&a, &edited);
                        let lazy = lines(&c2.request(method, at(&a, &edited, needle, nth)));
                        c2.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
                        let fresh = lines(&c2.request(method, at(&a, &edited, needle, nth)));
                        assert!(lazy.iter().all(|l| fresh.contains(l)), "{what}: {method} of `{needle}` #{nth}: {lazy:?} is not within {fresh:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn large_codebase_references_and_incremental_edits_over_rpc() {
    let (_d, root) = tmp();
    std::fs::write(
        format!("{root}/base.h"),
        "#pragma once\nnamespace engine {\nstruct Entity {\n  virtual ~Entity();\n  virtual void update(int dt);\n  int health;\n};\n}\n",
    )
    .unwrap();
    let n_tus = 60usize;
    let mut tu_names: Vec<String> = Vec::with_capacity(n_tus);
    for i in 0..n_tus {
        let name = format!("unit_{i}.cpp");
        let src = format!(
            "#include \"base.h\"\nnamespace engine {{\n\
             struct Unit_{i} : Entity {{\n  void update(int dt) override;\n  void tick_{i}(Entity* e) {{\n    int update = dt;\n    e->update(update);\n    this->update(update);\n  }}\n}};\n\
             void Unit_{i}::update(int dt) {{ health += dt; }}\n}}\n"
        );
        std::fs::write(format!("{root}/{name}"), src).unwrap();
        tu_names.push(name);
    }
    let tu_refs: Vec<&str> = tu_names.iter().map(String::as_str).collect();
    write_cdb_for(&root, &tu_refs);

    let mut c = Client::new(&root);
    let base_h = format!("{root}/base.h");
    let base_txt = std::fs::read_to_string(&base_h).unwrap();
    c.open(&base_h, &base_txt);

    // References to `Entity::update` across 60 TUs (virtual family: 1 base decl + 60 override decls + 60 defs + 120 calls = 241,
    // while local variables `int update = dt;` inside each `tick_i` are excluded).
    let t0 = std::time::Instant::now();
    let r = c.request(
        "textDocument/references",
        json!({"textDocument": {"uri": path_to_uri(&base_h)}, "position": pos_of(&base_txt, "update", 0), "context": {"includeDeclaration": true}}),
    );
    let refs_ms = t0.elapsed().as_secs_f64() * 1e3;
    let locs = r["result"].as_array().unwrap();
    assert_eq!(locs.len(), 1 + n_tus * 4);
    assert!(refs_ms < 500.0, "references across {n_tus} TUs took {refs_ms:.1} ms");

    // Incremental edit in one TU followed immediately by a query does not rebuild the whole index.
    let u0_path = format!("{root}/unit_0.cpp");
    let u0_txt = std::fs::read_to_string(&u0_path).unwrap();
    c.open(&u0_path, &u0_txt);
    let u0_edited = format!("{u0_txt}\nnamespace engine {{ void extra_call(Entity* e) {{ e->update(1); }} }}\n");
    let t1 = std::time::Instant::now();
    c.change(&u0_path, &u0_edited);
    let sym_r = c.request("workspace/symbol", json!({"query": "extra_call"}));
    let edit_query_ms = t1.elapsed().as_secs_f64() * 1e3;
    assert_eq!(sym_r["result"].as_array().unwrap().len(), 1);
    assert!(edit_query_ms < 50.0, "incremental edit + workspace/symbol took {edit_query_ms:.1} ms");
}

/// Source trees with several translation units, and the requests the refactoring features answer.
struct Project {
    _dir: tempfile::TempDir,
    root: String,
    client: Client,
}

impl Project {
    fn new(files: &[(&str, &str)], tus: &[&str]) -> Self {
        Self::with_args(files, tus, &[])
    }

    /// Like `new`, with `extra` compiler arguments (`{root}` in them stands for the project root).
    fn with_args(files: &[(&str, &str)], tus: &[&str], extra: &[&str]) -> Self {
        Self::with_args_and_caps(files, tus, extra, json!({}))
    }

    fn with_caps(files: &[(&str, &str)], tus: &[&str], capabilities: Value) -> Self {
        Self::with_args_and_caps(files, tus, &[], capabilities)
    }

    fn with_args_and_caps(files: &[(&str, &str)], tus: &[&str], extra: &[&str], capabilities: Value) -> Self {
        let (dir, root) = tmp();
        for (name, text) in files {
            let p = format!("{root}/{name}");
            std::fs::create_dir_all(std::path::Path::new(&p).parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        }
        let extra: Vec<String> = extra.iter().map(|a| a.replace("{root}", &root)).collect();
        let cdb: Vec<Value> = tus
            .iter()
            .map(|f| {
                let args: Vec<String> = ["clang++", "-c", f, "-I", &root].iter().map(|s| s.to_string()).chain(extra.iter().cloned()).collect();
                json!({"directory": root, "file": f, "arguments": args})
            })
            .collect();
        std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();
        let client = Client::with_caps(&root, capabilities);
        Self { _dir: dir, root, client }
    }

    fn uri(&self, file: &str) -> Value {
        json!(path_to_uri(&format!("{}/{file}", self.root)))
    }

    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(format!("{}/{file}", self.root)).unwrap()
    }
}

mod call_hierarchy {
    use super::*;

    fn prepare(p: &mut Project, file: &str, needle: &str, nth: usize) -> Value {
        let text = p.text(file);
        let r = p.client.request("textDocument/prepareCallHierarchy", json!({"textDocument": {"uri": p.uri(file)}, "position": pos_of(&text, needle, nth)}));
        r["result"].as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null)
    }

    fn names(r: &Value, key: &str) -> Vec<String> {
        let mut v: Vec<String> = r["result"].as_array().unwrap().iter().map(|c| c[key]["name"].as_str().unwrap().to_string()).collect();
        v.sort();
        v
    }

    fn incoming(p: &mut Project, item: &Value) -> Value {
        p.client.request("callHierarchy/incomingCalls", json!({"item": item}))
    }

    fn outgoing(p: &mut Project, item: &Value) -> Value {
        p.client.request("callHierarchy/outgoingCalls", json!({"item": item}))
    }

    const LIB_H: &str = "#pragma once\nint leaf(int x);\nstruct Widget {\n  int size() const;\n  virtual void draw();\n  static int make();\n};\n";
    const LIB_CPP: &str = "#include \"lib.h\"\nint leaf(int x) { return x + 1; }\nint Widget::size() const { return leaf(2) + leaf(3); }\nvoid Widget::draw() { size(); }\nint Widget::make() { return leaf(0); }\n";
    const APP_CPP: &str = "#include \"lib.h\"\nvoid run(Widget& w) { w.draw(); leaf(1); }\nvoid again() { run(*(Widget*)0); }\n";

    fn lib() -> Project {
        Project::new(&[("lib.h", LIB_H), ("lib.cpp", LIB_CPP), ("app.cpp", APP_CPP)], &["lib.cpp", "app.cpp"])
    }

    #[test]
    fn incoming_calls_span_files_and_group_by_caller() {
        let mut p = lib();
        let item = prepare(&mut p, "lib.h", "leaf", 0);
        assert_eq!(item["name"], "leaf");
        let r = incoming(&mut p, &item);
        assert_eq!(names(&r, "from"), ["make", "run", "size"]);
        let size = r["result"].as_array().unwrap().iter().find(|c| c["from"]["name"] == "size").unwrap();
        assert_eq!(size["fromRanges"].as_array().unwrap().len(), 2, "two calls in one caller share one entry");
        assert_eq!(size["from"]["uri"], p.uri("lib.cpp"));
        let run = r["result"].as_array().unwrap().iter().find(|c| c["from"]["name"] == "run").unwrap();
        assert_eq!(run["from"]["uri"], p.uri("app.cpp"));
    }

    #[test]
    fn declarations_do_not_count_as_calls() {
        let mut p = lib();
        let item = prepare(&mut p, "lib.cpp", "leaf(int x)", 0);
        let r = incoming(&mut p, &item);
        assert!(!names(&r, "from").contains(&"leaf".to_string()));
    }

    #[test]
    fn outgoing_calls_of_an_out_of_line_method() {
        let mut p = lib();
        // Asking from the header declaration finds the body in the cpp.
        let item = prepare(&mut p, "lib.h", "size", 0);
        assert_eq!(item["uri"], p.uri("lib.cpp"));
        let r = outgoing(&mut p, &item);
        assert_eq!(names(&r, "to"), ["leaf"]);
        assert_eq!(r["result"][0]["fromRanges"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn outgoing_calls_resolve_members_and_free_functions() {
        let mut p = lib();
        let item = prepare(&mut p, "app.cpp", "run", 0);
        let r = outgoing(&mut p, &item);
        assert_eq!(names(&r, "to"), ["draw", "leaf"]);
    }

    #[test]
    fn calls_between_members_of_one_class() {
        let mut p = lib();
        let item = prepare(&mut p, "lib.cpp", "draw", 0);
        assert_eq!(names(&outgoing(&mut p, &item), "to"), ["size"]);
        let size = prepare(&mut p, "lib.cpp", "size", 0);
        assert_eq!(names(&incoming(&mut p, &size), "from"), ["draw"]);
    }

    #[test]
    fn chain_can_be_walked_up() {
        let mut p = lib();
        let item = prepare(&mut p, "lib.h", "leaf", 0);
        let r = incoming(&mut p, &item);
        let run = r["result"].as_array().unwrap().iter().find(|c| c["from"]["name"] == "run").unwrap()["from"].clone();
        assert_eq!(names(&incoming(&mut p, &run), "from"), ["again"]);
    }

    #[test]
    fn recursion_lists_the_function_as_its_own_caller() {
        let src = "int fact(int n) { return n < 2 ? 1 : n * fact(n - 1); }\nint main2() { return fact(5); }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "fact", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["fact", "main2"]);
        assert_eq!(names(&outgoing(&mut p, &item), "to"), ["fact"]);
    }

    #[test]
    fn locals_and_unknown_names_are_not_calls() {
        let src = "int real(int a) { return a; }\nint caller(int real2) {\n  auto f = [](int v) { return v; };\n  int q = f(1) + unknown_fn(2);\n  return real(q) + real2;\n}\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "caller", 0);
        assert_eq!(names(&outgoing(&mut p, &item), "to"), ["real"]);
    }

    #[test]
    fn no_item_off_a_function() {
        let mut p = lib();
        assert!(prepare(&mut p, "lib.h", "pragma", 0).is_null());
    }

    #[test]
    fn unsaved_edits_are_seen() {
        let mut p = lib();
        let path = format!("{}/app.cpp", p.root);
        let edited = APP_CPP.replace("leaf(1);", "leaf(1); leaf(2);");
        p.client.open(&path, APP_CPP);
        p.client.change(&path, &edited);
        let item = prepare(&mut p, "lib.h", "leaf", 0);
        let r = incoming(&mut p, &item);
        let run = r["result"].as_array().unwrap().iter().find(|c| c["from"]["name"] == "run").unwrap();
        assert_eq!(run["fromRanges"].as_array().unwrap().len(), 2);
    }

    const WIDGET_H: &str = "#pragma once\nstruct Widget {\n    Widget();\n    ~Widget();\n    void ping();\n};\n";
    const WIDGET_CPP: &str = "#include \"w.h\"\nWidget::Widget() {}\nWidget::~Widget() {}\nvoid Widget::ping() {}\nvoid inspect(const Widget* w) { (void)w; }\nvoid make_one() { Widget w; }\nvoid kill(Widget* p) { p->~Widget(); }\n";

    #[test]
    fn incoming_calls_out_of_line_ctor_excludes_type_refs() {
        let mut p = Project::new(&[("w.h", WIDGET_H), ("w.cpp", WIDGET_CPP)], &["w.cpp"]);
        let item = prepare(&mut p, "w.cpp", "Widget() {}", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["make_one"]);
    }

    #[test]
    fn incoming_calls_dtor_only_lists_explicit_destruction() {
        let mut p = Project::new(&[("w.h", WIDGET_H), ("w.cpp", WIDGET_CPP)], &["w.cpp"]);
        let item = prepare(&mut p, "w.h", "~Widget", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["kill"]);
    }

    #[test]
    fn incoming_calls_inline_ctor_finds_callers() {
        let src = "struct Box { Box() {} };\nvoid build() { Box b; }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "Box()", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["build"]);
    }

    #[test]
    fn incoming_calls_ctor_overloads_are_told_apart_but_forwarding_is_kept() {
        let src = "struct Box { Box(); Box(int a); };\ntemplate <class T> T* make_unique(int);\nvoid none() { Box b; }\nvoid one() { Box b(1); }\nvoid braced() { Box b{2}; }\nvoid fwd() { make_unique<Box>(1); }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "Box()", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["fwd", "none"]);
        let item = prepare(&mut p, "a.cpp", "Box(int a)", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["braced", "fwd", "one"]);
    }

    #[test]
    fn incoming_calls_respects_certain_only() {
        let src = "struct Target { int get() { return 1; } };\nstruct Other  { int get() { return 2; } };\ntemplate <typename T> int unrelated(T& t) { return t.get(); }\nint real_caller(Target& t) { return t.get(); }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "get()", 0);
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["real_caller"]);
        p.client.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": false}}}));
        assert_eq!(names(&incoming(&mut p, &item), "from"), ["real_caller", "unrelated"]);
    }

    /// Callers of the declaration of `needle` (nth occurrence) in a one-file project.
    fn callers(src: &str, needle: &str, nth: usize) -> Vec<String> {
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", needle, nth);
        assert!(!item.is_null(), "no item at {needle}");
        names(&incoming(&mut p, &item), "from")
    }

    #[test]
    fn ctor_with_default_args_keeps_calls_that_fit_it() {
        let src = "struct Widget { Widget(int a); Widget(int a, int b = 0); };\nvoid one() { Widget w(1); }\nvoid two() { Widget w(1, 2); }\n";
        assert_eq!(callers(src, "Widget(int a, int b = 0)", 0), ["one", "two"]);
        assert_eq!(callers(src, "Widget(int a);", 0), ["one"]);
    }

    #[test]
    fn ctor_initializer_list_takes_any_brace_count() {
        let src = "namespace std { template <class T> struct initializer_list { }; }\nstruct Vec { Vec(); Vec(std::initializer_list<int> l); Vec(int a, int b, int c); };\nvoid a() { Vec v{1, 2}; }\n";
        assert_eq!(callers(src, "Vec(std::initializer_list", 0), ["a"]);
        assert!(callers(src, "Vec();", 0).is_empty());
        assert!(callers(src, "Vec(int a, int b, int c)", 0).is_empty());
    }

    #[test]
    fn variadic_ctor_takes_any_count() {
        let src = "struct Pack { Pack(int a); template <class... A> Pack(A... as); };\nvoid m() { Pack p(1, 2, 3); }\nvoid k() { Pack q(1); }\nvoid s() { Pack r(\"hi\"); }\n";
        assert_eq!(callers(src, "Pack(int a)", 0), ["k"]);
        assert_eq!(callers(src, "Pack(A... as)", 0), ["m", "s"]);
    }

    #[test]
    fn implicit_copy_ctor_is_not_the_default_ctor() {
        let src = "struct Box { Box(); };\nvoid c(Box& b1) { Box b2(b1); }\nvoid d() { Box b; }\n";
        assert_eq!(callers(src, "Box();", 0), ["d"]);
    }

    #[test]
    fn trailing_comma_in_braces_is_not_an_argument() {
        let src = "struct Box { Box(); Box(int a); };\nvoid t() { Box b{1,}; }\n";
        assert!(callers(src, "Box();", 0).is_empty());
        assert_eq!(callers(src, "Box(int a)", 0), ["t"]);
    }

    #[test]
    fn explicit_dtor_calls_resolve_the_right_class() {
        let src = "namespace a { struct Widget { ~Widget(); }; }\nnamespace b { struct Widget { ~Widget(); }; }\nvoid ka(a::Widget* p) { p->~Widget(); }\nvoid kb(b::Widget* p) { p->~Widget(); }\nvoid kt(a::Widget& r) { r.~Widget(); }\nvoid kq(b::Widget* p) { p->b::Widget::~Widget(); }\n";
        assert_eq!(callers(src, "~Widget();", 0), ["ka", "kt"]);
        assert_eq!(callers(src, "~Widget();", 1), ["kb", "kq"]);
    }

    #[test]
    fn explicit_dtor_call_with_template_arguments() {
        let src = "template <class T> struct Widget { ~Widget(); };\nvoid kt(Widget<int>* p) { p->~Widget<int>(); }\n";
        assert_eq!(callers(src, "~Widget();", 0), ["kt"]);
    }

    #[test]
    fn ctor_sites_reject_type_syntax() {
        let src = "struct Widget { Widget(); Widget(int a); };\ntemplate <class T> struct fn {};\nvoid f1() { typedef Widget W2; }\nvoid f2() { fn<Widget()> g; }\nvoid f3() { Widget (*fp)(); }\nvoid f4() { struct L : public Widget { }; }\nvoid f5(Widget a[]) {}\nvoid real() { Widget w; }\n";
        assert_eq!(callers(src, "Widget();", 0), ["real"]);
    }

    #[test]
    fn ctor_sites_accept_const_placement_new_and_qualified_forwarding() {
        let src = "namespace ns { struct Widget { Widget(); Widget(int a); }; }\ntemplate <class T> T* make_unique(int);\nvoid g1() { ns::Widget const w(1); }\nvoid g2() { char buf[8]; new (buf) ns::Widget(2); }\nvoid g3() { make_unique<ns::Widget>(1); }\nvoid g4() { char buf[8]; new (buf) ns::Widget; }\n";
        assert_eq!(callers(src, "Widget(int a)", 0), ["g1", "g2", "g3"]);
        assert_eq!(callers(src, "Widget();", 0), ["g3", "g4"]);
    }

    #[test]
    fn local_named_like_the_class_is_not_a_construction() {
        let src = "struct Widget { Widget(); };\nvoid shadow() { auto Widget = [] {}; Widget(); }\nvoid real() { Widget w; }\n";
        assert_eq!(callers(src, "Widget();", 0), ["real"]);
    }

    #[test]
    fn incoming_calls_work_from_a_ctor_or_dtor_call_site() {
        let src = "struct Box { Box(); Box(int a); ~Box(); };\nvoid u() { Box b(1); }\nvoid v() { Box b2(2); }\nvoid z() { Box b3; }\nvoid k(Box* p) { p->~Box(); }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let text = p.text("a.cpp");
        let item = prepare(&mut p, "a.cpp", "Box b(1)", 0);
        assert_eq!(item, prepare(&mut p, "a.cpp", "Box(int a)", 0));
        let at = |p: &mut Project, needle: &str| {
            let r = p.client.request("callHierarchy/incomingCalls", json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos_of(&text, needle, 0)}));
            names(&r, "from")
        };
        assert_eq!(at(&mut p, "Box b2(2)"), ["u", "v"]);
        assert_eq!(at(&mut p, "Box b3"), ["z"]);
        assert_eq!(at(&mut p, "~Box();"), ["k"]);
    }

    #[test]
    fn outgoing_calls_list_constructors_and_destructor() {
        let src = "struct Widget { Widget(); Widget(int a); ~Widget(); bool ok(); };\nvoid f() { Widget a; Widget b(1); Widget(1); new Widget(1); b.~Widget(); }\n";
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let item = prepare(&mut p, "a.cpp", "f()", 0);
        let r = outgoing(&mut p, &item);
        let calls = r["result"].as_array().unwrap();
        let total = |n: &str| calls.iter().filter(|c| c["to"]["name"] == n).map(|c| c["fromRanges"].as_array().unwrap().len()).sum::<usize>();
        assert_eq!(total("Widget"), 4, "{r}");
        assert_eq!(calls.iter().filter(|c| c["to"]["name"] == "Widget").count(), 2, "default and int overloads: {r}");
        assert_eq!(total("~Widget"), 1, "{r}");
    }

    #[test]
    fn ctor_in_control_statement_heads() {
        let src = "struct Widget { Widget(int a); bool ok(); };\nstruct Other { Other(); };\nvoid c1() { for (Widget w(1); w.ok(); ) {} }\nvoid c2() { if (Widget w{1}; w.ok()) {} }\nvoid c3() { while (Widget w(1)) {} }\nvoid c4(Widget w) {}\nvoid c5(Widget w(1)) {}\nvoid c6(Other o) { for (Other x : o) {} }\n";
        assert_eq!(callers(src, "Widget(int a)", 0), ["c1", "c2", "c3"]);
    }

    #[test]
    fn declarator_lists_are_kept() {
        let src = "struct Widget { Widget(); Widget(int a); };\nvoid l() { Widget a, b(1); }\n";
        assert_eq!(callers(src, "Widget(int a)", 0), ["l"]);
        assert_eq!(callers(src, "Widget();", 0), ["l"]);
    }
}
#[test]
fn references_see_calls_in_the_false_arm_of_a_ternary() {
    // `: n * fact(..)` after a ternary colon is an expression, not a declaration of `fact`.
    let src = "int fact(int n) { return n < 2 ? 1 : n * fact(n - 1); }\nint main2() { return fact(5); }\n";
    let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
    let r = p.client.request("textDocument/references", json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos_of(src, "fact", 0), "context": {"includeDeclaration": true}}));
    assert_eq!(r["result"].as_array().unwrap().len(), 3);
}
mod implement_action {
    use super::*;

    pub(super) fn actions(p: &mut Project, file: &str, needle: &str, nth: usize) -> Vec<Value> {
        let text = p.text(file);
        let pos = pos_of(&text, needle, nth);
        let r = p.client.request("textDocument/codeAction", json!({"textDocument": {"uri": p.uri(file)}, "range": {"start": pos, "end": pos}, "context": {"diagnostics": []}}));
        r["result"].as_array().unwrap().clone()
    }

    /// The file `file` after applying the first action's edits.
    fn applied(p: &mut Project, at: &str, needle: &str, nth: usize, file: &str) -> String {
        let acts = actions(p, at, needle, nth);
        assert!(!acts.is_empty(), "no action at {needle}");
        edit_result(p, &acts[0], file)
    }

    pub(super) fn edit_result(p: &Project, action: &Value, file: &str) -> String {
        let mut text = p.text(file);
        let uri = path_to_uri(&format!("{}/{file}", p.root));
        let Some(edits) = action["edit"]["changes"][uri.as_str()].as_array() else { return text };
        let li = LineIndex::new(&text);
        let mut spans: Vec<(usize, usize, String)> = edits
            .iter()
            .map(|e| {
                let a = position_to_offset(&text, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
                let b = position_to_offset(&text, &li, e["range"]["end"]["line"].as_u64().unwrap() as u32, e["range"]["end"]["character"].as_u64().unwrap() as u32) as usize;
                (a, b, e["newText"].as_str().unwrap().to_string())
            })
            .collect();
        spans.sort_by_key(|s| std::cmp::Reverse(s.0));
        for (a, b, t) in spans {
            text.replace_range(a..b, &t);
        }
        text
    }

    const H: &str = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b();\n  int c();\n};\n";

    /// `file` after applying the action titled "Implement ..." at `needle`.
    fn implemented(p: &mut Project, at: &str, needle: &str, file: &str) -> String {
        let acts = actions(p, at, needle, 0);
        let a = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Implement")).expect(&format!("no implement action for {needle}"));
        edit_result(p, a, file)
    }

    #[test]
    fn implement_nested_class_in_class_template() {
        let h = "#pragma once\ntemplate <typename T>\nstruct Outer {\n    struct Inner {\n        void work(T x);\n    };\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "work", "a.h");
        assert!(out.contains("};\n};\n\ntemplate <typename T>\nvoid Outer<T>::Inner::work(T x) {\n}\n"), "{out}");
    }

    #[test]
    fn implement_unnamed_template_params() {
        let h = "#pragma once\ntemplate <typename T, int = 0>\nstruct Box {\n    void reset();\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "reset", "a.h");
        assert!(out.contains("template <typename T, int _1>\nvoid Box<T, _1>::reset()"), "{out}");
    }

    #[test]
    fn implement_comparison_in_default_template_arg() {
        let h = "#pragma once\nconstexpr int K = 4;\ntemplate <typename T, bool B = (K < 8), int M = 1>\nstruct Lim {\n    void run();\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "run", "a.h");
        assert!(out.contains("template <typename T, bool B, int M>\nvoid Lim<T, B, M>::run()"), "{out}");
    }

    #[test]
    fn implement_comparison_then_greater_in_later_default() {
        let h = "#pragma once\nconstexpr int N = 0, M = 3;\nstruct S {\n    void f(bool a = N < 1, bool b = M > 2);\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "f(bool", "a.cpp");
        assert!(out.contains("void S::f(bool a, bool b) {"), "{out}");
    }

    #[test]
    fn implement_bare_comparison_in_default_arguments() {
        let h = "#pragma once\nconstexpr int K = 4;\ntemplate <typename T, bool B = true, int M = 1>\nstruct Lim {\n    void run(bool b = K < 8, int m = 1);\n};\nstruct S {\n    void f(bool b = K < 8, int m = 1);\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "f(bool", "a.cpp");
        assert!(out.contains("void S::f(bool b, int m) {"), "{out}");
        let out = implemented(&mut p, "a.h", "run(bool", "a.h");
        assert!(out.contains("template <typename T, bool B, int M>\nvoid Lim<T, B, M>::run(bool b, int m) {"), "{out}");
    }

    #[test]
    fn implement_template_template_and_cv_unnamed_params() {
        let h = "#pragma once\ntemplate <template <typename...> class C>\nstruct A {\n    void run();\n};\ntemplate <typename T, const size_t = 0>\nstruct B {\n    void reset();\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "run", "a.h");
        assert!(out.contains("template <template <typename...> class C>\nvoid A<C>::run()"), "{out}");
        let out = implemented(&mut p, "a.h", "reset", "a.h");
        assert!(out.contains("template <typename T, const size_t _1>\nvoid B<T, _1>::reset()"), "{out}");
    }

    #[test]
    fn implement_qualifies_member_types_of_template_owners() {
        let h = "#pragma once\ntemplate <typename T>\nstruct Box {\n    using Val = T;\n    struct Node {};\n    Val get();\n    struct Node* head();\n    struct Inner {\n        Val deep();\n    };\n};\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", "#include \"a.h\"\n")], &["a.cpp"]);
        let out = implemented(&mut p, "a.h", "get", "a.h");
        assert!(out.contains("template <typename T>\ntypename Box<T>::Val Box<T>::get() {"), "{out}");
        let out = implemented(&mut p, "a.h", "head", "a.h");
        assert!(out.contains("template <typename T>\nstruct Box<T>::Node* Box<T>::head() {"), "{out}");
        let out = implemented(&mut p, "a.h", "deep", "a.h");
        assert!(out.contains("template <typename T>\ntypename Box<T>::Val Box<T>::Inner::deep() {"), "{out}");
    }

    #[test]
    fn goes_between_its_neighbours() {
        let cpp = "#include \"foo.h\"\n\nint Foo::a() {\n  return 1;\n}\n\nint Foo::c() {\n  return 3;\n}\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "b()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::a() {\n  return 1;\n}\n\nint Foo::b() {\n}\n\nint Foo::c() {\n  return 3;\n}\n");
    }

    #[test]
    fn goes_before_the_first_definition_and_after_its_comment_stays_attached() {
        let cpp = "#include \"foo.h\"\n\n// The second one.\nint Foo::b() {\n  return 2;\n}\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "a()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::a() {\n}\n\n// The second one.\nint Foo::b() {\n  return 2;\n}\n");
    }

    #[test]
    fn goes_after_the_last_definition() {
        let cpp = "#include \"foo.h\"\nint Foo::a() { return 1; }\nint Foo::b() { return 2; }\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "c()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\nint Foo::a() { return 1; }\nint Foo::b() { return 2; }\n\nint Foo::c() {\n}\n");
    }

    #[test]
    fn first_definition_goes_to_the_end_of_the_file_with_the_same_stem() {
        let cpp = "#include \"foo.h\"\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp), ("other.cpp", "#include \"foo.h\"\n")], &["foo.cpp", "other.cpp"]);
        let out = applied(&mut p, "foo.h", "b()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::b() {\n}\n");
    }

    #[test]
    fn goes_inside_the_matching_namespace_block_without_its_qualifier() {
        let h = "#pragma once\nnamespace ns {\nclass Foo {\npublic:\n  void a();\n  void b();\n};\n}\n";
        let cpp = "#include \"foo.h\"\n\nnamespace ns {\n\nvoid Foo::a() {\n}\n\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "b()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nnamespace ns {\n\nvoid Foo::a() {\n}\n\nvoid Foo::b() {\n}\n\n}\n");

        // With nothing implemented yet it still lands inside the block.
        let cpp = "#include \"foo.h\"\n\nnamespace ns {\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "a()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nnamespace ns {\nvoid Foo::a() {\n}\n}\n");
    }

    #[test]
    fn global_level_definitions_use_the_full_qualifier() {
        let h = "#pragma once\nnamespace ns {\nclass Foo {\npublic:\n  void a();\n};\n}\n";
        let cpp = "#include \"foo.h\"\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "a()", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nvoid ns::Foo::a() {\n}\n");
    }

    #[test]
    fn specifiers_defaults_and_overrides_are_dropped_but_const_stays() {
        let h = "#pragma once\nstruct Base { virtual int get(int x) const; };\nclass Foo : public Base {\npublic:\n  [[nodiscard]] virtual int get(int x) const noexcept override;\n  static int make(int a, int b = 2, const char* s = \"x,y\");\n  explicit Foo(int a = 3);\n  ~Foo();\n  bool operator==(const Foo& o) const;\n};\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", "#include \"foo.h\"\n")], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "get(int x) const noexcept", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::get(int x) const noexcept {\n}\n");
        let out = applied(&mut p, "foo.h", "make", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::make(int a, int b, const char* s) {\n}\n");
        let out = applied(&mut p, "foo.h", "Foo(int a", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nFoo::Foo(int a) {\n}\n");
        let out = applied(&mut p, "foo.h", "~Foo", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nFoo::~Foo() {\n}\n");
        let out = applied(&mut p, "foo.h", "operator==", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nbool Foo::operator==(const Foo& o) const {\n}\n");
    }

    #[test]
    fn nested_types_in_the_return_type_are_qualified() {
        let h = "#pragma once\nclass Foo {\npublic:\n  struct Inner { int v; };\n  Inner make();\n  const Inner& ref(Inner i);\n};\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", "#include \"foo.h\"\n")], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "make", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nFoo::Inner Foo::make() {\n}\n");
        let out = applied(&mut p, "foo.h", "ref", 0, "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nconst Foo::Inner& Foo::ref(Inner i) {\n}\n");
    }

    #[test]
    fn template_classes_are_implemented_after_the_class_in_the_header() {
        let h = "#pragma once\ntemplate <typename T, int N = 4>\nclass Box {\npublic:\n  T get(int i) const;\n  template <class U>\n  void put(U u);\n};\n";
        let mut p = Project::new(&[("box.h", h), ("a.cpp", "#include \"box.h\"\n")], &["a.cpp"]);
        let out = applied(&mut p, "box.h", "get", 0, "box.h");
        assert_eq!(out, format!("{h}\ntemplate <typename T, int N>\nT Box<T, N>::get(int i) const {{\n}}\n").replace("};\n\ntemplate", "};\n\ntemplate"));
        let out = applied(&mut p, "box.h", "put", 0, "box.h");
        assert_eq!(out, format!("{h}\ntemplate <typename T, int N>\ntemplate <class U>\nvoid Box<T, N>::put(U u) {{\n}}\n"));
    }

    #[test]
    fn classes_declared_in_a_source_file_are_implemented_there() {
        let cpp = "namespace {\nclass Local {\npublic:\n  int x();\n  int y();\n};\n}\n\nint Local::x() { return 1; }\n";
        let mut p = Project::new(&[("a.cpp", cpp)], &["a.cpp"]);
        let out = applied(&mut p, "a.cpp", "y()", 0, "a.cpp");
        assert_eq!(out, format!("{cpp}\nint Local::y() {{\n}}\n").replace("}\n\nint", "}\n\nint"));
    }

    #[test]
    fn free_functions_follow_their_declaration_order() {
        let h = "#pragma once\nnamespace ns {\nint first(int a);\nint second(int a);\nint third(int a);\n}\n";
        let cpp = "#include \"util.h\"\n\nnamespace ns {\n\nint first(int a) { return a; }\n\nint third(int a) { return a; }\n\n}\n";
        let mut p = Project::new(&[("util.h", h), ("util.cpp", cpp)], &["util.cpp"]);
        let out = applied(&mut p, "util.h", "second", 0, "util.cpp");
        assert_eq!(out, "#include \"util.h\"\n\nnamespace ns {\n\nint first(int a) { return a; }\n\nint second(int a) {\n}\n\nint third(int a) { return a; }\n\n}\n");
    }

    #[test]
    fn follows_the_brace_style_of_its_neighbour() {
        let cpp = "#include \"foo.h\"\n\nint Foo::a()\n{\n  return 1;\n}\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp)], &["foo.cpp"]);
        let out = applied(&mut p, "foo.h", "b()", 0, "foo.cpp");
        assert!(out.contains("int Foo::b()\n{\n}\n"), "{out}");
    }

    #[test]
    fn nothing_is_offered_where_there_is_nothing_to_implement() {
        let h = "#pragma once\nclass Foo {\npublic:\n  int done();\n  int body() { return 1; }\n  virtual int pure() = 0;\n  Foo(const Foo&) = delete;\n  constexpr int cx() const;\n  int field;\n};\n";
        let cpp = "#include \"foo.h\"\nint Foo::done() { return 0; }\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", cpp)], &["foo.cpp"]);
        for needle in ["done", "pure", "Foo(const", "cx", "field"] {
            assert!(actions(&mut p, "foo.h", needle, 0).is_empty(), "{needle}");
        }
    }

    #[test]
    fn all_missing_members_are_added_in_header_order() {
        let cpp = "#include \"foo.h\"\n\nint Foo::b() { return 2; }\n";
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", cpp)], &["foo.cpp"]);
        let acts = actions(&mut p, "foo.h", "Foo {", 0);
        assert_eq!(acts.len(), 1);
        assert!(acts[0]["title"].as_str().unwrap().contains("2 missing"), "{}", acts[0]["title"]);
        let out = edit_result(&p, &acts[0], "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::a() {\n}\n\nint Foo::b() { return 2; }\n\nint Foo::c() {\n}\n");
    }

    #[test]
    fn all_missing_members_of_an_unimplemented_class_keep_header_order() {
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", "#include \"foo.h\"\n")], &["foo.cpp"]);
        let acts = actions(&mut p, "foo.h", "Foo {", 0);
        let out = edit_result(&p, &acts[0], "foo.cpp");
        assert_eq!(out, "#include \"foo.h\"\n\nint Foo::a() {\n}\n\nint Foo::b() {\n}\n\nint Foo::c() {\n}\n");
    }

    #[test]
    fn works_on_unsaved_edits() {
        let mut p = Project::new(&[("foo.h", H), ("foo.cpp", "#include \"foo.h\"\n")], &["foo.cpp"]);
        let path = format!("{}/foo.h", p.root);
        let edited = H.replace("int c();", "int c();\n  int d();");
        p.client.open(&path, H);
        p.client.change(&path, &edited);
        let pos = pos_of(&edited, "d()", 0);
        let r = p.client.request("textDocument/codeAction", json!({"textDocument": {"uri": p.uri("foo.h")}, "range": {"start": pos, "end": pos}, "context": {"diagnostics": []}}));
        let acts = r["result"].as_array().unwrap();
        assert_eq!(acts.len(), 1);
        assert!(acts[0]["edit"]["changes"].as_object().unwrap().keys().any(|k| k.ends_with("foo.cpp")));
    }
}
mod add_include {
    use super::*;

    fn fixes(p: &mut Project, file: &str, needle: &str) -> Vec<(String, String)> {
        let text = p.text(file);
        let pos = pos_of(&text, needle, 0);
        let r = p.client.request("textDocument/codeAction", json!({"textDocument": {"uri": p.uri(file)}, "range": {"start": pos, "end": pos}, "context": {"diagnostics": []}}));
        let uri = path_to_uri(&format!("{}/{file}", p.root));
        r["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["title"].as_str().unwrap().starts_with("Add #include"))
            .map(|a| {
                let e = &a["edit"]["changes"][uri.as_str()][0];
                let li = LineIndex::new(&text);
                let at = position_to_offset(&text, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
                let mut out = text.clone();
                out.insert_str(at, e["newText"].as_str().unwrap());
                (a["title"].as_str().unwrap().to_string(), out)
            })
            .collect()
    }

    const W: &str = "#pragma once\nstruct Widget { int n; };\n";
    const OTHER: &str = "#include \"widget.h\"\nWidget w;\n";

    #[test]
    fn inserts_in_sorted_position() {
        let main = "#include \"a.h\"\n#include \"z.h\"\n\nint f() { Widget w; return w.n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("a.h", "#pragma once\n"), ("z.h", "#pragma once\n"), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        let f = fixes(&mut p, "main.cpp", "Widget w");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].0, "Add #include \"widget.h\"");
        assert_eq!(f[0].1, "#include \"a.h\"\n#include \"widget.h\"\n#include \"z.h\"\n\nint f() { Widget w; return w.n; }\n");
    }

    #[test]
    fn appends_after_the_last_include() {
        let main = "#include \"a.h\"\n\nint f() { Widget w; return w.n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("a.h", "#pragma once\n"), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        let f = fixes(&mut p, "main.cpp", "Widget w");
        assert_eq!(f[0].1, "#include \"a.h\"\n#include \"widget.h\"\n\nint f() { Widget w; return w.n; }\n");
    }

    #[test]
    fn nothing_when_already_included_directly_or_transitively() {
        let direct = "#include \"widget.h\"\nint f() { Widget w; return w.n; }\n";
        let via = "#include \"wrap.h\"\nint f() { Widget w; return w.n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("wrap.h", "#pragma once\n#include \"widget.h\"\n"), ("d.cpp", direct), ("v.cpp", via)], &["d.cpp", "v.cpp"]);
        assert!(fixes(&mut p, "d.cpp", "Widget w").is_empty());
        assert!(fixes(&mut p, "v.cpp", "Widget w").is_empty());
    }

    #[test]
    fn nothing_for_locals_members_and_same_file_symbols() {
        let main = "struct Own { int n; };\nint f() { Own o; int n = o.n; return n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        assert!(fixes(&mut p, "main.cpp", "Own o").is_empty());
        assert!(fixes(&mut p, "main.cpp", "n = o").is_empty());
        assert!(fixes(&mut p, "main.cpp", "n; };").is_empty());
    }

    #[test]
    fn no_includes_goes_after_pragma_once() {
        let main_h = "#pragma once\nstruct User { Widget w; };\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("user.h", main_h), ("user.cpp", "#include \"user.h\"\n")], &["other.cpp", "user.cpp"]);
        let f = fixes(&mut p, "user.h", "Widget w");
        assert_eq!(f[0].1, "#pragma once\n\n#include \"widget.h\"\nstruct User { Widget w; };\n");
    }

    #[test]
    fn no_includes_and_no_guard_goes_on_top() {
        let main = "int f() { Widget w; return w.n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        let f = fixes(&mut p, "main.cpp", "Widget w");
        assert_eq!(f[0].1, "#include \"widget.h\"\n\nint f() { Widget w; return w.n; }\n");
    }

    #[test]
    fn local_ifndef_block_does_not_unbalance_conditionals() {
        let main = "#ifndef NOMINMAX\n#define NOMINMAX\n#endif\n#ifdef _WIN32\n#include <windows.h>\n#endif\nWidget* w;\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", main)], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert_eq!(f.len(), 1);
        let out = &f[0].1;
        let inc = out.find("#include \"widget.h\"").unwrap();
        let first_endif = out.find("#endif").unwrap();
        assert!(inc > first_endif && inc < out.find("#ifdef _WIN32").unwrap(), "{out}");
    }

    #[test]
    fn goes_below_a_leading_banner_comment() {
        let main = "// Copyright 2026 Corp\n// All rights reserved.\n\nWidget* w;\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", main)], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert_eq!(f[0].1, "// Copyright 2026 Corp\n// All rights reserved.\n\n#include \"widget.h\"\n\nWidget* w;\n");
        let main = "/* SPDX-License-Identifier: MIT\n * more */\nWidget* w;\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", main)], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert!(f[0].1.starts_with("/* SPDX-License-Identifier: MIT\n * more */\n"), "{}", f[0].1);
        assert!(f[0].1.contains("#include \"widget.h\"\n"), "{}", f[0].1);
    }

    #[test]
    fn uses_unsaved_text() {
        let main = "int f() { return 0; }\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        let path = format!("{}/main.cpp", p.root);
        p.client.open(&path, main);
        let edited = "#include \"widget.h\"\nint f() { return 0; }\n";
        p.client.change(&path, edited);
        assert!(fixes(&mut p, "main.cpp", "return").is_empty());
    }

    #[test]
    fn angle_includes_are_sorted_with_angle_includes() {
        let main = "#include <vector>\n#include <string>\n\nint f() { Widget w; return w.n; }\n";
        let mut p = Project::with_args(&[("sys/widget.h", W), ("other.cpp", "#include <widget.h>\nWidget w;\n"), ("main.cpp", main)], &["other.cpp", "main.cpp"], &["-isystem", "{root}/sys"]);
        let f = fixes(&mut p, "main.cpp", "Widget w");
        assert_eq!(f[0].0, "Add #include <widget.h>");
        assert_eq!(f[0].1, "#include <vector>\n#include <string>\n#include <widget.h>\n\nint f() { Widget w; return w.n; }\n");
    }

    #[test]
    fn leading_define_with_continuation_lines() {
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", "#define CHECK(x) \\\n    do { x; } while (0)\nWidget* w;\n")], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert_eq!(f[0].1, "#define CHECK(x) \\\n    do { x; } while (0)\n\n#include \"widget.h\"\n\nWidget* w;\n");
    }

    #[test]
    fn includes_inside_block_comments_are_ignored() {
        let main = "/*\n#include \"z.h\"\n*/\nWidget* w;\n";
        let mut p = Project::new(&[("widget.h", W), ("z.h", "#pragma once\n"), ("other.cpp", OTHER), ("a.cpp", main)], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        let out = &f[0].1;
        let at = out.find("#include \"widget.h\"").unwrap();
        assert!(at >= out.find("*/").unwrap(), "{out}");
    }

    #[test]
    fn include_dir_with_dotdot_is_normalized() {
        let mut p = Project::with_args(&[("include/widget.h", W), ("other.cpp", "#include \"include/widget.h\"\nWidget w;\n"), ("a.cpp", "Widget* w;\n")], &["other.cpp", "a.cpp"], &["-I{root}/build/../include"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert_eq!(f[0].0, "Add #include \"widget.h\"");
    }

    #[test]
    fn mixed_styles_sort_separately() {
        let main = "#include <zlib.h>\n#include \"a.h\"\n#include \"z.h\"\n\nint f() { Widget w; return w.n; }\n";
        let mut p = Project::new(&[("widget.h", W), ("a.h", "#pragma once\n"), ("z.h", "#pragma once\n"), ("zlib.h", "#pragma once\n"), ("other.cpp", OTHER), ("main.cpp", main)], &["other.cpp", "main.cpp"]);
        let f = fixes(&mut p, "main.cpp", "Widget w");
        assert_eq!(f[0].1, "#include <zlib.h>\n#include \"a.h\"\n#include \"widget.h\"\n#include \"z.h\"\n\nint f() { Widget w; return w.n; }\n");
    }

    #[test]
    fn if_not_defined_guard_is_a_guard() {
        let h = "#if !defined(USER_H)\n#define USER_H\nstruct User { Widget w; };\n#endif\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("user.h", h), ("user.cpp", "#include \"user.h\"\n")], &["other.cpp", "user.cpp"]);
        let f = fixes(&mut p, "user.h", "Widget w");
        assert_eq!(f[0].1, "#if !defined(USER_H)\n#define USER_H\n\n#include \"widget.h\"\nstruct User { Widget w; };\n#endif\n");
    }

    #[test]
    fn ifndef_with_else_is_not_a_guard() {
        let main = "#ifndef ALT\n#define ALT\nWidget* w;\n#else\nint b;\n#endif\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", main)], &["other.cpp", "a.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert!(f[0].1.starts_with("#include \"widget.h\"\n\n#ifndef ALT\n"), "{}", f[0].1);
    }

    #[test]
    fn pragma_once_with_a_trailing_comment() {
        let h = "#pragma once // guard\nstruct User { Widget w; };\n";
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("user.h", h), ("user.cpp", "#include \"user.h\"\n")], &["other.cpp", "user.cpp"]);
        let f = fixes(&mut p, "user.h", "Widget w");
        assert_eq!(f[0].1, "#pragma once // guard\n\n#include \"widget.h\"\nstruct User { Widget w; };\n");
    }

    #[test]
    fn goes_below_leading_defines_across_blank_and_comment_lines() {
        let mut p = Project::new(&[("widget.h", W), ("other.cpp", OTHER), ("a.cpp", "#define A\n\n#define B\nWidget* w;\n"), ("b.cpp", "// Note\n#define NOMINMAX\nWidget* w;\n")], &["other.cpp", "a.cpp", "b.cpp"]);
        let f = fixes(&mut p, "a.cpp", "Widget*");
        assert_eq!(f[0].1, "#define A\n\n#define B\n\n#include \"widget.h\"\n\nWidget* w;\n");
        let f = fixes(&mut p, "b.cpp", "Widget*");
        assert_eq!(f[0].1, "// Note\n#define NOMINMAX\n\n#include \"widget.h\"\n\nWidget* w;\n");
    }
}
mod document_highlight {
    use super::*;

    fn highlights(p: &mut Project, file: &str, needle: &str, nth: usize) -> Vec<(u64, u64)> {
        let text = p.text(file);
        let pos = pos_of(&text, needle, nth);
        let r = p.client.request("textDocument/documentHighlight", json!({"textDocument": {"uri": p.uri(file)}, "position": pos}));
        let mut v: Vec<(u64, u64)> = r["result"].as_array().cloned().unwrap_or_default().iter().map(|h| (h["range"]["start"]["line"].as_u64().unwrap(), h["range"]["start"]["character"].as_u64().unwrap())).collect();
        v.sort();
        v
    }

    const H: &str = "#pragma once\nstruct Box {\n  int size() const;\n  int other() const;\n};\n";
    const CPP: &str = "#include \"box.h\"\nint Box::size() const { return 1; }\nint Box::other() const { return size() + 2; }\nint use(Box& b) {\n  // size() in a comment\n  const char* s = \"size\";\n  return b.size() + b.other();\n}\n";

    #[test]
    fn marks_every_use_of_a_member_in_this_file_only() {
        let mut p = Project::new(&[("box.h", H), ("box.cpp", CPP)], &["box.cpp"]);
        let got = highlights(&mut p, "box.cpp", "size() const", 0);
        assert_eq!(got, vec![(1, 9), (2, 32), (6, 11)]);
        // The declaration in the header is not part of this file's answer.
        assert_eq!(highlights(&mut p, "box.h", "size", 0), vec![(2, 6)]);
    }

    #[test]
    fn does_not_mix_up_other_symbols_with_the_same_spelling() {
        let src = "struct A { int n; };\nstruct B { int n; };\nint f(A& a, B& b) { return a.n + b.n; }\n";
        let mut p = Project::new(&[("m.cpp", src)], &["m.cpp"]);
        assert_eq!(highlights(&mut p, "m.cpp", "n; };", 0), vec![(0, 15), (2, 29)]);
    }

    #[test]
    fn locals_and_parameters() {
        let src = "int f(int total) {\n  int x = total;\n  { int total = 3; x += total; }\n  return x + total;\n}\n";
        let mut p = Project::new(&[("m.cpp", src)], &["m.cpp"]);
        assert_eq!(highlights(&mut p, "m.cpp", "total)", 0), vec![(0, 10), (1, 10), (3, 13)]);
    }

    #[test]
    fn follows_unsaved_edits() {
        let mut p = Project::new(&[("box.h", H), ("box.cpp", CPP)], &["box.cpp"]);
        let path = format!("{}/box.cpp", p.root);
        p.client.open(&path, CPP);
        let edited = format!("// new first line\n{CPP}");
        p.client.change(&path, &edited);
        let pos = pos_of(&edited, "size() const", 0);
        let r = p.client.request("textDocument/documentHighlight", json!({"textDocument": {"uri": p.uri("box.cpp")}, "position": pos}));
        let mut got: Vec<(u64, u64)> = r["result"].as_array().unwrap().iter().map(|h| (h["range"]["start"]["line"].as_u64().unwrap(), h["range"]["start"]["character"].as_u64().unwrap())).collect();
        got.sort();
        assert_eq!(got, vec![(2, 9), (3, 32), (7, 11)]);
    }

    #[test]
    fn nothing_on_whitespace_or_unknown_names() {
        let src = "int f() { return mystery(1); }\n";
        let mut p = Project::new(&[("m.cpp", src)], &["m.cpp"]);
        assert!(highlights(&mut p, "m.cpp", "mystery", 0).is_empty());
    }
}
mod override_pure {
    use super::*;

    fn apply(p: &mut Project, file: &str, needle: &str) -> Option<(String, String)> {
        let text = p.text(file);
        let pos = pos_of(&text, needle, 0);
        let r = p.client.request("textDocument/codeAction", json!({"textDocument": {"uri": p.uri(file)}, "range": {"start": pos, "end": pos}, "context": {"diagnostics": []}}));
        let acts = r["result"].as_array().unwrap();
        let a = acts.iter().find(|a| a["title"].as_str().unwrap().contains("pure virtual"))?;
        let uri = path_to_uri(&format!("{}/{file}", p.root));
        let e = &a["edit"]["changes"][uri.as_str()][0];
        let li = LineIndex::new(&text);
        let at = position_to_offset(&text, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
        let mut out = text.clone();
        out.insert_str(at, e["newText"].as_str().unwrap());
        Some((a["title"].as_str().unwrap().to_string(), out))
    }

    const BASE: &str = "#pragma once\nstruct Shape {\n  virtual ~Shape() = default;\n  virtual double area() const = 0;\n  [[nodiscard]] virtual int sides(int hint = 3) const noexcept = 0;\n  virtual void name();\n};\n";

    #[test]
    fn adds_all_pure_virtuals_at_the_end_of_the_class() {
        let d = "#include \"shape.h\"\nstruct Sq : Shape {\n  int x;\n};\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        let (title, out) = apply(&mut p, "sq.cpp", "Sq : Shape").unwrap();
        assert_eq!(title, "Implement 2 pure virtual methods");
        assert_eq!(out, "#include \"shape.h\"\nstruct Sq : Shape {\n  int x;\n  double area() const override;\n  int sides(int hint = 3) const noexcept override;\n};\n");
    }

    #[test]
    fn skips_the_ones_already_overridden() {
        let d = "#include \"shape.h\"\nstruct Sq : Shape {\n  double area() const override;\n};\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        let (title, out) = apply(&mut p, "sq.cpp", "Sq : Shape").unwrap();
        assert_eq!(title, "Implement 1 pure virtual method");
        assert!(out.contains("  int sides(int hint = 3) const noexcept override;\n};"));
    }

    #[test]
    fn opens_a_public_section_in_a_class() {
        let d = "#include \"shape.h\"\nclass Sq : public Shape {\n  int x;\n};\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        let (_, out) = apply(&mut p, "sq.cpp", "Sq : public").unwrap();
        assert!(out.contains("  int x;\npublic:\n  double area() const override;"), "{out}");
    }

    #[test]
    fn counts_overrides_made_by_an_intermediate_base() {
        let mid = "#pragma once\n#include \"shape.h\"\nstruct Mid : Shape {\n  double area() const override;\n};\n";
        let d = "#include \"mid.h\"\nstruct Sq : Mid {\n  int x;\n};\n";
        let mut p = Project::new(&[("shape.h", BASE), ("mid.h", mid), ("sq.cpp", d)], &["sq.cpp"]);
        let (title, out) = apply(&mut p, "sq.cpp", "Sq : Mid").unwrap();
        assert_eq!(title, "Implement 1 pure virtual method");
        assert!(out.contains("sides") && !out.contains("area"));
    }

    #[test]
    fn nothing_when_everything_is_implemented_or_there_is_no_base() {
        let d = "#include \"shape.h\"\nstruct Sq : Shape {\n  double area() const override;\n  int sides(int hint = 3) const noexcept override;\n};\nstruct Plain { int y; };\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        assert!(apply(&mut p, "sq.cpp", "double area").is_none());
        assert!(apply(&mut p, "sq.cpp", "int y").is_none());
    }

    #[test]
    fn reabstracted_virtual_is_offered_again() {
        let d = "struct A { virtual void f() {} };\nstruct B : A { void f() override = 0; };\nstruct C : B {\n  int x;\n};\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        let (_, out) = apply(&mut p, "a.cpp", "C : B").unwrap();
        assert!(out.contains("  int x;\n  void f() override;\n};"), "{out}");
    }

    #[test]
    fn template_base_is_substituted() {
        let d = "template <typename T>\nstruct Sink { virtual void send(T v) = 0; };\nstruct ByteSink : Sink<char> {\n  int x;\n};\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        let (_, out) = apply(&mut p, "a.cpp", "ByteSink :").unwrap();
        assert!(out.contains("  void send(char v) override;\n};"), "{out}");
    }

    #[test]
    fn brace_in_trailing_comment_and_diamond() {
        let d = "struct A { virtual void f() = 0; };\nstruct B1 : A {};\nstruct B2 : A {};\nstruct D : B1, B2 {\n  int x; }; // closes }\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        let (title, out) = apply(&mut p, "a.cpp", "D : B1").unwrap();
        assert_eq!(title, "Implement 1 pure virtual method");
        assert_eq!(out.matches("void f() override;").count(), 1, "{out}");
        assert!(out.contains("}; // closes }"), "{out}");
    }

    #[test]
    fn braces_after_the_class_body_are_not_its_end() {
        let d = "#include \"shape.h\"\nstruct Sq : Shape {} sq{};\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        let (_, out) = apply(&mut p, "sq.cpp", "Sq :").unwrap();
        assert!(out.starts_with("#include \"shape.h\"\nstruct Sq : Shape {\n    double area() const override;\n    int sides(int hint = 3) const noexcept override;\n} sq{};"), "{out}");
    }

    #[test]
    fn template_arguments_that_cannot_be_spliced_are_skipped() {
        let sink = "template <typename T, typename U = T>\nstruct Sink { virtual void put(const T& v) = 0; virtual void two(U u) = 0; };\n";
        let d = format!("{sink}struct P : Sink<int*> {{\n  int x;\n}};\n");
        let mut p = Project::new(&[("a.cpp", d.as_str())], &["a.cpp"]);
        let (_, out) = apply(&mut p, "a.cpp", "P : Sink").unwrap();
        assert!(!out.contains("void put(const int"), "{out}");
        assert!(out.contains("  void two(int* u) override;\n};") && !out.contains("put(const int"), "{out}");
        let d = format!("{sink}struct Q : Sink<char> {{\n  int x;\n}};\n");
        let mut p = Project::new(&[("a.cpp", d.as_str())], &["a.cpp"]);
        let (_, out) = apply(&mut p, "a.cpp", "Q : Sink").unwrap();
        assert!(out.contains("  void put(const char& v) override;\n  void two(char u) override;\n};"), "{out}");
    }

    #[test]
    fn nested_class_of_a_template_is_skipped() {
        let d = "template <typename T>\nstruct Outer { struct Sink { virtual void send(T v) = 0; }; };\nstruct P : Outer<char>::Sink {\n  int x;\n};\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        assert!(apply(&mut p, "a.cpp", "int x").is_none());
    }

    #[test]
    fn no_duplicate_when_the_override_lacks_the_keyword() {
        let d = "template <typename T>\nstruct Sink { virtual void send(T v) = 0; };\nstruct B : Sink<char> {\n  void send(char v);\n};\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        assert!(apply(&mut p, "a.cpp", "void send(char").is_none());
    }

    #[test]
    fn empty_template_argument_does_not_panic() {
        let d = "template<class T, class U=int> struct Base { virtual T f()=0; };\nstruct Derived : Base<int, > {\n  int x;\n};\n";
        let mut p = Project::new(&[("a.cpp", d)], &["a.cpp"]);
        if let Some((_, out)) = apply(&mut p, "a.cpp", "int x") {
            assert!(!out.contains("<int, >") || out.contains("override;"), "{out}");
        }
    }

    #[test]
    fn one_line_class() {
        let d = "#include \"shape.h\"\nstruct Sq : Shape { };\n";
        let mut p = Project::new(&[("shape.h", BASE), ("sq.cpp", d)], &["sq.cpp"]);
        let (_, out) = apply(&mut p, "sq.cpp", "Sq :").unwrap();
        assert!(out.starts_with("#include \"shape.h\"\nstruct Sq : Shape { \n    double area() const override;\n    int sides(int hint = 3) const noexcept override;\n};"), "{out}");
    }
}
mod switch_source_header {
    use super::*;

    fn switch(p: &mut Project, file: &str) -> Option<String> {
        let r = p.client.request("textDocument/switchSourceHeader", json!({"textDocument": {"uri": p.uri(file)}}));
        r["result"].as_str().map(|u| u.rsplit('/').next().unwrap().to_string())
    }

    #[test]
    fn pairs_by_name_both_ways() {
        let mut p = Project::new(&[("foo.h", "#pragma once\nint foo();\n"), ("foo.cpp", "#include \"foo.h\"\nint foo() { return 1; }\n")], &["foo.cpp"]);
        assert_eq!(switch(&mut p, "foo.h").as_deref(), Some("foo.cpp"));
        assert_eq!(switch(&mut p, "foo.cpp").as_deref(), Some("foo.h"));
    }

    #[test]
    fn follows_the_definitions_when_names_differ() {
        let h = "#pragma once\nstruct Widget { int size() const; };\n";
        let c = "#include \"widget.h\"\nint Widget::size() const { return 1; }\n";
        let mut p = Project::new(&[("widget.h", h), ("impl_stuff.cpp", c)], &["impl_stuff.cpp"]);
        assert_eq!(switch(&mut p, "widget.h").as_deref(), Some("impl_stuff.cpp"));
        assert_eq!(switch(&mut p, "impl_stuff.cpp").as_deref(), Some("widget.h"));
    }

    #[test]
    fn picks_own_header_among_many_includes() {
        let mut p = Project::new(&[("a.h", "#pragma once\n"), ("b.h", "#pragma once\nint b();\n"), ("b.cpp", "#include \"a.h\"\n#include \"b.h\"\nint b() { return 0; }\n")], &["b.cpp"]);
        assert_eq!(switch(&mut p, "b.cpp").as_deref(), Some("b.h"));
    }

    #[test]
    fn header_only_files_have_no_partner() {
        let mut p = Project::new(&[("util.h", "#pragma once\ninline int one() { return 1; }\n"), ("main.cpp", "#include \"util.h\"\nint main() { return one(); }\n")], &["main.cpp"]);
        assert_eq!(switch(&mut p, "util.h"), None);
    }
}
mod move_definition {
    use super::implement_action::{actions, edit_result};
    use super::*;

    /// Both files after applying the move action at `needle`.
    fn moved(p: &mut Project, at: &str, needle: &str, files: [&str; 2]) -> Option<[String; 2]> {
        let acts = actions(p, at, needle, 0);
        let a = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Move"))?;
        Some([edit_result(p, a, files[0]), edit_result(p, a, files[1])])
    }

    #[test]
    fn inline_method_goes_to_the_source_after_its_sibling() {
        let h = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b(int x = 1) const {\n    return x + 1;\n  }\n};\n";
        let c = "#include \"foo.h\"\nint Foo::a() { return 1; }\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let [h2, c2] = moved(&mut p, "foo.h", "b(int", ["foo.h", "foo.cpp"]).unwrap();
        assert_eq!(h2, "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b(int x = 1) const;\n};\n");
        assert_eq!(c2, "#include \"foo.h\"\nint Foo::a() { return 1; }\n\nint Foo::b(int x) const {\n  return x + 1;\n}\n");
    }

    #[test]
    fn constructor_keeps_its_initializer_list() {
        let h = "#pragma once\nclass Foo {\npublic:\n  Foo() : n{1}, m(2) { init(); }\n  void init();\n  int n, m;\n};\n";
        let c = "#include \"foo.h\"\nvoid Foo::init() {}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let [h2, c2] = moved(&mut p, "foo.h", "Foo()", ["foo.h", "foo.cpp"]).unwrap();
        assert!(h2.contains("  Foo();\n"), "{h2}");
        assert!(c2.contains("Foo::Foo() : n{1}, m(2) { init(); }"), "{c2}");
    }

    #[test]
    fn no_action_for_templates_constexpr_or_without_a_source_file() {
        let h = "#pragma once\ntemplate <class T> struct Box { T get() { return t; } T t; };\nclass Foo {\npublic:\n  constexpr int k() { return 1; }\n};\n";
        let mut p = Project::new(&[("foo.h", h), ("main.cpp", "#include \"foo.h\"\n")], &["main.cpp"]);
        assert!(moved(&mut p, "foo.h", "get()", ["foo.h", "main.cpp"]).is_none());
        assert!(moved(&mut p, "foo.h", "k()", ["foo.h", "main.cpp"]).is_none());
    }

    #[test]
    fn move_in_same_line_prefix_keeps_multiline_body_indentation() {
        let h = "#pragma once\nstruct Foo {\n    int add(int, int y = 1);\n};\n";
        let c = "#include \"a.h\"\nint keep = 1; int Foo::add(int a, int b) {\n    int s = a;\n    if (b) {\n        s += b;\n    }\n    return s;\n}\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, c2] = moved(&mut p, "a.cpp", "Foo::add", ["a.h", "a.cpp"]).unwrap();
        assert_eq!(h2, "#pragma once\nstruct Foo {\n    int add(int a, int b = 1) {\n        int s = a;\n        if (b) {\n            s += b;\n        }\n        return s;\n    }\n};\n");
        assert_eq!(c2, "#include \"a.h\"\nint keep = 1;\n");
    }

    #[test]
    fn move_in_header_comment_before_semicolon_is_not_carried() {
        let h = "#pragma once\nstruct Foo {\n    int f(int) const // fast\n    ;\n};\n";
        let c = "#include \"a.h\"\nint Foo::f(int x) const { return x; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::f", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("int f(int x) const { return x; }") && !h2.contains("//"), "{h2}");
    }

    #[test]
    fn move_in_unnamed_params_with_macros_qualifiers_and_function_types() {
        let h = "#pragma once\n#define IN\nstruct Bar {};\nstruct Foo {\n    void a(IN Bar);\n    void b(int* __restrict);\n    void c(std::function<void(int)>);\n    void d(std::function<void(int)> p);\n};\n";
        let c = "#include \"a.h\"\nvoid Foo::a(IN Bar q) { use(q); }\nvoid Foo::b(int* __restrict r) { use(r); }\nvoid Foo::c(std::function<void(int)> cb) { cb(1); }\nvoid Foo::d(std::function<void(int)> cb) { cb(1); }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::a", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("void a(IN Bar q) { use(q); }"), "{h2}");
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::b", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("void b(int* __restrict r) { use(r); }"), "{h2}");
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::c", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("void c(std::function<void(int)> cb) { cb(1); }"), "{h2}");
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::d", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("void d(std::function<void(int)> cb) { cb(1); }"), "{h2}");
    }

    #[test]
    fn move_in_comparison_then_greater_in_later_default() {
        let h = "#pragma once\nconstexpr int N = 0, M = 3;\nstruct S {\n    void f(bool a = N < 1, bool b = M > 2);\n};\n";
        let c = "#include \"a.h\"\nvoid S::f(bool a, bool b) { use(a, b); }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, _] = moved(&mut p, "a.cpp", "S::f", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("void f(bool a = N < 1, bool b = M > 2) { use(a, b); }"), "{h2}");
    }

    #[test]
    fn move_in_macro_qualified_unnamed_param_is_not_renamed_wrongly() {
        let h = "#pragma once\n#define MY_IN\nstruct Widget {};\nstruct S {\n    void sal(MY_IN Widget);\n};\n";
        let c = "#include \"a.h\"\nvoid S::sal(Widget w) { use(w); }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        if let Some([h2, _]) = moved(&mut p, "a.cpp", "S::sal", ["a.h", "a.cpp"]) {
            assert!(!h2.contains("sal(MY_IN w)"), "{h2}");
            assert!(h2.contains("sal(MY_IN Widget w) { use(w); }") || h2.contains("sal(Widget w) { use(w); }"), "{h2}");
        }
    }

    #[test]
    fn move_in_comparison_in_a_default_argument() {
        let h = "#pragma once\nconstexpr int K = 4;\nstruct S {\n    int f(bool b = K < 8, int m = 1);\n};\n";
        let c = "#include \"a.h\"\nint S::f(bool b, int m) { return m; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, _] = moved(&mut p, "a.cpp", "S::f", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("int f(bool b = K < 8, int m = 1) { return m; }"), "{h2}");
    }

    #[test]
    fn move_in_body_is_not_found_inside_decltype_or_noexcept() {
        let h = "#pragma once\nstruct P {};\nstruct S {\n    auto f() -> decltype(P{});\n    auto g(bool c) -> decltype(c ? 1 : 2);\n};\n";
        let c = "#include \"a.h\"\nauto S::f() -> decltype(P{}) { return P{}; }\nauto S::g(bool c) -> decltype(c ? 1 : 2) { return 1; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, c2] = moved(&mut p, "a.cpp", "S::f", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("auto f() -> decltype(P{}) { return P{}; }"), "{h2}");
        assert!(!c2.contains("S::f"), "{c2}");
        let [h2, _] = moved(&mut p, "a.cpp", "S::g", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("auto g(bool c) -> decltype(c ? 1 : 2) { return 1; }"), "{h2}");
    }

    #[test]
    fn move_in_function_try_block_keeps_its_handlers() {
        let h = "#pragma once\nstruct Foo { int m; Foo(int); };\n";
        let c = "#include \"a.h\"\nFoo::Foo(int v) try : m(v) { } catch (...) { }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        if let Some([h2, c2]) = moved(&mut p, "a.cpp", "Foo::Foo", ["a.h", "a.cpp"]) {
            assert!(h2.contains("catch") && !c2.contains("catch"), "{h2}\n{c2}");
        }
    }

    #[test]
    fn source_definition_moves_into_the_class() {
        let h = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b() const;\n};\n";
        let c = "#include \"foo.h\"\n\nint Foo::a() {\n  return 1;\n}\n\nint Foo::b() const {\n  int x = 2;\n  return x;\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let [h2, c2] = moved(&mut p, "foo.cpp", "Foo::b", ["foo.h", "foo.cpp"]).unwrap();
        assert_eq!(h2, "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b() const {\n    int x = 2;\n    return x;\n  }\n};\n");
        assert_eq!(c2, "#include \"foo.h\"\n\nint Foo::a() {\n  return 1;\n}\n");
    }

    #[test]
    fn move_in_merges_param_names_and_preserves_same_line_code() {
        let h = "#pragma once\nstruct Foo {\n    int add(int, int y = 1);\n};\n";
        let c = "#include \"a.h\"\nint keep = 1; int Foo::add(int a, int b) { return a + b; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, c2] = moved(&mut p, "a.cpp", "Foo::add", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("int add(int a, int b = 1) { return a + b; }"), "{h2}");
        assert!(c2.contains("int keep = 1;") && !c2.contains("Foo::add"), "{c2}");
    }

    #[test]
    fn move_in_renames_differing_header_names_and_keeps_ctor_init_list() {
        let h = "#pragma once\nstruct Foo { int m; Foo(int); int get(int x = 2) const; };\n";
        let c = "#include \"a.h\"\nFoo::Foo(int v) : m(v) {}\nint Foo::get(int y) const { return y; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let [h2, _] = moved(&mut p, "a.cpp", "Foo::Foo", ["a.h", "a.cpp"]).unwrap();
        assert!(h2.contains("Foo(int v) : m(v) {}"), "{h2}");
        let [h3, _] = moved(&mut p, "a.cpp", "Foo::get", ["a.h", "a.cpp"]).unwrap();
        assert!(h3.contains("int get(int y = 2) const { return y; }"), "{h3}");
    }

    #[test]
    fn source_definition_in_a_namespace_is_dedented() {
        let h = "#pragma once\nnamespace n {\nclass Foo {\npublic:\n  void f();\n};\n}\n";
        let c = "#include \"foo.h\"\nnamespace n {\n    void Foo::f() {\n        g();\n    }\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let [h2, c2] = moved(&mut p, "foo.cpp", "Foo::f", ["foo.h", "foo.cpp"]).unwrap();
        assert!(h2.contains("  void f() {\n      g();\n  }\n"), "{h2}");
        assert!(!c2.contains("Foo::f"), "{c2}");
    }
}

mod linkage_and_signatures {
    use super::*;

    fn locations(r: &Value) -> Vec<String> {
        let mut v: Vec<String> = r["result"].as_array().unwrap().iter().map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"])).collect();
        v.sort();
        v
    }

    fn request_at(p: &mut Project, method: &str, file: &str, needle: &str, nth: usize) -> Value {
        let text = p.text(file);
        let mut params = json!({"textDocument": {"uri": p.uri(file)}, "position": pos_of(&text, needle, nth)});
        if method == "textDocument/references" {
            params["context"] = json!({"includeDeclaration": true});
        }
        p.client.request(method, params)
    }

    #[test]
    fn unnamed_multiword_builtin_free_fn() {
        let h = "#pragma once\nvoid scale(unsigned int, long long);\n";
        let c = "#include \"a.h\"\nvoid scale(unsigned int x, long long y) { (void)x; (void)y; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let acts = implement_action::actions(&mut p, "a.h", "scale", 0);
        assert!(!acts.iter().any(|a| a["title"].as_str().is_some_and(|t| t.starts_with("Implement"))), "{acts:?}");
        let r = request_at(&mut p, "textDocument/prepareCallHierarchy", "a.h", "scale", 0);
        assert_eq!(r["result"][0]["uri"], p.uri("a.cpp"), "{r}");
    }

    #[test]
    fn unnamed_multiword_builtin_overload() {
        let h = "#pragma once\nstruct S {\n    int get(unsigned int);\n    int get(unsigned char);\n};\n";
        let c = "#include \"a.h\"\nint S::get(unsigned char) { return 2; }\nint S::get(unsigned int) { return 1; }\n";
        let mut p = Project::new(&[("a.h", h), ("a.cpp", c)], &["a.cpp"]);
        let r = request_at(&mut p, "textDocument/prepareCallHierarchy", "a.h", "get", 1);
        assert_eq!(r["result"][0]["selectionRange"]["start"]["line"], 1, "{r}");
    }

    #[test]
    fn static_functions_do_not_link_across_tus() {
        let a = "static int helper(int x);\nint use_a() { return helper(1); }\nstatic int helper(int x) { return x + 1; }\n";
        let b = "static int helper(int x) { return x + 2; }\nint use_b() { return helper(2); }\n";
        let mut p = Project::new(&[("a.cpp", a), ("b.cpp", b)], &["a.cpp", "b.cpp"]);
        let r = request_at(&mut p, "textDocument/references", "a.cpp", "helper", 0);
        let locs = locations(&r);
        assert!(!locs.is_empty() && locs.iter().all(|l| l.starts_with("a.cpp:")), "{locs:?}");
    }

    #[test]
    fn anon_namespace_functions_do_not_link_across_tus() {
        let a = "namespace { int local_fn(int x); }\nint ca() { return local_fn(1); }\nnamespace { int local_fn(int x) { return x; } }\n";
        let b = "namespace { int local_fn(int x) { return x * 2; } }\nint cb() { return local_fn(2); }\n";
        let mut p = Project::new(&[("a.cpp", a), ("b.cpp", b)], &["b.cpp", "a.cpp"]);
        let r = request_at(&mut p, "textDocument/references", "a.cpp", "local_fn", 0);
        let locs = locations(&r);
        assert!(!locs.is_empty() && locs.iter().all(|l| l.starts_with("a.cpp:")), "{locs:?}");
    }

    #[test]
    fn cross_tu_declaration_with_other_arity_is_not_linked() {
        let a = "int util(int x);\nint ua() { return util(1); }\n";
        let b = "int util(int x, int y) { return x + y; }\n";
        let mut p = Project::new(&[("a.cpp", a), ("b.cpp", b)], &["a.cpp", "b.cpp"]);
        let r = request_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "util", 0);
        assert_eq!(r["result"][0]["uri"], p.uri("a.cpp"), "{r}");
    }

    #[test]
    fn template_and_plain_overloads_stay_apart() {
        let h = "#pragma once\nint pick(int v);\ntemplate <typename T>\nint pick(T v);\n";
        let c = "#include \"p.h\"\ntemplate <typename T>\nint pick(T v) { return 1; }\n";
        let mut p = Project::new(&[("p.h", h), ("p.cpp", c)], &["p.cpp"]);
        let r = request_at(&mut p, "textDocument/prepareCallHierarchy", "p.h", "pick", 0);
        assert_eq!(r["result"][0]["uri"], p.uri("p.h"), "{r}");
    }

    #[test]
    fn same_named_anon_namespace_overloads_resolve_per_tu() {
        let a = "namespace { int f(int x) { return x; } }\nint ua() { return f(1); }\n";
        let b = "namespace { int f(int x, int y = 0) { return x + y; } }\nint ub() { return f(1); }\n";
        let mut p = Project::new(&[("a.cpp", a), ("b.cpp", b)], &["a.cpp", "b.cpp"]);
        let r = request_at(&mut p, "textDocument/definition", "b.cpp", "f(1)", 0);
        assert_eq!(locations(&r), ["b.cpp:0"]);
        let text = p.text("b.cpp");
        let r = p.client.request("textDocument/rename", json!({"textDocument": {"uri": p.uri("b.cpp")}, "position": pos_of(&text, "f(1)", 0), "newName": "g"}));
        let changes = r["result"]["changes"].as_object().unwrap_or_else(|| panic!("{r}"));
        assert_eq!(changes.len(), 1, "{r}");
        assert!(changes.contains_key(p.uri("b.cpp").as_str().unwrap()), "{r}");
    }

    #[test]
    fn enumerators_in_anon_namespaces_stay_in_their_tu() {
        let a = "int ua() { return K; }\n";
        let b = "namespace { enum { K = 2 }; }\nint ub() { return K; }\n";
        let mut p = Project::new(&[("a.cpp", a), ("b.cpp", b)], &["a.cpp", "b.cpp"]);
        let r = request_at(&mut p, "textDocument/definition", "a.cpp", "K", 0);
        assert!(locations(&r).is_empty(), "{:?}", locations(&r));
        let r = request_at(&mut p, "textDocument/definition", "b.cpp", "K", 1);
        assert_eq!(locations(&r), ["b.cpp:0"]);
    }

    #[test]
    fn template_free_function_links_decl_and_def() {
        let h = "#pragma once\ntemplate <typename T>\nT twice(T v);\n";
        let c = "#include \"t.h\"\ntemplate <typename T>\nT twice(T v) { return v + v; }\nint run() { return twice(3); }\n";
        let mut p = Project::new(&[("t.h", h), ("t.cpp", c)], &["t.cpp"]);
        let r = request_at(&mut p, "textDocument/references", "t.h", "twice", 0);
        assert!(locations(&r).len() >= 3, "{:?}", locations(&r));
    }
}

mod ctor_refs {
    use super::*;

    fn locs(r: &Value) -> Vec<String> {
        let arr = if r["result"].is_array() {
            r["result"].as_array().unwrap().clone()
        } else if r["result"].is_object() {
            vec![r["result"].clone()]
        } else {
            Vec::new()
        };
        let mut v: Vec<String> = arr
            .into_iter()
            .map(|l| format!("{}:{}", l["uri"].as_str().unwrap().rsplit('/').next().unwrap(), l["range"]["start"]["line"]))
            .collect();
        v.sort();
        v
    }

    fn req_at(p: &mut Project, method: &str, file: &str, needle: &str, nth: usize) -> Value {
        let text = p.text(file);
        let mut params = json!({"textDocument": {"uri": p.uri(file)}, "position": pos_of(&text, needle, nth)});
        if method == "textDocument/references" {
            params["context"] = json!({"includeDeclaration": true});
        }
        p.client.request(method, params)
    }

    fn req_at_ctx(p: &mut Project, method: &str, file: &str, needle: &str, nth: usize, ctx: Value) -> Value {
        let text = p.text(file);
        let params = json!({"textDocument": {"uri": p.uri(file)}, "position": pos_of(&text, needle, nth), "context": ctx});
        p.client.request(method, params)
    }

    #[test]
    fn ctor_and_dtor_definition_and_declaration() {
        let h = concat!(
            "#pragma once\n",                           // 0
            "struct Base { Base(int b); };\n",          // 1
            "struct Other {};\n",                       // 2
            "struct Pod { int x; int y; };\n",          // 3
            "struct Widget : Base {\n",                 // 4
            "  Widget();\n",                            // 5
            "  explicit Widget(int x);\n",              // 6
            "  Widget(const char* s);\n",               // 7
            "  ~Widget();\n",                           // 8
            "};\n",                                     // 9
            "using WAlias = Widget;\n",                 // 10
            "struct Explicit {\n",                      // 11
            "  explicit Explicit(int a) {}\n",          // 12
            "  Explicit(double d) {}\n",                // 13
            "};\n",                                     // 14
            "template <class T> struct Box {\n",        // 15
            "  Box(T v) {}\n",                          // 16
            "  Box(const char* s) {}\n",                // 17
            "};\n",                                     // 18
        );
        let impl_cpp = concat!(
            "#include \"w.h\"\n",                       // 0
            "Base::Base(int b) {}\n",                   // 1
            "Widget::Widget() : Widget(0) {}\n",        // 2
            "Widget::Widget(int x) : Base(x) {}\n",     // 3
            "Widget::Widget(const char* s) : Base(0) {}\n", // 4
            "Widget::~Widget() {}\n",                   // 5
        );
        let use_cpp = concat!(
            "#include \"w.h\"\n",                       // 0
            "void run(Widget* p) {\n",                  // 1
            "  Widget a;\n",                            // 2
            "  Widget b(1);\n",                         // 3
            "  Widget c(\"hi\");\n",                    // 4
            "  auto* np = new Widget(2);\n",            // 5
            "  auto fc = Widget(\"yo\");\n",            // 6
            "  p->~Widget();\n",                        // 7
            "  Widget vex(Other());\n",                 // 8
            "  Pod pod{1, 2};\n",                       // 9
            "  WAlias al(1);\n",                        // 10
            "  Explicit ea(1);\n",                      // 11
            "  Explicit eb = 1;\n",                     // 12
            "  Box<int> ba(1);\n",                      // 13
            "  Box<int> bb(\"hi\");\n",                 // 14
            "}\n",
        );
        let mut p = Project::new(&[("w.h", h), ("w.cpp", impl_cpp), ("use.cpp", use_cpp)], &["w.cpp", "use.cpp"]);

        // Construction sites jump to out-of-line definitions in w.cpp, and declarations jump to w.h.
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget a", 0)), ["w.cpp:2"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/declaration", "use.cpp", "Widget a", 0)), ["w.h:5"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget b", 0)), ["w.cpp:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/declaration", "use.cpp", "Widget b", 0)), ["w.h:6"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget c", 0)), ["w.cpp:4"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget(2)", 0)), ["w.cpp:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget(\"yo\")", 0)), ["w.cpp:4"]);

        // Ctor declaration in header jumps to out-of-line definition; delegating & base initializers resolve.
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "w.h", "Widget(int", 0)), ["w.cpp:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "w.cpp", "Widget(0)", 0)), ["w.cpp:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "w.cpp", "Base(x)", 0)), ["w.cpp:1"]);

        // Explicit destructor call works with cursor on `~` OR on `Widget`.
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "~Widget()", 0)), ["w.cpp:5"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget()", 0)), ["w.cpp:5"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/declaration", "use.cpp", "~Widget()", 0)), ["w.h:8"]);

        // Non-constructions, vexing parse, implicit ctor, and TypeAlias preserve expected targets.
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget* p", 0)), ["w.h:4"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget vex", 0)), ["w.h:4"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Pod pod", 0)), ["w.h:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "WAlias al", 0)), ["w.h:10"]);

        // Explicit vs copy-init, and template class substitution.
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Explicit ea", 0)), ["w.h:12"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Explicit eb", 0)), ["w.h:13"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Box<int> ba", 0)), ["w.h:16"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Box<int> bb", 0)), ["w.h:17"]);
    }

    #[test]
    fn hover_type_def_type_hierarchy_semantic_tokens_and_add_include_on_ctor_site() {
        let h = concat!(
            "#pragma once\n",                           // 0
            "struct Widget {\n",                        // 1
            "  Widget();\n",                            // 2
            "  /// Constructs from count.\n",           // 3
            "  explicit Widget(int count);\n",          // 4
            "};\n",                                     // 5
        );
        let impl_cpp = concat!(
            "#include \"w.h\"\n",                       // 0
            "Widget::Widget() {}\n",                    // 1
            "Widget::Widget(int count) {}\n",           // 2
        );
        let use_cpp = concat!(
            "#include \"w.h\"\n",                       // 0
            "void run() {\n",                           // 1
            "  Widget a;\n",                            // 2
            "  Widget b(7);\n",                         // 3
            "  auto c = Widget(7);\n",                  // 4
            "}\n",
        );
        let missing_cpp = "void later() {\n  Widget b(7);\n}\n";
        let mut p = Project::new(
            &[("w.h", h), ("w.cpp", impl_cpp), ("use.cpp", use_cpp), ("missing.cpp", missing_cpp)],
            &["w.cpp", "use.cpp", "missing.cpp"],
        );

        // Hover on construction site shows chosen ctor signature, `explicit`, and header doc comment.
        let hov = req_at(&mut p, "textDocument/hover", "use.cpp", "Widget b", 0);
        let contents = hov["result"]["contents"]["value"].as_str().unwrap_or("");
        assert!(contents.contains("Widget(int count)"), "hover contents: {contents}");
        assert!(contents.contains("Constructs from count."), "hover missing header doc: {contents}");
        assert!(contents.contains("explicit"), "hover missing explicit note: {contents}");

        // typeDefinition and prepareTypeHierarchy on construction site still resolve to `struct Widget`.
        assert_eq!(locs(&req_at(&mut p, "textDocument/typeDefinition", "use.cpp", "Widget b", 0)), ["w.h:1"]);
        let th = req_at(&mut p, "textDocument/prepareTypeHierarchy", "use.cpp", "Widget b", 0);
        assert_eq!(th["result"][0]["uri"], p.uri("w.h"), "{th}");
        assert_eq!(th["result"][0]["selectionRange"]["start"]["line"], 1, "{th}");

        // Semantic tokens keep CLASS coloring (index 1 in legend) on all construction sites.
        let sem = p.client.request("textDocument/semanticTokens/full", json!({"textDocument": {"uri": p.uri("use.cpp")}}));
        let data: Vec<u32> = sem["result"]["data"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u32).collect();
        let mut decoded = Vec::new();
        let (mut line, mut col) = (0u32, 0u32);
        for chunk in data.chunks_exact(5) {
            if chunk[0] > 0 {
                line += chunk[0];
                col = chunk[1];
            } else {
                col += chunk[1];
            }
            decoded.push((line, col, chunk[3]));
        }
        // Lines 2, 3, 4 each construct `Widget`; `CLASS` is token type 1 in `semantic::TOKEN_TYPES`.
        for want_line in [2u32, 3, 4] {
            assert!(decoded.iter().any(|&(l, _, ty)| l == want_line && ty == 1), "line {want_line} missing CLASS token in {decoded:?}");
        }

        // Add #include code action on construction site offers `"w.h"`, never `"w.cpp"`.
        let mtext = p.text("missing.cpp");
        let mpos = pos_of(&mtext, "Widget b", 0);
        let ca = p.client.request(
            "textDocument/codeAction",
            json!({"textDocument": {"uri": p.uri("missing.cpp")}, "range": {"start": mpos, "end": mpos}, "context": {"diagnostics": []}}),
        );
        let titles: Vec<&str> = ca["result"].as_array().unwrap().iter().filter_map(|a| a["title"].as_str()).collect();
        assert!(titles.contains(&"Add #include \"w.h\""), "expected Add #include \"w.h\", got {titles:?}");
        assert!(!titles.iter().any(|t| t.contains("w.cpp")), "must never include .cpp: {titles:?}");
    }

    #[test]
    fn disable_ctor_refs_env_flag_restores_class_target() {
        let h = "#pragma once\nstruct Widget {\n  Widget(int x);\n  ~Widget();\n};\n";
        let impl_cpp = "#include \"w.h\"\nWidget::Widget(int x) {}\nWidget::~Widget() {}\n";
        let use_cpp = "#include \"w.h\"\nvoid run(Widget* p) {\n  Widget b(7);\n  p->~Widget();\n}\n";
        let (_dir, root) = tmp();
        for (name, text) in [("w.h", h), ("w.cpp", impl_cpp), ("use.cpp", use_cpp)] {
            std::fs::write(format!("{root}/{name}"), text).unwrap();
        }
        let cdb = json!([
            {"directory": root, "file": "w.cpp", "arguments": ["clang++", "-c", "w.cpp", "-I", root]},
            {"directory": root, "file": "use.cpp", "arguments": ["clang++", "-c", "use.cpp", "-I", root]},
        ]);
        std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();

        // Without the rollback env var, `Widget b(7)` resolves to `Widget::Widget(int)` in `w.cpp`.
        let mut p = Project::new(&[("w.h", h), ("w.cpp", impl_cpp), ("use.cpp", use_cpp)], &["w.cpp", "use.cpp"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "use.cpp", "Widget b", 0)), ["w.cpp:1"]);

        let mut child = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .arg("lsp")
            .env("LIGHTSPEED_DISABLE_CTOR_REFS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut rpc = |msg: Value, expect_id: Option<i64>| -> Option<Value> {
            write_frame(&mut stdin, &msg).unwrap();
            stdin.flush().unwrap();
            let id = expect_id?;
            loop {
                let raw = read_frame(&mut stdout).unwrap().expect("eof");
                let v: Value = serde_json::from_slice(&raw).unwrap();
                if v.get("id").and_then(Value::as_i64) == Some(id) {
                    return Some(v);
                }
            }
        };
        rpc(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), Some(1));
        rpc(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}), None);
        // Subprocess LSP indexes in the background; poll until indexing completes.
        let mut r = Value::Null;
        for n in 0..200 {
            r = rpc(
                json!({
                    "jsonrpc": "2.0",
                    "id": 100 + n,
                    "method": "textDocument/definition",
                    "params": {"textDocument": {"uri": path_to_uri(&format!("{root}/use.cpp"))}, "position": pos_of(use_cpp, "Widget b", 0)}
                }),
                Some(100 + n),
            )
            .unwrap();
            if !r["result"].is_null() && !r["result"].as_array().is_some_and(Vec::is_empty) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(locs(&r), ["w.h:1"], "with LIGHTSPEED_DISABLE_CTOR_REFS=1 expected struct Widget, got {r}");
        let r_tilde = rpc(
            json!({
                "jsonrpc": "2.0",
                "id": 999,
                "method": "textDocument/definition",
                "params": {"textDocument": {"uri": path_to_uri(&format!("{root}/use.cpp"))}, "position": pos_of(use_cpp, "~Widget();", 0)}
            }),
            Some(999),
        )
        .unwrap();
        assert!(
            r_tilde["result"].is_null() || r_tilde["result"].as_array().is_some_and(Vec::is_empty),
            "with LIGHTSPEED_DISABLE_CTOR_REFS=1 cursor on `~` must not step to dtor: {r_tilde}"
        );
        rpc(json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}), Some(3));
        let _ = write_frame(&mut stdin, &json!({"jsonrpc": "2.0", "method": "exit", "params": null}));
        let _ = child.wait();
    }

    #[test]
    fn ctor_overload_references_by_argument_types() {
        let h = concat!(
            "#pragma once\n",                                               // 0
            "namespace std {\n",                                            // 1
            "  template <class T, class... Args> T* make_unique(Args&&... args);\n", // 2
            "}\n",                                                          // 3
            "struct Other {};\n",                                           // 4
            "struct Widget {\n",                                            // 5
            "  Widget();\n",                                                // 6
            "  Widget(int x);\n",                                           // 7
            "  Widget(const char* s);\n",                                   // 8
            "  Widget(int x, double y);\n",                                 // 9
            "};\n",                                                         // 10
        );
        let impl_cpp = concat!(
            "#include \"w.h\"\n",                                           // 0
            "Widget::Widget() : Widget(0) {}\n",                            // 1
            "Widget::Widget(int x) {}\n",                                   // 2
            "Widget::Widget(const char* s) {}\n",                           // 3
            "Widget::Widget(int x, double y) {}\n",                         // 4
        );
        let u1 = concat!(
            "#include \"w.h\"\n",                                           // 0
            "void f1(Widget* ptr) {\n",                                     // 1
            "  Widget a;\n",                                                // 2
            "  Widget b(42);\n",                                            // 3
            "  Widget c(\"hi\");\n",                                        // 4
            "  Widget d(1, 2.5);\n",                                        // 5
            "  Widget vex(Other());\n",                                     // 6
            "}\n",
        );
        let u2 = concat!(
            "#include \"w.h\"\n",                                           // 0
            "void f2() {\n",                                                // 1
            "  auto* p = new Widget(7);\n",                                 // 2
            "  auto q = Widget(\"yo\");\n",                                 // 3
            "  auto m = std::make_unique<Widget>(99);\n",                   // 4
            "  auto m2 = std::make_unique<Widget>(3, 4.5);\n",              // 5
            "}\n",
        );
        let mut p = Project::new(&[("w.h", h), ("w.cpp", impl_cpp), ("u1.cpp", u1), ("u2.cpp", u2)], &["w.cpp", "u1.cpp", "u2.cpp"]);

        // Default ctor `Widget()`: decl (w.h:6), def (w.cpp:1), and `Widget a;` (u1.cpp:2).
        assert_eq!(locs(&req_at(&mut p, "textDocument/references", "w.h", "Widget();", 0)), ["u1.cpp:2", "w.cpp:1", "w.h:6"]);

        // `Widget(int)`: decl (w.h:7), delegating `: Widget(0)` (w.cpp:1), def (w.cpp:2), `Widget b(42)` (u1.cpp:3), `new Widget(7)` (u2.cpp:2), `make_unique<Widget>(99)` (u2.cpp:4).
        let want_int = ["u1.cpp:3", "u2.cpp:2", "u2.cpp:4", "w.cpp:1", "w.cpp:2", "w.h:7"];
        assert_eq!(locs(&req_at(&mut p, "textDocument/references", "w.h", "Widget(int x);", 0)), want_int);
        assert_eq!(locs(&req_at(&mut p, "textDocument/references", "w.cpp", "Widget(int x)", 0)), want_int);

        // `Widget(const char*)`: decl (w.h:8), def (w.cpp:3), `Widget c("hi")` (u1.cpp:4), `Widget("yo")` (u2.cpp:3).
        assert_eq!(locs(&req_at(&mut p, "textDocument/references", "w.h", "Widget(const char*", 0)), ["u1.cpp:4", "u2.cpp:3", "w.cpp:3", "w.h:8"]);

        // `Widget(int, double)`: decl (w.h:9), def (w.cpp:4), `Widget d(1, 2.5)` (u1.cpp:5), `make_unique<Widget>(3, 4.5)` (u2.cpp:5).
        assert_eq!(locs(&req_at(&mut p, "textDocument/references", "w.h", "Widget(int x, double", 0)), ["u1.cpp:5", "u2.cpp:5", "w.cpp:4", "w.h:9"]);
    }

    #[test]
    fn class_vs_ctor_vs_dtor_references_and_rename_safety() {
        let src = concat!(
            "struct Widget { Widget(); Widget(int x); ~Widget(); };\n", // 0 (4 occurrences of Widget)
            "Widget::Widget() {}\n",                                    // 1 (2 occurrences)
            "Widget::Widget(int x) {}\n",                               // 2 (2 occurrences)
            "Widget::~Widget() {}\n",                                   // 3 (2 occurrences)
            "using WAlias = Widget;\n",                                 // 4 (1 occurrence)
            "void f(Widget* p) {\n",                                    // 5 (1 occurrence)
            "  Widget a;\n",                                            // 6 (1 occurrence)
            "  Widget b(1);\n",                                         // 7 (1 occurrence)
            "  Widget c{2};\n",                                         // 8 (1 occurrence)
            "  auto* np = new Widget(3);\n",                            // 9 (1 occurrence)
            "  WAlias d(1);\n",                                         // 10 (0 Widget, 1 WAlias)
            "  p->~Widget();\n",                                        // 11 (1 occurrence)
            "}\n",
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let ref_offsets = |p: &mut Project, needle: &str, nth: usize| -> Vec<u32> {
            let r = req_at(p, "textDocument/references", "a.cpp", needle, nth);
            let li = LineIndex::new(src);
            let mut offs: Vec<u32> = r["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| position_to_offset(src, &li, l["range"]["start"]["line"].as_u64().unwrap() as u32, l["range"]["start"]["character"].as_u64().unwrap() as u32))
                .collect();
            offs.sort_unstable();
            offs
        };
        let all_widget_offs: Vec<u32> = src.match_indices("Widget").map(|(o, _)| o as u32).collect();
        assert_eq!(all_widget_offs.len(), 17);

        // Decision (3) OVERRIDE: Find References on class decl, type mention, AND any construction token
        // (`Widget a`, `Widget b(1)`, `Widget c{2}`, `new Widget(3)`) returns ALL 17 class references!
        for needle in ["Widget {", "Widget* p", "Widget a", "Widget b(1)", "Widget c{2}", "Widget(3)"] {
            assert_eq!(ref_offsets(&mut p, needle, 0), all_widget_offs, "class refs from `{needle}`");
        }

        // Cursor on ctor DECLARATION or out-of-line ctor DEFINITION returns ONLY that overload's refs.
        let ctor_int_want: Vec<u32> = ["Widget(int x);", "Widget(int x) {}", "Widget b(1)", "Widget c{2}", "Widget(3)"]
            .iter()
            .map(|s| src.find(s).unwrap() as u32)
            .collect();
        assert_eq!(ref_offsets(&mut p, "Widget(int x);", 0), ctor_int_want);
        assert_eq!(ref_offsets(&mut p, "Widget(int x) {}", 0), ctor_int_want);

        let ctor_def_want: Vec<u32> = ["Widget();", "Widget() {}", "Widget a;"].iter().map(|s| src.find(s).unwrap() as u32).collect();
        assert_eq!(ref_offsets(&mut p, "Widget();", 0), ctor_def_want);
        assert_eq!(ref_offsets(&mut p, "Widget() {}", 0), ctor_def_want);

        // Destructor refs (from decl, def, or explicit call, on `~` OR `Widget`) return ONLY the 3 dtor sites.
        let dtor_want: Vec<u32> = ["~Widget();", "~Widget() {}", "~Widget();\n"]
            .iter()
            .map(|s| (src.find(s).unwrap() + 1) as u32)
            .collect();
        for needle in ["~Widget();", "~Widget() {}", "p->~Widget()"] {
            let off_tilde = if needle.starts_with("p->") { "p->~Widget()" } else { needle };
            let pos = if off_tilde.starts_with("p->") {
                pos_of(src, "~Widget();\n", 0)
            } else {
                pos_of(src, off_tilde, 0)
            };
            let r = p.client.request(
                "textDocument/references",
                json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos, "context": {"includeDeclaration": true}}),
            );
            let li = LineIndex::new(src);
            let mut offs: Vec<u32> = r["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| position_to_offset(src, &li, l["range"]["start"]["line"].as_u64().unwrap() as u32, l["range"]["start"]["character"].as_u64().unwrap() as u32))
                .collect();
            offs.sort_unstable();
            assert_eq!(offs, dtor_want, "dtor refs from `{needle}`");
        }

        // prepareRename on `~Widget` highlights only `"Widget"` (never `'~'`).
        let prep = req_at(&mut p, "textDocument/prepareRename", "a.cpp", "~Widget();", 0);
        assert_eq!(prep["result"]["placeholder"].as_str(), Some("Widget"), "{prep}");

        // Rename `Widget` -> `Gadget` from 5 different cursors: all produce the exact same 17 edits, preserving `'~'` and `WAlias`.
        let apply_rename = |p: &mut Project, needle: &str, new_name: &str| -> String {
            let r = p.client.request(
                "textDocument/rename",
                json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos_of(src, needle, 0), "newName": new_name}),
            );
            let edits = r["result"]["changes"][p.uri("a.cpp").as_str().unwrap()].as_array().unwrap();
            let li = LineIndex::new(src);
            let mut spans: Vec<(usize, usize, &str)> = edits
                .iter()
                .map(|e| {
                    let s = position_to_offset(src, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
                    let en = position_to_offset(src, &li, e["range"]["end"]["line"].as_u64().unwrap() as u32, e["range"]["end"]["character"].as_u64().unwrap() as u32) as usize;
                    (s, en, e["newText"].as_str().unwrap())
                })
                .collect();
            spans.sort_by_key(|x| x.0);
            for w in spans.windows(2) {
                assert!(w[0].1 <= w[1].0, "overlapping rename edits: {spans:?}");
            }
            let mut out = src.to_owned();
            for &(s, en, rep) in spans.iter().rev() {
                out.replace_range(s..en, rep);
            }
            out
        };

        let expected_gadget = src.replace("Widget", "Gadget");
        assert!(expected_gadget.contains("~Gadget();") && expected_gadget.contains("Gadget::~Gadget()") && expected_gadget.contains("p->~Gadget();") && expected_gadget.contains("using WAlias = Gadget;\n") && expected_gadget.contains("WAlias d(1);"));
        for cursor_needle in ["Widget {", "Widget(int x);", "Widget b(1)", "~Widget();", "~Widget();\n"] {
            let renamed = apply_rename(&mut p, cursor_needle, "Gadget");
            assert_eq!(renamed, expected_gadget, "rename from `{cursor_needle}`");
        }

        // Renaming `WAlias` -> `W2` from `WAlias d(1)` only renames the 2 `WAlias` tokens, never `Widget`.
        let renamed_alias = apply_rename(&mut p, "WAlias d(1)", "W2");
        assert_eq!(renamed_alias, src.replace("WAlias", "W2"));
    }

    #[test]
    fn call_hierarchy_typed_ctor_overloads_member_init_forwarding_and_aliases() {
        let h = concat!(
            "#pragma once\n",
            "namespace std {\n",
            "template <class T, class... Args> T* make_unique(Args&&... args);\n",
            "}\n",
            "struct Base { Base(); Base(int x); };\n",
            "struct Inner { Inner(); Inner(int v); };\n",
            "struct Widget {\n",
            "    Widget();\n",
            "    Widget(int x);\n",
            "    Widget(const char* s);\n",
            "    ~Widget();\n",
            "};\n",
            "using WAlias = Widget;\n",
        );
        let cpp = concat!(
            "#include \"w.h\"\n",
            "Base::Base() {}\n",
            "Base::Base(int x) {}\n",
            "Inner::Inner() {}\n",
            "Inner::Inner(int v) {}\n",
            "Widget::Widget() {}\n",
            "Widget::Widget(int x) {}\n",
            "Widget::Widget(const char* s) {}\n",
            "Widget::~Widget() {}\n",
            "struct Derived : Base {\n",
            "    Inner m;\n",
            "    Inner direct_field;\n",
            "    Derived() : Derived(7) {}\n",
            "    Derived(int x) : Base(x), m(Inner(x)), direct_field(x) {}\n",
            "};\n",
            "void call_int() { Widget a(42); auto* p = std::make_unique<Widget>(99); }\n",
            "void call_str() { Widget b(\"hi\"); auto* q = std::make_unique<Widget>(\"yo\"); }\n",
            "void call_alias_and_dtor(Widget* p) { WAlias aw(7); p->~Widget(); }\n",
        );
        let mut p = Project::new(&[("w.h", h), ("w.cpp", cpp)], &["w.cpp"]);

        let prep = |p: &mut Project, file: &str, needle: &str, nth: usize| -> Value {
            let r = req_at(p, "textDocument/prepareCallHierarchy", file, needle, nth);
            r["result"].as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null)
        };
        let incoming_names = |p: &mut Project, item: &Value| -> Vec<String> {
            let r = p.client.request("callHierarchy/incomingCalls", json!({"item": item}));
            let mut v: Vec<String> = r["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap().to_string()).collect();
            v.sort();
            v
        };
        let outgoing_details = |p: &mut Project, item: &Value| -> Vec<(String, u64, usize)> {
            let r = p.client.request("callHierarchy/outgoingCalls", json!({"item": item}));
            let mut v: Vec<(String, u64, usize)> = r["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["to"]["name"].as_str().unwrap().to_string(),
                        c["to"]["selectionRange"]["start"]["line"].as_u64().unwrap(),
                        c["fromRanges"].as_array().unwrap().len(),
                    )
                })
                .collect();
            v.sort();
            v
        };

        // 1. Overload-precise incomingCalls on Widget(int) vs Widget(const char*) vs Widget()
        let item_int = prep(&mut p, "w.h", "Widget(int x);", 0);
        let item_str = prep(&mut p, "w.h", "Widget(const char* s);", 0);
        let item_def = prep(&mut p, "w.h", "Widget();", 0);
        assert_eq!(incoming_names(&mut p, &item_int), ["call_int"]);
        assert_eq!(incoming_names(&mut p, &item_str), ["call_str"]);
        assert!(incoming_names(&mut p, &item_def).is_empty());

        // 2. Member-init list: Derived() : Derived(7) delegates to Derived(int); Derived(int) calls Base(int) + Inner(int)
        let item_derived_int = prep(&mut p, "w.cpp", "Derived(int x)", 0);
        assert_eq!(incoming_names(&mut p, &item_derived_int), ["Derived"]);
        let item_base_int = prep(&mut p, "w.h", "Base(int x);", 0);
        assert_eq!(incoming_names(&mut p, &item_base_int), ["Derived"]);
        let item_inner_int = prep(&mut p, "w.h", "Inner(int v);", 0);
        assert_eq!(incoming_names(&mut p, &item_inner_int), ["Derived"]);

        let out_derived_int = outgoing_details(&mut p, &item_derived_int);
        // Base::Base(int x) is on line 2 of w.cpp; Inner::Inner(int v) is on line 4 of w.cpp (called from Inner(x) AND direct_field(x) -> 2 ranges!)
        assert_eq!(out_derived_int, vec![("Base".into(), 2, 1), ("Inner".into(), 4, 2)]);

        // 3. outgoingCalls on `call_alias_and_dtor` unwraps `WAlias aw(7)` -> `Widget::Widget(int x)` (line 6 of w.cpp) + `Widget::~Widget()` (line 8)
        let item_alias_caller = prep(&mut p, "w.cpp", "call_alias_and_dtor", 0);
        let out_alias = outgoing_details(&mut p, &item_alias_caller);
        assert_eq!(out_alias, vec![("Widget".into(), 6, 1), ("~Widget".into(), 8, 1)]);
    }

    #[test]
    fn stress_test_many_construction_sites_and_large_outgoing_body() {
        use std::time::Instant;

        let header = concat!(
            "#pragma once\n",
            "#define DEF_X 1.0f\n",
            "#define DEF_Y 2.0f\n",
            "#define DEF_Z 3.0f\n",
            "struct Vec3 {\n",
            "    Vec3();\n",
            "    Vec3(float s);\n",
            "    Vec3(float x, float y, float z);\n",
            "    Vec3(const char* label);\n",
            "    Vec3(int ix, int iy);\n",
            "    ~Vec3();\n",
            "    float dot(const Vec3& o) const;\n",
            "};\n",
        );

        let tu_count = 80usize;
        let huge_ctors = 800usize;
        let mut generated: Vec<(String, String)> = Vec::with_capacity(tu_count + 2);
        generated.push(("vec3.h".into(), header.into()));

        let mut impl_cpp = String::from(
            "#include \"vec3.h\"\nVec3::Vec3() {}\nVec3::Vec3(float s) {}\nVec3::Vec3(float x, float y, float z) {}\nVec3::Vec3(const char* label) {}\nVec3::Vec3(int ix, int iy) {}\nVec3::~Vec3() {}\nfloat Vec3::dot(const Vec3& o) const { return 0.0f; }\n",
        );
        // 1,600-line function body with 800 identifier/macro-arg `Vec3` constructions to catch O(N^2) scans.
        impl_cpp.push_str("void huge_body(const Vec3& in_v) {\n");
        for k in 0..huge_ctors {
            impl_cpp.push_str(&format!("    Vec3 v_{k}(DEF_X, DEF_Y, DEF_Z);\n"));
            impl_cpp.push_str("    const Vec3* ptr = &in_v;\n");
        }
        impl_cpp.push_str("}\n");
        generated.push(("vec3.cpp".into(), impl_cpp));

        for t in 0..tu_count {
            let mut unit = format!("#include \"vec3.h\"\nvoid tu_fn_{t}(const Vec3& a, const Vec3* b) {{\n");
            for j in 0..18 {
                unit.push_str(&format!("    const Vec3* p{j} = b; const Vec3& r{j} = a;\n"));
            }
            unit.push_str("    Vec3 def_v;\n");
            unit.push_str("    Vec3 one_v(DEF_X);\n");
            unit.push_str("    Vec3 three_v(DEF_X, DEF_Y, DEF_Z);\n");
            unit.push_str("    Vec3 str_v(\"axis\");\n");
            unit.push_str("}\n");
            generated.push((format!("tu_{t}.cpp"), unit));
        }

        let files_ref: Vec<(&str, &str)> = generated.iter().map(|(n, c)| (n.as_str(), c.as_str())).collect();
        let tu_names: Vec<&str> = generated.iter().skip(1).map(|(n, _)| n.as_str()).collect();
        let mut p = Project::new(&files_ref, &tu_names);

        // 1. Constructor Find-References (`Vec3(float x, float y, float z)`): 1 decl + 1 def + 800 in huge_body + 80 in TUs = 882
        let t0 = Instant::now();
        let ctor_refs = req_at(&mut p, "textDocument/references", "vec3.h", "Vec3(float x, float y, float z);", 0);
        let ctor_ms = t0.elapsed().as_millis();
        assert_eq!(ctor_refs["result"].as_array().unwrap().len(), 2 + huge_ctors + tu_count);
        assert!(ctor_ms < 800, "ctor references took {ctor_ms}ms");

        // 2. Class Find-References from a construction token (Decision 3): stays fast with Fast Path 3 (skips Stage 2)
        let t1 = Instant::now();
        let class_refs = req_at(&mut p, "textDocument/references", "tu_0.cpp", "Vec3 three_v", 0);
        let class_ms = t1.elapsed().as_millis();
        assert!(class_refs["result"].as_array().unwrap().len() > 3000);
        assert!(class_ms < 2000, "class references took {class_ms}ms");

        // 3. Constructor incomingCalls: 80 tu_fn_* + huge_body = 81 callers
        let prep_ctor = req_at(&mut p, "textDocument/prepareCallHierarchy", "vec3.h", "Vec3(float x, float y, float z);", 0);
        let ctor_item = prep_ctor["result"][0].clone();
        let t2 = Instant::now();
        let inc = p.client.request("callHierarchy/incomingCalls", json!({"item": ctor_item}));
        let inc_ms = t2.elapsed().as_millis();
        assert_eq!(inc["result"].as_array().unwrap().len(), tu_count + 1);
        assert!(inc_ms < 800, "incomingCalls took {inc_ms}ms");

        // 4. outgoingCalls on 1,600-line `huge_body` with 800 `Vec3 v_k(DEF_X, DEF_Y, DEF_Z)`:
        // must avoid O(N^2) cliff (took ~4,370ms before Fast Path 2 + local_kinds + incremental decl scan;
        // ~165ms in unoptimized debug now; 1,000ms bound gives CI headroom while catching O(N^2)).
        let prep_huge = req_at(&mut p, "textDocument/prepareCallHierarchy", "vec3.cpp", "huge_body", 0);
        let huge_item = prep_huge["result"][0].clone();
        let t3 = Instant::now();
        let out = p.client.request("callHierarchy/outgoingCalls", json!({"item": huge_item}));
        let out_ms = t3.elapsed().as_millis();
        let out_arr = out["result"].as_array().unwrap();
        assert_eq!(out_arr.len(), 1, "{out}");
        assert_eq!(out_arr[0]["fromRanges"].as_array().unwrap().len(), huge_ctors);
        assert!(out_ms < 1000, "outgoingCalls on 1600-line body with 800 Vec3(DEF_X,DEF_Y,DEF_Z) took {out_ms}ms");
    }

    #[test]
    fn review_1_dirty_ahead_buffer_cursor_on_tilde_does_not_panic() {
        let src = concat!(
            "struct Widget {\n",
            "    ~Widget();\n",
            "};\n",
            "Widget::~Widget() {}\n",
            "void destroy(Widget* p) {\n",
            "    p->~Widget();\n",
            "}\n",
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
        let path = format!("{}/a.cpp", p.root);
        let uri = p.uri("a.cpp");
        p.client.open(&path, src);

        let edited = format!("// inserted line at top\n{src}");
        p.client.change(&path, &edited);

        // Cursor directly on `'~'` in the dirty ahead buffer must not underflow u32 in `Server::cursor`.
        let tilde_pos = pos_of(&edited, "~Widget();\n}", 0);
        let def = p.client.request("textDocument/definition", json!({"textDocument": {"uri": uri}, "position": tilde_pos}));
        assert_eq!(locs(&def), ["a.cpp:4"], "{def}");

        let hov = p.client.request("textDocument/hover", json!({"textDocument": {"uri": uri}, "position": tilde_pos}));
        assert!(hov["result"]["contents"]["value"].as_str().unwrap_or("").contains("~Widget"), "{hov}");

        let refs = p.client.request(
            "textDocument/references",
            json!({"textDocument": {"uri": uri}, "position": tilde_pos, "context": {"includeDeclaration": true}}),
        );
        assert_eq!(refs["result"].as_array().unwrap().len(), 3, "{refs}");
    }

    #[test]
    fn review_2_dtor_alias_rename_both_directions_preserves_underlying_class() {
        let src = concat!(
            "struct Widget {\n",
            "    ~Widget();\n",
            "};\n",
            "Widget::~Widget() {}\n",
            "using WAlias = Widget;\n",
            "void f(WAlias* p) {\n",
            "    p->~WAlias();\n",
            "}\n",
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // Find-References on `using WAlias` must include `using WAlias`, `WAlias* p`, AND `p->~WAlias()`.
        let r = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "WAlias = Widget", 0, json!({"includeDeclaration": true}));
        assert_eq!(r["result"].as_array().unwrap().len(), 3, "{r}");

        let apply_rename = |p: &mut Project, pos: Value, new_name: &str| -> String {
            let r = p.client.request(
                "textDocument/rename",
                json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos, "newName": new_name}),
            );
            let edits = r["result"]["changes"][p.uri("a.cpp").as_str().unwrap()].as_array().unwrap();
            let li = LineIndex::new(src);
            let mut spans: Vec<(usize, usize, &str)> = edits
                .iter()
                .map(|e| {
                    let s = position_to_offset(src, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
                    let en = position_to_offset(src, &li, e["range"]["end"]["line"].as_u64().unwrap() as u32, e["range"]["end"]["character"].as_u64().unwrap() as u32) as usize;
                    (s, en, e["newText"].as_str().unwrap())
                })
                .collect();
            spans.sort_by_key(|x| x.0);
            let mut out = src.to_owned();
            for &(s, en, rep) in spans.iter().rev() {
                out.replace_range(s..en, rep);
            }
            out
        };

        let expected = src.replace("WAlias", "W2");
        assert!(expected.contains("struct Widget") && expected.contains("using W2 = Widget;") && expected.contains("W2* p") && expected.contains("p->~W2();"));

        // Rename WAlias -> W2 from `using WAlias`
        assert_eq!(apply_rename(&mut p, pos_of(src, "WAlias = Widget", 0), "W2"), expected);
        // Rename WAlias -> W2 from `WAlias` in `p->~WAlias()`
        assert_eq!(apply_rename(&mut p, pos_of(src, "WAlias();", 0), "W2"), expected);
        // Rename WAlias -> W2 from `'~'` in `p->~WAlias()`
        assert_eq!(apply_rename(&mut p, pos_of(src, "~WAlias();", 0), "W2"), expected);
    }

    #[test]
    fn review_3_unnamed_ptr_ref_params_default_param_and_member_fn_decls_are_not_ctor_calls() {
        let src = concat!(
            "typedef unsigned long size_t;\n",          // 0
            "struct Other {};\n",                       // 1
            "struct Widget {\n",                        // 2
            "    Widget();\n",                          // 3
            "    Widget(Other*);\n",                    // 4
            "    Widget(Other&);\n",                    // 5
            "    Widget(size_t);\n",                    // 6
            "};\n",                                     // 7
            "Widget make_ptr(Other*);\n",               // 8
            "Widget make_sz(size_t = 0);\n",            // 9
            "struct Factory {\n",                       // 10
            "    Widget build(Other*);\n",              // 11
            "    Widget fetch(Other&);\n",              // 12
            "};\n",                                     // 13
            "void real_ctor(Other* op) {\n",            // 14
            "    Widget w(op);\n",                      // 15
            "}\n",                                      // 16
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        for needle in ["Widget make_ptr", "Widget make_sz", "Widget build", "Widget fetch"] {
            let def = req_at(&mut p, "textDocument/definition", "a.cpp", needle, 0);
            assert_eq!(locs(&def), ["a.cpp:2"], "return type `{needle}` must target struct Widget, got {def}");
            let hov = req_at(&mut p, "textDocument/hover", "a.cpp", needle, 0);
            let hval = hov["result"]["contents"]["value"].as_str().unwrap_or("");
            assert!(hval.contains("struct Widget"), "hover on `{needle}` expected struct Widget, got {hval}");
            let ch = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", needle, 0);
            assert!(ch["result"].is_null() || ch["result"].as_array().is_some_and(Vec::is_empty), "prepareCallHierarchy on `{needle}` must be empty: {ch}");
        }

        // `Widget(Other*)` refs and incomingCalls must include ONLY its decl + `real_ctor`, NOT `make_ptr` or `Factory::build`.
        let refs_ptr = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(Other*);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&refs_ptr), ["a.cpp:15", "a.cpp:4"], "{refs_ptr}");
        let prep_ptr = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "Widget(Other*);", 0);
        let inc_ptr = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_ptr["result"][0]}));
        let callers: Vec<&str> = inc_ptr["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        assert_eq!(callers, ["real_ctor"], "{inc_ptr}");

        // `Widget(Other&)` and `Widget(size_t)` have ONLY their declarations.
        let refs_ref = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(Other&);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&refs_ref), ["a.cpp:5"], "{refs_ref}");
        let refs_sz = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(size_t);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&refs_sz), ["a.cpp:6"], "{refs_sz}");
    }

    #[test]
    fn review_5_copy_ctor_user_declared_vs_implicit_copy_over_base_or_conversion() {
        let src = concat!(
            "struct Copyable {\n",                      // 0
            "    Copyable();\n",                        // 1
            "    Copyable(const Copyable&);\n",         // 2
            "};\n",                                     // 3
            "struct Base {};\n",                        // 4
            "struct Box : Base {\n",                    // 5
            "    Box();\n",                             // 6
            "    Box(const Base&);\n",                  // 7
            "};\n",                                     // 8
            "struct Num {\n",                           // 9
            "    Num(int);\n",                          // 10
            "    operator int() const;\n",              // 11
            "};\n",                                     // 12
            "struct Pack {\n",                          // 13
            "    Pack(int a, int b);\n",                // 14
            "    template <class... A> Pack(A... as);\n", // 15
            "};\n",                                     // 16
            "void test_copy(Copyable& a, Box& b1, Num& n1) {\n", // 17
            "    Copyable a2 = a;\n",                   // 18
            "    Copyable a3(a);\n",                    // 19
            "    Box b2(b1);\n",                        // 20
            "    Box b3 = b1;\n",                       // 21
            "    Num n2(n1);\n",                        // 22
            "    Num n3 = n1;\n",                       // 23
            "    Pack pz;\n",                           // 24
            "    Pack pz_braced{};\n",                  // 25
            "}\n",                                      // 26
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // `Copyable a2 = a;` and `Copyable a3(a);` resolve to user-declared `Copyable(const Copyable&)` (line 2).
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Copyable a2 = a", 0)), ["a.cpp:2"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Copyable a3(a)", 0)), ["a.cpp:2"]);
        let copy_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Copyable(const Copyable&);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&copy_refs), ["a.cpp:18", "a.cpp:19", "a.cpp:2"], "{copy_refs}");

        // `Box b2(b1)` and `Box b3 = b1` use implicit copy -> `struct Box` (line 5), NOT `Box(const Base&)` (line 7).
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Box b2(b1)", 0)), ["a.cpp:5"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Box b3 = b1", 0)), ["a.cpp:5"]);
        let box_base_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Box(const Base&);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&box_base_refs), ["a.cpp:7"], "{box_base_refs}");

        // `Num n2(n1)` and `Num n3 = n1` use implicit copy -> `struct Num` (line 9), NOT `Num(int)` (line 10).
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Num n2(n1)", 0)), ["a.cpp:9"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Num n3 = n1", 0)), ["a.cpp:9"]);
        let num_int_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Num(int);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&num_int_refs), ["a.cpp:10"], "{num_int_refs}");

        // 0-arg calls on variadic constructor `Pack pz;` and `Pack pz_braced{};` resolve to `Pack(A... as)` (line 15).
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Pack pz;", 0)), ["a.cpp:15"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Pack pz_braced{};", 0)), ["a.cpp:15"]);
        let pack_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Pack(A... as);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&pack_refs), ["a.cpp:15", "a.cpp:24", "a.cpp:25"], "{pack_refs}");
    }

    #[test]
    fn review_6_dependent_and_unknown_arg_ctor_ties_are_uncertain_under_certain_only() {
        let src = concat!(
            "struct Widget {\n",                        // 0
            "    Widget(int x);\n",                     // 1
            "    Widget(const char* s);\n",             // 2
            "};\n",                                     // 3
            "struct DefTie {\n",                        // 4
            "    DefTie(int a);\n",                     // 5
            "    DefTie(int a, int b = 0);\n",          // 6
            "};\n",                                     // 7
            "template <class T> void tmpl(T v) {\n",    // 8
            "    Widget w(v);\n",                       // 9
            "}\n",                                      // 10
            "void unk() {\n",                           // 11
            "    Widget w(undeclared_fn());\n",         // 12
            "}\n",                                      // 13
            "void known() {\n",                         // 14
            "    Widget ok(42);\n",                     // 15
            "    DefTie dt(7);\n",                      // 16
            "}\n",                                      // 17
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // Default `certainOnly: true`: `tmpl` (line 9) and `unk` (line 12) must be EXCLUDED from both Widget(int) and Widget(const char*).
        let r_int = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(int x);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&r_int), ["a.cpp:1", "a.cpp:15"], "{r_int}");
        let r_str = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(const char* s);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&r_str), ["a.cpp:2"], "{r_str}");

        let prep_int = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "Widget(int x);", 0);
        let inc_int = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_int["result"][0]}));
        let callers: Vec<&str> = inc_int["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        assert_eq!(callers, ["known"], "{inc_int}");

        // Legitimate concrete default-arg tie (`DefTie(int)` vs `DefTie(int, int = 0)`) stays `certain`!
        let dt1 = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "DefTie(int a);", 0, json!({"includeDeclaration": true}));
        let dt2 = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "DefTie(int a, int b = 0);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&dt1), ["a.cpp:16", "a.cpp:5"], "{dt1}");
        assert_eq!(locs(&dt2), ["a.cpp:16", "a.cpp:6"], "{dt2}");

        // With `certainOnly: false`, `tmpl` and `unk` appear as uncertain matches.
        p.client.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": false}}}));
        let r_int_all = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(int x);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&r_int_all), ["a.cpp:1", "a.cpp:12", "a.cpp:15", "a.cpp:9"], "{r_int_all}");
    }

    #[test]
    fn review_7_c_style_variadic_ctor_and_8_template_comma_in_declarator_list() {
        let src = concat!(
            "template <class A, class B> const char* pair_str() { return \"\"; }\n", // 0
            "struct Log {\n",                           // 1
            "    Log(const char* fmt, ...);\n",         // 2
            "    Log(int code);\n",                     // 3
            "};\n",                                     // 4
            "struct Widget {\n",                        // 5
            "    Widget(const char* s);\n",             // 6
            "    Widget(int x);\n",                     // 7
            "};\n",                                     // 8
            "void run() {\n",                           // 9
            "    Log x(\"v=%d\", 42);\n",               // 10
            "    Widget a = pair_str<int, double>(), b(42);\n", // 11
            "}\n",                                      // 12
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // Finding 7: C-style variadic `Log(const char* fmt, ...)` resolves `Log x("v=%d", 42);`
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "a.cpp", "Log x", 0)), ["a.cpp:2"]);
        let log_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Log(const char* fmt, ...);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&log_refs), ["a.cpp:10", "a.cpp:2"], "{log_refs}");

        // Finding 8: `Widget a = pair_str<int, double>(), b(42);` must keep `b(42)`!
        let w_int_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(int x);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&w_int_refs), ["a.cpp:11", "a.cpp:7"], "{w_int_refs}");
        let w_str_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "Widget(const char* s);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&w_str_refs), ["a.cpp:11", "a.cpp:6"], "{w_str_refs}");
    }

    #[test]
    fn review_9_tilde_with_whitespace_and_comments_and_11_unary_bitwise_tilde() {
        let src = concat!(
            "struct Widget {\n",                        // 0
            "    ~ Widget();\n",                        // 1
            "};\n",                                     // 2
            "Widget::~ /* long comment */ Widget() {}\n", // 3
            "void clean(Widget* p) {\n",                // 4
            "    p->~ /* c */ Widget();\n",             // 5
            "}\n",                                      // 6
            "unsigned flags(int x) { return x; }\n",    // 7
            "unsigned flags0() { return 1; }\n",        // 8
            "unsigned use_not() {\n",                   // 9
            "    return ~flags(1) ^ ~flags0();\n",      // 10
            "}\n",                                      // 11
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // Spaced/commented `~ Widget`: refs has all 3 sites, and incomingCalls lists ONLY `clean` (never `~Widget` itself!).
        let dtor_refs = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "~ Widget();", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&dtor_refs), ["a.cpp:1", "a.cpp:3", "a.cpp:5"], "{dtor_refs}");

        let prep_dtor = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "~ Widget();", 0);
        let inc = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_dtor["result"][0]}));
        let callers: Vec<&str> = inc["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        assert_eq!(callers, ["clean"], "dtor must not list itself as caller: {inc}");

        // Unary bitwise `~` on `~flags(1)` and `~flags0()` must NOT target `flags` or `flags0`!
        for needle in ["~flags(1)", "~flags0()"] {
            let def = req_at(&mut p, "textDocument/definition", "a.cpp", needle, 0);
            assert!(def["result"].is_null() || def["result"].as_array().is_some_and(Vec::is_empty), "bitwise `{needle}` must not target fn: {def}");
            let hov = req_at(&mut p, "textDocument/hover", "a.cpp", needle, 0);
            assert!(hov["result"].is_null(), "bitwise `{needle}` hover must be null: {hov}");
        }
    }

    #[test]
    fn review_10_virtual_dtor_family_expands_for_refs_and_calls_but_not_rename() {
        let src = concat!(
            "namespace a {\n",                          // 0
            "struct Obj {\n",                           // 1
            "    virtual ~Obj();\n",                    // 2
            "};\n",                                     // 3
            "Obj::~Obj() {}\n",                         // 4
            "}\n",                                      // 5
            "namespace b {\n",                          // 6
            "struct Obj : a::Obj {\n",                  // 7
            "    ~Obj() override;\n",                   // 8
            "};\n",                                     // 9
            "Obj::~Obj() {}\n",                         // 10
            "}\n",                                      // 11
            "void destroy_a(a::Obj* p) { p->~Obj(); }\n", // 12
            "void destroy_b(b::Obj* q) { q->~Obj(); }\n", // 13
            "struct BaseV { virtual ~BaseV() {} };\n",  // 14
            "struct DerivedV : BaseV { ~DerivedV() override {} };\n", // 15
            "void destroy_base(BaseV* p) { p->~BaseV(); }\n", // 16
        );
        let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);

        // References & incomingCalls on `b::Obj::~Obj` expand across virtual destructor family to include `a::Obj::~Obj` and `destroy_a`.
        let refs_b = req_at_ctx(&mut p, "textDocument/references", "a.cpp", "~Obj() override;", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&refs_b), ["a.cpp:10", "a.cpp:12", "a.cpp:13", "a.cpp:2", "a.cpp:4", "a.cpp:8"], "{refs_b}");

        let prep_b = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "~Obj() override;", 0);
        let inc_b = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_b["result"][0]}));
        let mut callers_b: Vec<&str> = inc_b["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        callers_b.sort();
        assert_eq!(callers_b, ["destroy_a", "destroy_b"], "{inc_b}");

        // Cross-named virtual destructor family: `~DerivedV` incomingCalls includes `destroy_base`.
        let prep_dv = req_at(&mut p, "textDocument/prepareCallHierarchy", "a.cpp", "~DerivedV()", 0);
        let inc_dv = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_dv["result"][0]}));
        let callers_dv: Vec<&str> = inc_dv["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        assert_eq!(callers_dv, ["destroy_base"], "{inc_dv}");

        // Rename on `b::Obj::~Obj` MUST stay atomic to `b::Obj` ONLY — never touching `a::Obj`!
        let r = p.client.request(
            "textDocument/rename",
            json!({"textDocument": {"uri": p.uri("a.cpp")}, "position": pos_of(src, "~Obj() override;", 0), "newName": "SubObj"}),
        );
        let edits = r["result"]["changes"][p.uri("a.cpp").as_str().unwrap()].as_array().unwrap();
        let li = LineIndex::new(src);
        let mut spans: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                let s = position_to_offset(src, &li, e["range"]["start"]["line"].as_u64().unwrap() as u32, e["range"]["start"]["character"].as_u64().unwrap() as u32) as usize;
                let en = position_to_offset(src, &li, e["range"]["end"]["line"].as_u64().unwrap() as u32, e["range"]["end"]["character"].as_u64().unwrap() as u32) as usize;
                (s, en, e["newText"].as_str().unwrap())
            })
            .collect();
        spans.sort_by_key(|x| x.0);
        let mut renamed = src.to_owned();
        for &(s, en, rep) in spans.iter().rev() {
            renamed.replace_range(s..en, rep);
        }
        assert!(renamed.contains("namespace a {\nstruct Obj {\n    virtual ~Obj();\n};\nObj::~Obj() {}\n}"));
        assert!(renamed.contains("void destroy_a(a::Obj* p) { p->~Obj(); }"));
        assert!(renamed.contains("struct SubObj : a::Obj {\n    ~SubObj() override;\n};\nSubObj::~SubObj() {}"));
        assert!(renamed.contains("void destroy_b(b::SubObj* q) { q->~SubObj(); }"));
    }

    #[test]
    fn review_12_static_cast_value_record_and_symmetric_member_init_incoming_calls() {
        let inner_h = concat!(
            "#pragma once\n",
            "struct Inner {\n",
            "    Inner();\n",
            "    Inner(int v);\n",
            "};\n",
            "struct Explicit {\n",
            "    explicit Explicit(int x);\n",
            "    Explicit(const char* s);\n",
            "};\n",
        );
        let holder_h = concat!(
            "#pragma once\n",
            "#include \"inner.h\"\n",
            "struct Holder {\n",
            "    Inner field;\n",
            "    Holder(int x);\n",
            "};\n",
        );
        // Note: `holder.cpp` does NOT even spell `Inner`, yet `: field(x)` calls `Inner(int v)`!
        let holder_cpp = concat!(
            "#include \"holder.h\"\n",
            "Inner::Inner() {}\n",
            "Inner::Inner(int v) {}\n",
            "Explicit::Explicit(int x) {}\n",
            "Explicit::Explicit(const char* s) {}\n",
            "Holder::Holder(int x) : field(x) {}\n",
            "void casts() {\n",
            "    auto c = static_cast<Explicit>(1);\n",
            "    auto* p = static_cast<Explicit*>(nullptr);\n",
            "}\n",
        );
        let mut p = Project::new(
            &[("inner.h", inner_h), ("holder.h", holder_h), ("holder.cpp", holder_cpp)],
            &["holder.cpp"],
        );

        // 12a: `static_cast<Explicit>(1)` resolves to `Explicit::Explicit(int x)` (holder.cpp:3), while `static_cast<Explicit*>` resolves to `struct Explicit` (inner.h:5).
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "holder.cpp", "Explicit>(1)", 0)), ["holder.cpp:3"]);
        assert_eq!(locs(&req_at(&mut p, "textDocument/definition", "holder.cpp", "Explicit*>(nullptr)", 0)), ["inner.h:5"]);
        let exp_refs = req_at_ctx(&mut p, "textDocument/references", "inner.h", "Explicit(int x);", 0, json!({"includeDeclaration": true}));
        assert_eq!(locs(&exp_refs), ["holder.cpp:3", "holder.cpp:7", "inner.h:6"], "{exp_refs}");

        // 12b: `: field(x)` is symmetric — outgoingCalls(Holder(int)) has Inner(int), AND incomingCalls(Inner(int)) has Holder!
        let prep_inner = req_at(&mut p, "textDocument/prepareCallHierarchy", "inner.h", "Inner(int v);", 0);
        let inc_inner = p.client.request("callHierarchy/incomingCalls", json!({"item": prep_inner["result"][0]}));
        let callers: Vec<&str> = inc_inner["result"].as_array().unwrap().iter().map(|c| c["from"]["name"].as_str().unwrap()).collect();
        assert_eq!(callers, ["Holder"], "{inc_inner}");
    }
}

fn pos_tuple(p: &Value) -> (u64, u64) {
    (p["line"].as_u64().unwrap(), p["character"].as_u64().unwrap())
}

fn range_encloses(outer: &Value, inner: &Value) -> bool {
    let os = pos_tuple(&outer["start"]);
    let oe = pos_tuple(&outer["end"]);
    let is = pos_tuple(&inner["start"]);
    let ie = pos_tuple(&inner["end"]);
    os <= is && ie <= oe && os <= oe && is <= ie
}

#[test]
fn document_symbol_hierarchical_tree_when_supported_and_flat_fallback() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "namespace N {\n",               // 0
        "struct S {\n",                  // 1
        "  int field;\n",                // 2
        "  void method() {\n",           // 3
        "    field = 1;\n",              // 4
        "  }\n",                         // 5
        "  void ext();\n",               // 6
        "};\n",                          // 7
        "enum class E {\n",              // 8
        "  A,\n",                        // 9
        "  B\n",                         // 10
        "};\n",                          // 11
        "}\n",                           // 12
        "void N::S::ext() {\n",          // 13
        "  field = 2;\n",                // 14
        "}\n",                           // 15
        "namespace {\n",                 // 16
        "int hidden_var;\n",             // 17
        "}\n",                           // 18
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let mut hier = Client::with_caps(
        &root,
        json!({"textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}),
    );
    hier.open(&a, src);
    let r = hier.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let roots = r["result"].as_array().expect("DocumentSymbol[]");
    assert_eq!(roots.len(), 3, "expected N, out-of-line ext, and unnamed-namespace hidden_var as roots: {r}");
    assert!(roots.iter().any(|n| n["name"] == "hidden_var"), "unnamed-namespace variable should appear at root: {r}");

    // Validate LSP DocumentSymbol invariants on every node recursively.
    fn check_node(node: &Value) {
        let name = node["name"].as_str().expect("non-empty string name");
        assert!(!name.is_empty(), "VS Code rejects empty DocumentSymbol.name: {node}");
        assert!(node.get("location").is_none(), "DocumentSymbol must not have location: {node}");
        assert!(node["range"].is_object() && node["selectionRange"].is_object(), "missing ranges: {node}");
        assert!(range_encloses(&node["range"], &node["selectionRange"]), "range must enclose selectionRange: {node}");
        if let Some(ch) = node.get("children") {
            let arr = ch.as_array().unwrap();
            assert!(!arr.is_empty(), "omit empty children array: {node}");
            for c in arr {
                check_node(c);
            }
        }
    }
    for n in roots {
        check_node(n);
    }

    // Check tree structure: N -> [S -> [field, method, ext], E -> [A, B]].
    let ns_n = roots.iter().find(|n| n["name"] == "N").expect("namespace N");
    assert_eq!(ns_n["range"]["start"]["line"], 0);
    assert_eq!(ns_n["range"]["end"]["line"], 12);
    assert_eq!(ns_n["selectionRange"]["start"]["line"], 0);
    assert_eq!(ns_n["selectionRange"]["end"]["line"], 0);

    let n_children = ns_n["children"].as_array().expect("N children");
    let st_s = n_children.iter().find(|n| n["name"] == "S").expect("struct S");
    assert_eq!(st_s["range"]["start"]["line"], 1);
    assert_eq!(st_s["range"]["end"]["line"], 7);
    assert_eq!(st_s["selectionRange"]["start"]["line"], 1);
    assert_eq!(st_s["selectionRange"]["end"]["line"], 1);

    let s_names: Vec<&str> = st_s["children"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(s_names, ["field", "method", "ext"]);
    let method = &st_s["children"][1];
    assert_eq!(method["range"]["start"]["line"], 3);
    assert_eq!(method["range"]["end"]["line"], 5);
    assert_eq!(method["selectionRange"]["start"]["line"], 3);
    assert_eq!(method["selectionRange"]["end"]["line"], 3);
    assert!(st_s["children"][0].get("children").is_none(), "leaf field has no children");

    let en_e = n_children.iter().find(|n| n["name"] == "E").expect("enum E");
    let e_names: Vec<&str> = en_e["children"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(e_names, ["A", "B"]);

    // Out-of-line definition at root level has multi-line range and optional detail naming canonical parent.
    let ext_def = roots.iter().find(|n| n["name"] == "ext").expect("out-of-line ext");
    assert_eq!(ext_def["range"]["start"]["line"], 13);
    assert_eq!(ext_def["range"]["end"]["line"], 15);
    assert_eq!(ext_def["detail"], "N::S");

    // Flat fallback when client does not advertise hierarchicalDocumentSymbolSupport.
    let mut flat = Client::new(&root);
    flat.open(&a, src);
    let rf = flat.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let items = rf["result"].as_array().expect("SymbolInformation[]");
    assert!(items.len() >= 8, "{rf}");
    for item in items {
        assert!(item["location"].is_object(), "flat SymbolInformation must have location: {item}");
        assert!(item.get("selectionRange").is_none() && item.get("children").is_none(), "flat item must not be DocumentSymbol: {item}");
    }
}

#[test]
fn type_hierarchy_item_range_spans_full_class_extent() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "struct A {\n",      // 0
        "  int a;\n",        // 1
        "};\n",              // 2
        "struct B : A {\n",  // 3
        "  int x;\n",        // 4
        "};\n",              // 5
        "struct C : B {\n",  // 6
        "  int c;\n",        // 7
        "};\n",              // 8
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let prep = c.request("textDocument/prepareTypeHierarchy", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(src, "B :", 0)}));
    let b_item = &prep["result"][0];
    assert_eq!(b_item["name"], "B");
    assert_eq!(b_item["range"]["start"]["line"], 3, "{b_item}");
    assert_eq!(b_item["range"]["end"]["line"], 5, "{b_item}");
    assert_eq!(b_item["selectionRange"]["start"], json!({"line": 3, "character": 7}), "{b_item}");
    assert_eq!(b_item["selectionRange"]["end"], json!({"line": 3, "character": 8}), "{b_item}");
    assert!(range_encloses(&b_item["range"], &b_item["selectionRange"]));

    let supers = c.request("typeHierarchy/supertypes", json!({"item": b_item}));
    let a_item = &supers["result"][0];
    assert_eq!(a_item["name"], "A");
    assert_eq!(a_item["range"]["start"]["line"], 0, "{a_item}");
    assert_eq!(a_item["range"]["end"]["line"], 2, "{a_item}");
    assert_eq!(a_item["selectionRange"]["start"], json!({"line": 0, "character": 7}), "{a_item}");
    assert_eq!(a_item["selectionRange"]["end"], json!({"line": 0, "character": 8}), "{a_item}");
    assert!(range_encloses(&a_item["range"], &a_item["selectionRange"]));

    let subs = c.request("typeHierarchy/subtypes", json!({"item": b_item}));
    let c_item = &subs["result"][0];
    assert_eq!(c_item["name"], "C");
    assert_eq!(c_item["range"]["start"]["line"], 6, "{c_item}");
    assert_eq!(c_item["range"]["end"]["line"], 8, "{c_item}");
    assert_eq!(c_item["selectionRange"]["start"], json!({"line": 6, "character": 7}), "{c_item}");
    assert_eq!(c_item["selectionRange"]["end"], json!({"line": 6, "character": 8}), "{c_item}");
    assert!(range_encloses(&c_item["range"], &c_item["selectionRange"]));
}

#[test]
fn navigation_returns_location_link_when_client_supports_links() {
    let (_d, root) = tmp();
    let h = format!("{root}/s.h");
    let a = format!("{root}/a.cpp");
    let hsrc = concat!(
        "#pragma once\n",              // 0
        "struct Base {\n",             // 1
        "  virtual void act();\n",     // 2
        "};\n",                        // 3
        "struct Sub : Base {\n",       // 4
        "  void act() override;\n",    // 5
        "};\n",                        // 6
    );
    let asrc = concat!(
        "#include \"s.h\"\n",          // 0
        "void Base::act() {\n",        // 1
        "  int k = 1;\n",              // 2
        "}\n",                         // 3
        "void Sub::act() {\n",         // 4
        "  int m = 2;\n",              // 5
        "}\n",                         // 6
        "int inline_fn() {\n",         // 7
        "  return 42;\n",              // 8
        "}\n",                         // 9
        "void run(Base* b, Sub s) {\n",// 10
        "  int local_v = 10;\n",       // 11
        "  b->act();\n",               // 12
        "  int r = local_v;\n",        // 13
        "  s.act();\n",                // 14
        "}\n",                         // 15
    );
    std::fs::write(&h, hsrc).unwrap();
    std::fs::write(&a, asrc).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let mut c = Client::with_caps(
        &root,
        json!({"textDocument": {
            "definition": {"linkSupport": true},
            "declaration": {"linkSupport": true},
            "implementation": {"linkSupport": true},
            "typeDefinition": {"linkSupport": true},
        }}),
    );
    c.open(&h, hsrc);
    c.open(&a, asrc);

    let check_link = |link: &Value, expected_uri: &str| {
        assert!(link.get("uri").is_none() && link.get("range").is_none(), "expected LocationLink, got Location: {link}");
        assert_eq!(link["targetUri"], expected_uri, "{link}");
        assert!(link["originSelectionRange"].is_object(), "missing originSelectionRange: {link}");
        assert!(link["targetRange"].is_object() && link["targetSelectionRange"].is_object(), "{link}");
        assert!(range_encloses(&link["targetRange"], &link["targetSelectionRange"]), "targetRange must enclose targetSelectionRange: {link}");
    };

    // 1. textDocument/definition on `b->act()` -> LocationLink to `Base::act()` in a.cpp.
    let def = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "b->act", 0)
        .as_object().map(|m| json!({"line": m["line"], "character": m["character"].as_u64().unwrap() + 3})).unwrap()}));
    let def_links = def["result"].as_array().unwrap();
    assert_eq!(def_links.len(), 1, "{def}");
    check_link(&def_links[0], &path_to_uri(&a));
    assert_eq!(def_links[0]["originSelectionRange"]["start"]["line"], 12);
    assert_eq!(def_links[0]["targetRange"]["start"]["line"], 1);
    assert_eq!(def_links[0]["targetRange"]["end"]["line"], 3);
    assert_eq!(def_links[0]["targetSelectionRange"]["start"]["line"], 1);
    assert_eq!(def_links[0]["targetSelectionRange"]["end"]["line"], 1);

    // 2. textDocument/declaration on `Base::act()` in a.cpp -> LocationLink to `s.h:2`.
    let decl = c.request("textDocument/declaration", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "act() {", 0)}));
    let decl_links = decl["result"].as_array().unwrap();
    assert_eq!(decl_links.len(), 1, "{decl}");
    check_link(&decl_links[0], &path_to_uri(&h));
    assert_eq!(decl_links[0]["originSelectionRange"]["start"]["line"], 1);
    assert_eq!(decl_links[0]["targetSelectionRange"]["start"]["line"], 2);

    // 3. textDocument/implementation on `Base::act()` in s.h -> LocationLink to `Sub::act()` in a.cpp.
    let imp = c.request("textDocument/implementation", json!({"textDocument": {"uri": path_to_uri(&h)}, "position": pos_of(hsrc, "act();", 0)}));
    let imp_links = imp["result"].as_array().unwrap();
    assert_eq!(imp_links.len(), 1, "{imp}");
    check_link(&imp_links[0], &path_to_uri(&a));
    assert_eq!(imp_links[0]["originSelectionRange"]["start"]["line"], 2);
    assert_eq!(imp_links[0]["targetRange"]["start"]["line"], 4);
    assert_eq!(imp_links[0]["targetRange"]["end"]["line"], 6);
    assert_eq!(imp_links[0]["targetSelectionRange"]["start"]["line"], 4);
    assert_eq!(imp_links[0]["targetSelectionRange"]["end"]["line"], 4);

    // 4. textDocument/typeDefinition on `s` in `s.act()` -> LocationLink to `struct Sub` in s.h (lines 4..6).
    let tdef = c.request("textDocument/typeDefinition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "s.act()", 0)}));
    let tdef_links = tdef["result"].as_array().unwrap();
    assert_eq!(tdef_links.len(), 1, "{tdef}");
    check_link(&tdef_links[0], &path_to_uri(&h));
    assert_eq!(tdef_links[0]["originSelectionRange"]["start"]["line"], 14);
    assert_eq!(tdef_links[0]["targetRange"]["start"]["line"], 4);
    assert_eq!(tdef_links[0]["targetRange"]["end"]["line"], 6);
    assert_eq!(tdef_links[0]["targetSelectionRange"]["start"]["line"], 4);
    assert_eq!(tdef_links[0]["targetSelectionRange"]["end"]["line"], 4);

    // 5. Local variable definition -> LocationLink with originSelectionRange.
    let ldef = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "local_v;", 0)}));
    let ldef_links = ldef["result"].as_array().unwrap();
    assert_eq!(ldef_links.len(), 1, "{ldef}");
    check_link(&ldef_links[0], &path_to_uri(&a));
    assert_eq!(ldef_links[0]["originSelectionRange"]["start"]["line"], 13);
    assert_eq!(ldef_links[0]["targetSelectionRange"]["start"]["line"], 11);

    // 6. stay_put still returns [] on an inline definition and on a local's own declaration.
    let stay_fn = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "inline_fn", 0)}));
    assert_eq!(stay_fn["result"], json!([]), "stay_put must preserve [] with linkSupport");
    let stay_local = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "local_v =", 0)}));
    assert_eq!(stay_local["result"], json!([]), "stay_put for local decl must preserve [] with linkSupport");

    // 7. Deferred pending comment edit inside a target function's body still returns a valid LocationLink (targetRange falls back to targetSelectionRange).
    let edited = asrc.replace("  int k = 1;\n", "  // pending edit\n  int k = 1;\n");
    c.change(&a, &edited);
    let p_act = pos_of(&edited, "b->act", 0);
    let p_act = json!({"line": p_act["line"], "character": p_act["character"].as_u64().unwrap() + 3});
    let def_stale = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": p_act}));
    let idx = c.server.index().unwrap();
    let fi = idx.file_index(&a).unwrap();
    assert_ne!(idx.files[fi].content_hash, lightspeed::base::hash::hash_bytes(edited.as_bytes()), "comment edit inside body must stay deferred");
    let stale_links = def_stale["result"].as_array().unwrap();
    assert_eq!(stale_links.len(), 1, "deferred body edit must still return a LocationLink: {def_stale}");
    check_link(&stale_links[0], &path_to_uri(&a));
    assert_eq!(stale_links[0]["targetSelectionRange"]["start"]["line"], 1);
    assert_eq!(stale_links[0]["targetRange"], stale_links[0]["targetSelectionRange"], "straddled extent must fall back to targetSelectionRange");
    assert_eq!(stale_links[0]["originSelectionRange"]["start"]["line"], 13);

    // 8. Per-method capability gating: client with only definition.linkSupport gets LocationLink for definition and Location for declaration.
    let mut partial = Client::with_caps(&root, json!({"textDocument": {"definition": {"linkSupport": true}}}));
    partial.open(&a, asrc);
    let d_def = partial.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "local_v;", 0)}));
    assert!(d_def["result"][0].get("targetUri").is_some(), "{d_def}");
    let d_decl = partial.request("textDocument/declaration", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "act() {", 0)}));
    assert!(d_decl["result"][0].get("uri").is_some() && d_decl["result"][0].get("targetUri").is_none(), "{d_decl}");
}

#[test]
fn document_symbol_edge_cases_anon_dtor_reopened_utf16_empty_and_cross_file_detail() {
    let (_d, root) = tmp();
    let h = format!("{root}/shape.h");
    let a = format!("{root}/a.cpp");
    let empty = format!("{root}/empty.cpp");
    let hsrc = "#pragma once\nstruct Shape {\n  virtual float area();\n};\n";
    let asrc = concat!(
        "#include \"shape.h\"\n",                                    // 0
        "#define TOP_MACRO 1\n",                                     // 1
        "struct { int a; } very_long_declarator_name;\n",            // 2
        "struct Widget {\n",                                         // 3
        "  ~Widget();\n",                                            // 4
        "  ~ /* c */ Widget(int);\n",                                // 5
        "};\n",                                                      // 6
        "Widget::~ /* c */ Widget() {\n",                            // 7
        "}\n",                                                       // 8
        "namespace N { int x; }\n",                                  // 9
        "namespace N { int y; }\n",                                  // 10
        "float Shape::area() {\n",                                   // 11
        "  return 1.0f;\n",                                          // 12
        "}\n",                                                       // 13
        "int /* 😀 */ emoji_fn() { return 1; }\n",                   // 14
    );
    std::fs::write(&h, hsrc).unwrap();
    std::fs::write(&a, asrc).unwrap();
    std::fs::write(&empty, "").unwrap();
    write_cdb_for(&root, &["a.cpp", "empty.cpp"]);

    let mut c = Client::with_caps(
        &root,
        json!({"textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}}}),
    );
    c.open(&h, hsrc);
    c.open(&a, asrc);
    c.open(&empty, "");

    // Empty file returns [].
    let re = c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&empty)}}));
    assert_eq!(re["result"], json!([]), "{re}");

    let r = c.request("textDocument/documentSymbol", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let roots = r["result"].as_array().expect("DocumentSymbol[]");

    // Macro at line 1 appears first in source order.
    assert_eq!(roots[0]["name"], "TOP_MACRO", "macro should be sorted in source order: {roots:?}");

    // Synthetic `<anon very_long_declarator_name>` record: selectionRange is `struct` (0..6),
    // range does NOT overshoot past `}` (end char <= 17, before `very_long_declarator_name`).
    let anon = roots.iter().find(|n| n["name"] == "<anon very_long_declarator_name>").expect("anon record");
    assert_eq!(anon["selectionRange"]["start"], json!({"line": 2, "character": 0}), "{anon}");
    assert_eq!(anon["selectionRange"]["end"], json!({"line": 2, "character": 6}), "{anon}");
    assert_eq!(anon["range"]["start"], json!({"line": 2, "character": 0}), "{anon}");
    assert_eq!(anon["range"]["end"]["line"], 2, "{anon}");
    assert!(anon["range"]["end"]["character"].as_u64().unwrap() <= 17, "anon record range must not stretch past closing brace: {anon}");
    assert!(range_encloses(&anon["range"], &anon["selectionRange"]));
    let anon_children = anon["children"].as_array().expect("anon field child");
    assert_eq!(anon_children.len(), 1);
    assert_eq!(anon_children[0]["name"], "a");

    // Destructor `~Widget` inside struct and spaced/commented out-of-line `Widget::~ /* c */ Widget()`.
    let widget = roots.iter().find(|n| n["name"] == "Widget").expect("Widget");
    let dtor_in = widget["children"].as_array().unwrap().iter().find(|n| n["name"] == "~Widget").expect("~Widget in class");
    assert_eq!(dtor_in["selectionRange"]["start"], json!({"line": 4, "character": 2}), "{dtor_in}");
    assert_eq!(dtor_in["selectionRange"]["end"], json!({"line": 4, "character": 9}), "{dtor_in}");
    assert!(range_encloses(&dtor_in["range"], &dtor_in["selectionRange"]));

    let dtor_out = roots.iter().find(|n| n["name"] == "~Widget").expect("out-of-line ~Widget");
    assert_eq!(dtor_out["selectionRange"]["start"], json!({"line": 7, "character": 8}), "{dtor_out}");
    assert_eq!(dtor_out["selectionRange"]["end"], json!({"line": 7, "character": 24}), "{dtor_out}");
    assert_eq!(dtor_out["range"]["start"]["line"], 7, "{dtor_out}");
    assert_eq!(dtor_out["range"]["end"]["line"], 8, "{dtor_out}");
    assert!(range_encloses(&dtor_out["range"], &dtor_out["selectionRange"]));
    assert_eq!(dtor_out["detail"], "Widget");

    // Reopened `namespace N`: two separate roots with `[x]` and `[y]`.
    let ns_nodes: Vec<&Value> = roots.iter().filter(|n| n["name"] == "N").collect();
    assert_eq!(ns_nodes.len(), 2, "reopened namespace should emit 2 roots: {roots:?}");
    assert_eq!(ns_nodes[0]["children"][0]["name"], "x");
    assert_eq!(ns_nodes[1]["children"][0]["name"], "y");
    assert_eq!(ns_nodes[0]["range"]["start"]["line"], 9);
    assert_eq!(ns_nodes[1]["range"]["start"]["line"], 10);

    // Out-of-line definition whose parent class `Shape` lives in separate header `shape.h`.
    let area = roots.iter().find(|n| n["name"] == "area").expect("Shape::area");
    assert_eq!(area["detail"], "Shape", "{area}");
    assert_eq!(area["range"]["start"]["line"], 11);
    assert_eq!(area["range"]["end"]["line"], 13);

    // UTF-16 surrogate pair (`😀` = 2 UTF-16 units): `int /* 😀 */ emoji_fn` -> cols 13..21.
    let emoji = roots.iter().find(|n| n["name"] == "emoji_fn").expect("emoji_fn");
    assert_eq!(emoji["selectionRange"]["start"], json!({"line": 14, "character": 13}), "{emoji}");
    assert_eq!(emoji["selectionRange"]["end"], json!({"line": 14, "character": 21}), "{emoji}");
    assert!(range_encloses(&emoji["range"], &emoji["selectionRange"]));
}

#[test]
fn location_link_destructor_tilde_and_cross_file_deferred_edit() {
    let (_d, root) = tmp();
    let h = format!("{root}/w.h");
    let a = format!("{root}/a.cpp");
    let hsrc = concat!(
        "#pragma once\n",                // 0
        "struct Widget {\n",             // 1
        "  ~Widget();\n",                // 2
        "  int val;\n",                  // 3
        "};\n",                          // 4
    );
    let asrc = concat!(
        "#include \"w.h\"\n",            // 0
        "Widget::~ /* c */ Widget() {\n",// 1
        "  val = 0;\n",                  // 2
        "}\n",                           // 3
        "void kill(Widget* p) {\n",      // 4
        "  p->~Widget();\n",             // 5
        "  p->~ /* c */ Widget();\n",    // 6
        "  int x = p->val;\n",           // 7
        "}\n",                           // 8
    );
    std::fs::write(&h, hsrc).unwrap();
    std::fs::write(&a, asrc).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let mut c = Client::with_caps(
        &root,
        json!({"textDocument": {
            "definition": {"linkSupport": true},
            "declaration": {"linkSupport": true},
        }}),
    );
    c.open(&h, hsrc);
    c.open(&a, asrc);

    // Cursor on `'~'` of `p->~Widget()` -> originSelectionRange spans `~Widget` (cols 5..12) and contains cursor.
    let pos_tilde1 = pos_of(asrc, "~Widget();", 0);
    let r1 = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_tilde1}));
    let l1 = &r1["result"][0];
    assert_eq!(l1["targetUri"], path_to_uri(&a), "{r1}");
    assert_eq!(l1["originSelectionRange"]["start"], json!({"line": 5, "character": 5}), "{l1}");
    assert_eq!(l1["originSelectionRange"]["end"], json!({"line": 5, "character": 12}), "{l1}");
    assert!(range_encloses(&l1["originSelectionRange"], &json!({"start": pos_tilde1, "end": pos_tilde1})), "origin must contain cursor on ~: {l1}");
    assert_eq!(l1["targetSelectionRange"]["start"], json!({"line": 1, "character": 8}), "{l1}");
    assert_eq!(l1["targetSelectionRange"]["end"], json!({"line": 1, "character": 24}), "{l1}");
    assert!(range_encloses(&l1["targetRange"], &l1["targetSelectionRange"]));

    // Cursor on `'~'` of `p->~ /* c */ Widget()` -> originSelectionRange spans `~ /* c */ Widget` (cols 5..21).
    let pos_tilde2 = pos_of(asrc, "~ /* c */ Widget();", 0);
    let r2 = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_tilde2}));
    let l2 = &r2["result"][0];
    assert_eq!(l2["originSelectionRange"]["start"], json!({"line": 6, "character": 5}), "{l2}");
    assert_eq!(l2["originSelectionRange"]["end"], json!({"line": 6, "character": 21}), "{l2}");
    assert!(range_encloses(&l2["originSelectionRange"], &json!({"start": pos_tilde2, "end": pos_tilde2})), "origin must contain cursor on ~: {l2}");

    // Cursor on `'~'` of `Widget::~ /* c */ Widget()` for declaration -> origin spans `~ /* c */ Widget`, target is `w.h:2`.
    let pos_decl = pos_of(asrc, "~ /* c */ Widget() {", 0);
    let rd = c.request("textDocument/declaration", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_decl}));
    let ld = &rd["result"][0];
    assert_eq!(ld["targetUri"], path_to_uri(&h), "{rd}");
    assert_eq!(ld["originSelectionRange"]["start"], json!({"line": 1, "character": 8}), "{ld}");
    assert_eq!(ld["originSelectionRange"]["end"], json!({"line": 1, "character": 24}), "{ld}");
    assert_eq!(ld["targetSelectionRange"]["start"], json!({"line": 2, "character": 2}), "{ld}");
    assert_eq!(ld["targetSelectionRange"]["end"], json!({"line": 2, "character": 9}), "{ld}");

    // Cross-file deferred comment edit: edit `w.h` with comments while navigating from `a.cpp`.
    let edited_h = hsrc.replace("struct Widget {\n", "// doc 1\n// doc 2\nstruct Widget {\n");
    c.change(&h, &edited_h);
    let r_xf = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, "val;", 0)}));
    let idx = c.server.index().unwrap();
    let hfi = idx.file_index(&h).unwrap();
    assert_ne!(idx.files[hfi].content_hash, lightspeed::base::hash::hash_bytes(edited_h.as_bytes()), "header comment edit must stay deferred");
    let l_xf = &r_xf["result"][0];
    assert_eq!(l_xf["targetUri"], path_to_uri(&h), "{r_xf}");
    assert_eq!(l_xf["targetSelectionRange"]["start"]["line"], 5, "val shifted down by 2 comment lines: {l_xf}");
    assert!(range_encloses(&l_xf["targetRange"], &l_xf["targetSelectionRange"]), "{l_xf}");
    assert_eq!(l_xf["originSelectionRange"]["start"]["line"], 7, "{l_xf}");
}

#[test]
fn references_honors_include_declaration_false_for_symbols_locals_ctors_dtors() {
    let (_d, root) = tmp();
    let h = format!("{root}/widget.h");
    let a = format!("{root}/widget.cpp");
    let hsrc = concat!(
        "#pragma once\n",                          // 0
        "int free_fn(int x);\n",                   // 1
        "struct Base {\n",                         // 2
        "  virtual int area() const;\n",           // 3
        "};\n",                                    // 4
        "struct Derived : Base {\n",               // 5
        "  int area() const override;\n",          // 6
        "};\n",                                    // 7
        "struct Widget {\n",                       // 8
        "  Widget(int v);\n",                      // 9
        "  ~Widget();\n",                          // 10
        "};\n",                                    // 11
    );
    let asrc = concat!(
        "#include \"widget.h\"\n",                                        // 0
        "int free_fn(int x) { return x + 1; }\n",                         // 1
        "int Base::area() const { return 1; }\n",                         // 2
        "int Derived::area() const { return 2; }\n",                      // 3
        "Widget::Widget(int v) {}\n",                                     // 4
        "Widget::~Widget() {}\n",                                         // 5
        "int compute(int n) {\n",                                         // 6
        "  int local = n;\n",                                             // 7
        "  return local + local + free_fn(n);\n",                         // 8
        "}\n",                                                            // 9
        "int use(Base* b, Widget* p) {\n",                                // 10
        "  Widget w(42);\n",                                              // 11
        "  p->~Widget();\n",                                              // 12
        "  return b->area();\n",                                          // 13
        "}\n",                                                            // 14
    );
    std::fs::write(&h, hsrc).unwrap();
    std::fs::write(&a, asrc).unwrap();
    write_cdb_for(&root, &["widget.cpp"]);
    let mut c = Client::new(&root);
    c.open(&h, hsrc);
    c.open(&a, asrc);

    let refs = |c: &mut Client, file: &str, src: &str, needle: &str, nth: usize, ctx: Option<Value>| -> Vec<(String, u64)> {
        let mut params = json!({"textDocument": {"uri": path_to_uri(file)}, "position": pos_of(src, needle, nth)});
        if let Some(ctx) = ctx {
            params["context"] = ctx;
        }
        let r = c.request("textDocument/references", params);
        let mut v: Vec<(String, u64)> = r["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_owned(), l["range"]["start"]["line"].as_u64().unwrap()))
            .collect();
        v.sort();
        v
    };

    // Free function: decl widget.h:1, def widget.cpp:1, call widget.cpp:8.
    let all_free = vec![("widget.cpp".into(), 1), ("widget.cpp".into(), 8), ("widget.h".into(), 1)];
    assert_eq!(refs(&mut c, &a, asrc, "free_fn(n)", 0, Some(json!({"includeDeclaration": true}))), all_free);
    assert_eq!(refs(&mut c, &a, asrc, "free_fn(n)", 0, None), all_free, "omitted context defaults to includeDeclaration=true");
    assert_eq!(refs(&mut c, &a, asrc, "free_fn(n)", 0, Some(json!({"includeDeclaration": null}))), all_free, "non-bool defaults to true");
    assert_eq!(refs(&mut c, &a, asrc, "free_fn(n)", 0, Some(json!({"includeDeclaration": false}))), vec![("widget.cpp".into(), 8)]);

    // Virtual method family + out-of-line defs: decls h:3, h:6, defs cpp:2, cpp:3, call cpp:13.
    let all_area = vec![
        ("widget.cpp".into(), 2),
        ("widget.cpp".into(), 3),
        ("widget.cpp".into(), 13),
        ("widget.h".into(), 3),
        ("widget.h".into(), 6),
    ];
    assert_eq!(refs(&mut c, &a, asrc, "area()", 2, Some(json!({"includeDeclaration": true}))), all_area);
    assert_eq!(refs(&mut c, &a, asrc, "area()", 2, Some(json!({"includeDeclaration": false}))), vec![("widget.cpp".into(), 13)]);

    // Parameter `n`: decl cpp:6, uses cpp:7 and cpp:8.
    assert_eq!(refs(&mut c, &a, asrc, "n)", 0, Some(json!({"includeDeclaration": true}))).len(), 3);
    assert_eq!(
        refs(&mut c, &a, asrc, "n)", 0, Some(json!({"includeDeclaration": false}))),
        vec![("widget.cpp".into(), 7), ("widget.cpp".into(), 8)]
    );

    // Local variable `local`: decl cpp:7, two uses on cpp:8.
    assert_eq!(refs(&mut c, &a, asrc, "local = n", 0, Some(json!({"includeDeclaration": true}))).len(), 3);
    assert_eq!(
        refs(&mut c, &a, asrc, "local = n", 0, Some(json!({"includeDeclaration": false}))),
        vec![("widget.cpp".into(), 8), ("widget.cpp".into(), 8)]
    );

    // Constructor `Widget(int)`: decl h:9, out-of-line def cpp:4, construction site cpp:11.
    assert_eq!(
        refs(&mut c, &h, hsrc, "Widget(int v);", 0, Some(json!({"includeDeclaration": true}))),
        vec![("widget.cpp".into(), 4), ("widget.cpp".into(), 11), ("widget.h".into(), 9)]
    );
    assert_eq!(
        refs(&mut c, &h, hsrc, "Widget(int v);", 0, Some(json!({"includeDeclaration": false}))),
        vec![("widget.cpp".into(), 11)]
    );

    // Destructor `~Widget()`: decl h:10, out-of-line def cpp:5, explicit call cpp:12.
    assert_eq!(
        refs(&mut c, &h, hsrc, "~Widget();", 0, Some(json!({"includeDeclaration": true}))),
        vec![("widget.cpp".into(), 5), ("widget.cpp".into(), 12), ("widget.h".into(), 10)]
    );
    assert_eq!(
        refs(&mut c, &h, hsrc, "~Widget();", 0, Some(json!({"includeDeclaration": false}))),
        vec![("widget.cpp".into(), 12)]
    );
}

#[test]
fn rename_rejects_cpp_keywords_and_allows_contextual_keywords() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let asrc = "int global_var = 1;\nint f(int param) {\n  int local_var = param + global_var;\n  return local_var;\n}\n";
    std::fs::write(&a, asrc).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, asrc);

    for target in ["global_var", "local_var"] {
        for kw in ["class", "int", "return", "nullptr", "static_cast", "and"] {
            let r = c.request(
                "textDocument/rename",
                json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, target, 0), "newName": kw}),
            );
            assert_eq!(r["error"]["code"], -32803, "renaming `{target}` to reserved keyword `{kw}` must fail: {r}");
        }
        for contextual in ["override", "final"] {
            let r = c.request(
                "textDocument/rename",
                json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(asrc, target, 0), "newName": contextual}),
            );
            assert!(r.get("error").is_none(), "contextual keyword `{contextual}` should be allowed: {r}");
            assert!(r["result"]["changes"][path_to_uri(&a)].as_array().is_some_and(|e| e.len() == 2), "{r}");
        }
    }
}

#[test]
fn prepare_rename_rejects_override_of_outside_workspace_base() {
    let (_ext_d, ext_root) = tmp();
    let (_ws_d, ws_root) = tmp();
    let base_h = format!("{ext_root}/base.h");
    let app_cpp = format!("{ws_root}/app.cpp");
    let bsrc = "#pragma once\nstruct ExtBase {\n  virtual void run();\n};\n";
    let asrc = concat!(
        "#include \"base.h\"\n",
        "struct LocalDerived : ExtBase {\n",
        "  void run() override {}\n",
        "  void local_only() {}\n",
        "};\n",
    );
    std::fs::write(&base_h, bsrc).unwrap();
    std::fs::write(&app_cpp, asrc).unwrap();
    std::fs::write(
        format!("{ws_root}/compile_commands.json"),
        serde_json::to_string(&json!([{
            "directory": ws_root,
            "file": "app.cpp",
            "arguments": ["clang++", "-std=c++20", format!("-I{ext_root}"), "-c", "app.cpp"],
        }]))
        .unwrap(),
    )
    .unwrap();

    let mut c = Client::new(&ws_root);
    c.open(&app_cpp, asrc);

    // Override of an outside-workspace base method: both rename AND prepareRename must refuse.
    let run_pos = pos_of(asrc, "run() override", 0);
    let prep = c.request("textDocument/prepareRename", json!({"textDocument": {"uri": path_to_uri(&app_cpp)}, "position": run_pos}));
    assert!(prep["result"].is_null(), "prepareRename must reject override of outside-workspace base: {prep}");
    let ren = c.request("textDocument/rename", json!({"textDocument": {"uri": path_to_uri(&app_cpp)}, "position": run_pos, "newName": "go"}));
    assert_eq!(ren["error"]["code"], -32803, "rename must also reject outside-workspace base: {ren}");

    // Purely workspace-local method still succeeds in prepareRename.
    let local_pos = pos_of(asrc, "local_only", 0);
    let prep_ok = c.request("textDocument/prepareRename", json!({"textDocument": {"uri": path_to_uri(&app_cpp)}, "position": local_pos}));
    assert_eq!(prep_ok["result"]["placeholder"], "local_only", "{prep_ok}");
}

#[test]
fn workspace_symbol_and_find_text_respect_cancellation() {
    let (_d, mut p) = foo_project();

    p.cancel(501);
    p.send(json!({"jsonrpc": "2.0", "id": 501, "method": "workspace/symbol", "params": {"query": "foo"}}));
    let r1 = p.next();
    assert_eq!(r1["id"], 501);
    assert_eq!(r1["error"]["code"], -32800, "{r1}");

    p.cancel(502);
    p.send(json!({"jsonrpc": "2.0", "id": 502, "method": "lightspeed/findText", "params": {"query": "foo"}}));
    let r2 = p.next();
    assert_eq!(r2["id"], 502);
    assert_eq!(r2["error"]["code"], -32800, "{r2}");

    p.finish();
}

#[test]
fn did_save_flushes_pending_edit_and_refreshes_semantic_tokens() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let orig = "int alpha() { return 1; }\n";
    let edited = "int alpha() { return 1; }\nint beta_saved() { return 2; }\n";
    std::fs::write(&a, orig).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let mut c = Client::with_caps(&root, json!({"workspace": {"semanticTokens": {"refreshSupport": true}}}));
    c.open(&a, orig);
    c.change(&a, edited);

    // Before didSave, index has not yet applied the pending edit.
    let idx = c.server.index().unwrap();
    let fi = idx.file_index(&a).unwrap();
    assert_ne!(idx.files[fi].content_hash, lightspeed::base::hash::hash_bytes(edited.as_bytes()));

    // Send textDocument/didSave and capture outgoing server requests.
    let mut out = Vec::new();
    c.server.handle(
        json!({"jsonrpc": "2.0", "method": "textDocument/didSave", "params": {"textDocument": {"uri": path_to_uri(&a)}}}),
        &mut out,
    );
    let idx = c.server.index().unwrap();
    let fi = idx.file_index(&a).unwrap();
    assert_eq!(idx.files[fi].content_hash, lightspeed::base::hash::hash_bytes(edited.as_bytes()), "didSave must flush pending edit to index");
    assert!(
        out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"),
        "didSave must request semanticTokens refresh when index changed: {out:?}"
    );

    // Second didSave with identical content should NOT emit a redundant refresh.
    out.clear();
    c.server.handle(
        json!({"jsonrpc": "2.0", "method": "textDocument/didSave", "params": {"textDocument": {"uri": path_to_uri(&a)}}}),
        &mut out,
    );
    assert!(out.is_empty(), "unchanged didSave should not emit refresh: {out:?}");

    // didSave with included `text` differing from buffer updates and flushes.
    let saved_v2 = "int alpha() { return 1; }\nint gamma_saved() { return 3; }\n";
    out.clear();
    c.server.handle(
        json!({"jsonrpc": "2.0", "method": "textDocument/didSave", "params": {"textDocument": {"uri": path_to_uri(&a)}, "text": saved_v2}}),
        &mut out,
    );
    let r = c.request("workspace/symbol", json!({"query": "gamma_saved"}));
    assert_eq!(r["result"].as_array().unwrap().len(), 1, "{r}");
    assert!(out.iter().any(|m| m["method"] == "workspace/semanticTokens/refresh"), "{out:?}");
}

#[test]
fn semantic_tokens_clamps_multiline_tokens_and_never_panics() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    // `#include ""` produces a zero-length include span; line-spliced identifier & macros exercise edge cases.
    let src = concat!(
        "#include \"\"\n",
        "struct Foo { int x; };\n",
        "#define M(a) \\\n",
        "    ((a) + 1)\n",
        "int f(Foo v) { return M(v.x); }\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let r = c.request("textDocument/semanticTokens/full", json!({"textDocument": {"uri": path_to_uri(&a)}}));
    let data = r["result"]["data"].as_array().unwrap();
    assert_eq!(data.len() % 5, 0);
    let lines: Vec<&str> = src.lines().collect();
    let (mut line, mut col, mut prev_end) = (0u32, 0u32, 0u32);
    for chunk in data.chunks_exact(5) {
        let dl = chunk[0].as_u64().unwrap() as u32;
        let dc = chunk[1].as_u64().unwrap() as u32;
        let len = chunk[2].as_u64().unwrap() as u32;
        assert!(len > 0, "semantic token must have positive length: {chunk:?}");
        if dl == 0 {
            col += dc;
            assert!(col >= prev_end, "overlapping tokens on line {line}: col={col} < prev_end={prev_end}");
        } else {
            line += dl;
            col = dc;
        }
        let line_utf16_len: u32 = lines[line as usize].encode_utf16().count() as u32;
        assert!(col + len <= line_utf16_len, "token exceeds line {line} length ({line_utf16_len}): col={col}, len={len}");
        prev_end = col + len;
    }
}

#[test]
fn document_highlight_distinguishes_direct_writes_from_reads() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "int g = 0;\n",                                            // 0
        "struct Box { int count; };\n",                            // 1
        "int helper(int v) { return v; }\n",                       // 2
        "template <typename T> T id(T v) { return v; }\n",         // 3
        "int run(Box& s) {\n",                                     // 4
        "  int x = 1;\n",                                          // 5
        "  x += 2;\n",                                             // 6
        "  ++x;\n",                                                // 7
        "  x >>= 1;\n",                                            // 8
        "  if (x == 3 || x >= 2) return helper(x);\n",             // 9
        "  s.count = 0;\n",                                        // 10
        "  ++s.count;\n",                                          // 11
        "  int r = s.count;\n",                                    // 12
        "  g = r;\n",                                              // 13
        "  g--;\n",                                                // 14
        "  return g;\n",                                           // 15
        "}\n",                                                     // 16
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let hl = |c: &mut Client, needle: &str, nth: usize| -> Vec<(u64, u64, u64)> {
        let r = c.request(
            "textDocument/documentHighlight",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(src, needle, nth)}),
        );
        let mut out: Vec<(u64, u64, u64)> = r["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h["range"]["start"]["line"].as_u64().unwrap(), h["range"]["start"]["character"].as_u64().unwrap(), h["kind"].as_u64().unwrap()))
            .collect();
        out.sort();
        out
    };

    // Local `x`: writes on lines 5 (x = 1), 6 (x += 2), 7 (++x), 8 (x >>= 1); reads on line 9 (x == 3, x >= 2, helper(x)).
    let x_hl = hl(&mut c, "x = 1", 0);
    assert_eq!(x_hl.len(), 7, "{x_hl:?}");
    assert_eq!(x_hl[0].2, 3, "x = 1 is Write: {x_hl:?}");
    assert_eq!(x_hl[1].2, 3, "x += 2 is Write: {x_hl:?}");
    assert_eq!(x_hl[2].2, 3, "++x is Write: {x_hl:?}");
    assert_eq!(x_hl[3].2, 3, "x >>= 1 is Write: {x_hl:?}");
    assert_eq!(x_hl[4].2, 2, "x == 3 is Read: {x_hl:?}");
    assert_eq!(x_hl[5].2, 2, "x >= 2 is Read: {x_hl:?}");
    assert_eq!(x_hl[6].2, 2, "helper(x) is Read: {x_hl:?}");

    // Field `count`: decl on line 1 (Read=2), writes on lines 10 (`s.count = 0`) and 11 (`++s.count`), read on line 12 (`s.count`).
    let count_hl = hl(&mut c, "count = 0", 0);
    assert_eq!(count_hl.len(), 4, "{count_hl:?}");
    assert_eq!(count_hl[0].2, 2, "field decl is Read: {count_hl:?}");
    assert_eq!(count_hl[1].2, 3, "s.count = 0 is Write: {count_hl:?}");
    assert_eq!(count_hl[2].2, 3, "++s.count is Write: {count_hl:?}");
    assert_eq!(count_hl[3].2, 2, "r = s.count is Read: {count_hl:?}");

    // Parameter `s` in `++s.count`: `s` itself is NOT written, it is Read (2)!
    let s_hl = hl(&mut c, "s.count = 0", 0);
    assert!(s_hl.iter().all(|h| h.2 == 2), "all uses of param `s` (including `++s.count`) must be Read (2): {s_hl:?}");

    // Global variable `g`: line 0 (`g = 0` Write), line 13 (`g = r` Write), line 14 (`g--` Write), line 15 (`return g` Read).
    let g_hl = hl(&mut c, "g = r", 0);
    assert_eq!(g_hl.len(), 4, "{g_hl:?}");
    assert_eq!(g_hl[0].2, 3, "g = 0 is Write: {g_hl:?}");
    assert_eq!(g_hl[1].2, 3, "g = r is Write: {g_hl:?}");
    assert_eq!(g_hl[2].2, 3, "g-- is Write: {g_hl:?}");
    assert_eq!(g_hl[3].2, 2, "return g is Read: {g_hl:?}");

    // Function `helper` and template param `T` remain Text (1).
    let fn_hl = hl(&mut c, "helper(x)", 0);
    assert_eq!(fn_hl.len(), 2, "{fn_hl:?}");
    assert!(fn_hl.iter().all(|h| h.2 == 1), "functions must be Text (1): {fn_hl:?}");

    let tp_hl = hl(&mut c, "T id", 0);
    assert_eq!(tp_hl.len(), 3, "{tp_hl:?}");
    assert!(tp_hl.iter().all(|h| h.2 == 1), "template params must be Text (1): {tp_hl:?}");
}

#[test]
fn document_highlight_deref_assignment_and_global_prefix_inc() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "int g = 0;\n",                    // 0
        "void f() {\n",                    // 1
        "  int x = 1;\n",                  // 2
        "  int* p = &x;\n",                // 3
        "  *p = 2;\n",                     // 4
        "  *p += 3;\n",                    // 5
        "  *p >>= 1;\n",                   // 6
        "  *p++;\n",                       // 7
        "  int** pp = &p;\n",              // 8
        "  **pp = 4;\n",                   // 9
        "  ++::g;\n",                      // 10
        "}\n",                             // 11
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let hl = |c: &mut Client, needle: &str, nth: usize| -> Vec<(u64, u64, u64)> {
        let r = c.request(
            "textDocument/documentHighlight",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": pos_of(src, needle, nth)}),
        );
        let mut out: Vec<(u64, u64, u64)> = r["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h["range"]["start"]["line"].as_u64().unwrap(), h["range"]["start"]["character"].as_u64().unwrap(), h["kind"].as_u64().unwrap()))
            .collect();
        out.sort();
        out
    };

    // `p`: line 3 (`int* p = &x;` Write=3), lines 4/5/6 (`*p = / += / >>=`: Read=2), line 7 (`*p++`: Write=3), line 8 (`&p`: Read=2).
    let p_hl = hl(&mut c, "p = &x", 0);
    assert_eq!(p_hl.len(), 6, "{p_hl:?}");
    assert_eq!(p_hl[0].2, 3, "int* p = &x is Write: {p_hl:?}");
    assert_eq!(p_hl[1].2, 2, "*p = 2 is Read on p: {p_hl:?}");
    assert_eq!(p_hl[2].2, 2, "*p += 3 is Read on p: {p_hl:?}");
    assert_eq!(p_hl[3].2, 2, "*p >>= 1 is Read on p: {p_hl:?}");
    assert_eq!(p_hl[4].2, 3, "*p++ is Write on p: {p_hl:?}");
    assert_eq!(p_hl[5].2, 2, "&p is Read on p: {p_hl:?}");

    // `pp`: line 8 (`int** pp = &p;` Write=3), line 9 (`**pp = 4;` Read=2).
    let pp_hl = hl(&mut c, "pp = &p", 0);
    assert_eq!(pp_hl.len(), 2, "{pp_hl:?}");
    assert_eq!(pp_hl[0].2, 3, "int** pp = &p is Write: {pp_hl:?}");
    assert_eq!(pp_hl[1].2, 2, "**pp = 4 is Read on pp: {pp_hl:?}");

    // `g`: line 0 (`int g = 0;` Write=3), line 10 (`++::g;` Write=3).
    let g_hl = hl(&mut c, "g;", 0);
    assert_eq!(g_hl.len(), 2, "{g_hl:?}");
    assert_eq!(g_hl[0].2, 3, "int g = 0 is Write: {g_hl:?}");
    assert_eq!(g_hl[1].2, 3, "++::g is Write: {g_hl:?}");
}

#[test]
fn completion_includes_locals_params_and_ranks_with_sort_text() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "int global_var = 0;\n",
        "struct Pair { int first; int second; };\n",
        "struct Base { int base_var; };\n",
        "struct Derived : Base {\n",
        "  int member_var;\n",
        "  void run(int param_var);\n",
        "};\n",
        "void Derived::run(int param_var) {\n",
        "  int local_var = 1;\n",
        "  { int gone_var = 2; (void)gone_var; }\n",
        "  auto [bind_var, other_bind] = Pair{1, 2};\n",
        "  {\n",
        "    double local_var = 2.5;\n",
        "    va\n",
        "  }\n",
        "}\n",
        "template <typename TParam>\n",
        "void tmpl_fn(TParam tval) {\n",
        "  T\n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let comp_at = |c: &mut Client, text: &str, needle: &str, delta: usize| -> Value {
        let off = text.find(needle).unwrap() + delta;
        let (line, character) = offset_to_position(text, &LineIndex::new(text), off as u32);
        c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}))
    };

    // Unqualified empty prefix inside `Derived::run` inner block:
    // locals/params/bindings are present, out-of-scope `gone_var` is absent,
    // and inner `double local_var` shadows outer `int local_var`.
    let r = comp_at(&mut c, src, "    va\n", 4);
    let items = r["result"]["items"].as_array().unwrap();
    let find = |lbl: &str| items.iter().find(|i| i["label"] == lbl);
    let local = find("local_var").expect("local_var missing");
    assert_eq!(local["kind"], 6, "{local}");
    assert!(local["sortText"].as_str().unwrap().starts_with("0_"), "{local}");
    assert!(local["detail"].as_str().unwrap_or("").contains("double"), "shadowing inner local must win: {local}");
    assert_eq!(items.iter().filter(|i| i["label"] == "local_var").count(), 1, "shadowed local must be deduplicated");
    let param = find("param_var").expect("param_var missing");
    assert_eq!(param["kind"], 6, "{param}");
    assert!(param["sortText"].as_str().unwrap().starts_with("0_"), "{param}");
    let bind = find("bind_var").expect("structured binding bind_var missing");
    assert_eq!(bind["kind"], 6, "{bind}");
    assert!(bind["sortText"].as_str().unwrap().starts_with("0_"), "{bind}");
    assert!(find("gone_var").is_none(), "out-of-scope local must not appear");

    // Direct member (tier 1) vs base member (tier 2) vs local/param (tier 0).
    let member = find("member_var").expect("member_var missing");
    let base = find("base_var").expect("base_var missing");
    assert!(member["sortText"].as_str().unwrap().starts_with("1_"), "{member}");
    assert!(base["sortText"].as_str().unwrap().starts_with("2_"), "{base}");
    assert!(local["sortText"].as_str().unwrap() < member["sortText"].as_str().unwrap());
    assert!(member["sortText"].as_str().unwrap() < base["sortText"].as_str().unwrap());

    // With non-empty prefix matching a global (`g`), global_var appears with tier 3.
    let edited_g = src.replace("    va\n", "    g\n");
    c.change(&a, &edited_g);
    let rg = comp_at(&mut c, &edited_g, "    g\n", 5);
    let g_item = rg["result"]["items"].as_array().unwrap().iter().find(|i| i["label"] == "global_var").expect("global_var missing");
    assert!(g_item["sortText"].as_str().unwrap().starts_with("3_"), "{g_item}");
    assert!(base["sortText"].as_str().unwrap() < g_item["sortText"].as_str().unwrap());

    // Template parameter in scope inside `tmpl_fn`.
    let rt = comp_at(&mut c, &edited_g, "  T\n", 3);
    let tp = rt["result"]["items"].as_array().unwrap().iter().find(|i| i["label"] == "TParam").expect("TParam missing");
    assert_eq!(tp["kind"], 25, "{tp}");
    assert!(tp["sortText"].as_str().unwrap().starts_with("0_"), "{tp}");

    // Unclosed function body mid-edit still completes parameters & locals, and never leaks locals after `.`.
    let unclosed = "struct Box { int field; };\nvoid f(int alpha) { int beta = 1; Box bx; bx.f; al";
    c.change(&a, unclosed);
    let ru = comp_at(&mut c, unclosed, "; al", 4);
    let u_items = ru["result"]["items"].as_array().unwrap();
    assert!(u_items.iter().any(|i| i["label"] == "alpha" && i["kind"] == 6 && i["sortText"].as_str().unwrap_or("").starts_with("0_")), "{u_items:?}");

    // Member access `bx.` must NOT include local `alpha` or `beta`.
    let rm = comp_at(&mut c, unclosed, "bx.", 3);
    let m_items = rm["result"]["items"].as_array().unwrap();
    assert!(m_items.iter().all(|i| i["label"] != "alpha" && i["label"] != "beta"), "member completion leaked locals: {m_items:?}");
}

#[test]
fn completion_empty_unqualified_prefix_marks_is_incomplete() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = "struct Engine { int power; void start(); };\nvoid f(Engine e) {\n  \n  e.\n}\n";
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    // Empty unqualified prefix inside function -> isIncomplete: true.
    let off_empty = src.find("  \n  e.").unwrap() + 2;
    let (l1, ch1) = offset_to_position(src, &LineIndex::new(src), off_empty as u32);
    let r1 = c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": l1, "character": ch1}}));
    assert_eq!(r1["result"]["isIncomplete"], true, "{r1}");

    // Member access `e.` with 2 members -> isIncomplete: false.
    let off_mem = src.find("e.\n").unwrap() + 2;
    let (l2, ch2) = offset_to_position(src, &LineIndex::new(src), off_mem as u32);
    let r2 = c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": l2, "character": ch2}}));
    assert_eq!(r2["result"]["isIncomplete"], false, "{r2}");
    assert_eq!(r2["result"]["items"].as_array().unwrap().len(), 2, "{r2}");
}

#[test]
fn completion_trigger_character_gating_rejects_single_colon_gt_and_non_include_slash() {
    use lightspeed::base::hash::hash_bytes;

    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let orig = "namespace N { int val; void go(); }\nint base_fn() { return 0; }\n";
    std::fs::write(&a, orig).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    // Verify capabilities advertise all trigger characters.
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let triggers: Vec<&str> = out[0]["result"]["capabilities"]["completionProvider"]["triggerCharacters"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for ch in [".", ":", ">", "\"", "<", "/"] {
        assert!(triggers.contains(&ch), "missing triggerCharacter `{ch}` in {triggers:?}");
    }

    let mut c = Client::new(&root);
    c.open(&a, orig);
    let edited = concat!(
        "namespace N { int val; void go(); }\n",
        "struct S { public:\n",
        "  int f(int a, int b) {\n",
        "    if (a >\n",
        "    //\n",
        "    const char* s = \"\n",
        "    if (a <\n",
        "    int t = a ? b :\n",
        "    N::\n",
        "    return 0;\n",
        "  }\n",
        "};\n",
    );
    c.change(&a, edited);

    let is_indexed = |c: &Client, text: &str| {
        let idx = c.server.index().unwrap();
        idx.file_index(&a).is_some_and(|i| idx.files[i].content_hash == hash_bytes(text.as_bytes()))
    };
    assert!(!is_indexed(&c, edited), "buffer should start pending");

    let trigger_at = |c: &mut Client, needle: &str, ch: &str| -> Value {
        let off = edited.find(needle).unwrap() + needle.len();
        let (line, character) = offset_to_position(edited, &LineIndex::new(edited), off as u32);
        c.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": path_to_uri(&a)},
                "position": {"line": line, "character": character},
                "context": {"triggerKind": 2, "triggerCharacter": ch},
            }),
        )
    };

    for (needle, ch) in [
        ("public:", ":"),
        ("a ? b :", ":"),
        ("if (a >", ">"),
        ("//", "/"),
        ("const char* s = \"", "\""),
        ("if (a <", "<"),
    ] {
        let r = trigger_at(&mut c, needle, ch);
        assert_eq!(r["result"]["items"].as_array().unwrap().len(), 0, "expected fast-reject for `{needle}` ({ch}): {r}");
        assert_eq!(r["result"]["isIncomplete"], false, "fast-reject must set isIncomplete=false for `{needle}`: {r}");
        assert!(!is_indexed(&c, edited), "fast-reject for `{needle}` ({ch}) must NOT trigger apply()/re-index");
    }

    // Valid `N::` with `triggerCharacter: ":"` DOES index and returns `N`'s members.
    let r = trigger_at(&mut c, "N::", ":");
    let mut labels: Vec<&str> = r["result"]["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap()).collect();
    labels.sort();
    assert_eq!(labels, ["go", "val"], "{r}");
    assert!(is_indexed(&c, edited), "valid N:: trigger must apply pending edit");
}

#[test]
fn completion_dedupes_overloads_with_count_and_keeps_distinct_namespace_globals() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "namespace ns1 { void SharedFn(int a); }\n",
        "namespace ns2 { void SharedFn(double b); }\n",
        "struct Base {\n",
        "  virtual void tick();\n",
        "  void solo();\n",
        "};\n",
        "void Base::solo() {}\n",
        "struct Derived : Base {\n",
        "  void tick() override;\n",
        "  void log(int x);\n",
        "  void log(const char* s);\n",
        "  void log(double d);\n",
        "  void use_member() {\n",
        "    this->\n",
        "  }\n",
        "  void use_global() {\n",
        "    Shared\n",
        "  }\n",
        "};\n",
        "void Derived::tick() {}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    // Member completion on `this->`:
    let off = src.find("this->\n").unwrap() + 6;
    let (line, character) = offset_to_position(src, &LineIndex::new(src), off as u32);
    let r = c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}));
    let items = r["result"]["items"].as_array().unwrap();

    // `log` has 3 overloads -> 1 item with `(+2 overloads)` in detail.
    let logs: Vec<&Value> = items.iter().filter(|i| i["label"] == "log").collect();
    assert_eq!(logs.len(), 1, "overloads must be deduplicated: {logs:?}");
    assert!(logs[0]["detail"].as_str().unwrap_or("").contains("(+2 overloads)"), "expected (+2 overloads) in detail: {}", logs[0]);

    // `tick` overrides `Base::tick` cleanly with tier 1 and NO spurious `(+1 overload)`.
    let ticks: Vec<&Value> = items.iter().filter(|i| i["label"] == "tick").collect();
    assert_eq!(ticks.len(), 1, "overridden method must be deduplicated: {ticks:?}");
    assert!(ticks[0]["sortText"].as_str().unwrap().starts_with("1_"), "override must rank as tier 1: {}", ticks[0]);
    assert!(!ticks[0]["detail"].as_str().unwrap_or("").contains("overload"), "override/decl+def must not show overload count: {}", ticks[0]);

    // `solo` has decl + out-of-line def -> 1 item, NO overload count, tier 2 (inherited from Base).
    let solos: Vec<&Value> = items.iter().filter(|i| i["label"] == "solo").collect();
    assert_eq!(solos.len(), 1, "{solos:?}");
    assert!(solos[0]["sortText"].as_str().unwrap().starts_with("2_"), "{}", solos[0]);
    assert!(!solos[0]["detail"].as_str().unwrap_or("").contains("overload"), "{}", solos[0]);

    // Distinct namespace globals `ns1::SharedFn` and `ns2::SharedFn` BOTH appear.
    let off2 = src.find("    Shared\n").unwrap() + 10;
    let (l2, ch2) = offset_to_position(src, &LineIndex::new(src), off2 as u32);
    let r2 = c.request("textDocument/completion", json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": l2, "character": ch2}}));
    let mut descs: Vec<&str> = r2["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["label"] == "SharedFn")
        .filter_map(|i| i["labelDetails"]["description"].as_str())
        .collect();
    descs.sort();
    assert_eq!(descs, ["ns1", "ns2"], "{r2}");
}

#[test]
fn completion_include_paths_for_quotes_and_angles() {
    let mut p = Project::with_args(
        &[
            ("local.h", "#pragma once\nint local_sym;\n"),
            ("inc/bar.hpp", "#pragma once\nint bar_sym;\n"),
            ("inc/sub/foo.h", "#pragma once\nint foo_sym;\n"),
            ("inc/sub/note.txt", "not a header\n"),
            ("sys/vector", "// std vector\n"),
            ("src/a.cpp", "#include \"local.h\"\nint main() { return 0; }\n"),
        ],
        &["src/a.cpp"],
        &["-I", "{root}/inc", "-isystem", "{root}/sys"],
    );
    // Also place a header next to src/a.cpp to test current-file directory for `"..."`.
    let sibling_h = format!("{}/src/sibling.h", p.root);
    std::fs::write(&sibling_h, "#pragma once\n").unwrap();

    let a_path = format!("{}/src/a.cpp", p.root);
    p.client.open(&a_path, "#include \"local.h\"\nint main() { return 0; }\n");

    let comp = |p: &mut Project, line_text: &str, trigger: Option<&str>| -> Value {
        let src = format!("{line_text}\nint main() {{ return 0; }}\n");
        p.client.change(&a_path, &src);
        let mut params = json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": 0, "character": line_text.len()},
        });
        if let Some(ch) = trigger {
            params["context"] = json!({"triggerKind": 2, "triggerCharacter": ch});
        }
        p.client.request("textDocument/completion", params)
    };

    // 1. `#include "` lists sibling.h (current dir), bar.hpp (-I inc), and sub/ (folder kind 19, sorted before files).
    let r1 = comp(&mut p, "#include \"", Some("\""));
    let items1 = r1["result"]["items"].as_array().unwrap();
    let find1 = |lbl: &str| items1.iter().find(|i| i["label"] == lbl);
    let sub = find1("sub/").expect("sub/ folder missing");
    assert_eq!(sub["kind"], 19, "{sub}");
    assert!(sub["sortText"].as_str().unwrap().starts_with("0_"), "{sub}");
    let sib = find1("sibling.h").expect("sibling.h missing");
    assert_eq!(sib["kind"], 17, "{sib}");
    assert!(sib["sortText"].as_str().unwrap().starts_with("1_"), "{sib}");
    assert!(find1("bar.hpp").is_some(), "bar.hpp from -I inc missing: {items1:?}");
    assert!(find1("a.cpp").is_none(), ".cpp source must not be suggested: {items1:?}");

    // 2. `#include "sub/` completes `foo.h` with textEdit replacing only after `/` (col 14..14) and excludes `note.txt`.
    let r2 = comp(&mut p, "#include \"sub/", Some("/"));
    let items2 = r2["result"]["items"].as_array().unwrap();
    let foo = items2.iter().find(|i| i["label"] == "foo.h").expect("foo.h missing");
    assert_eq!(foo["kind"], 17, "{foo}");
    assert_eq!(foo["textEdit"]["newText"], "foo.h", "{foo}");
    assert_eq!(foo["textEdit"]["range"]["start"], json!({"line": 0, "character": 14}), "{foo}");
    assert_eq!(foo["textEdit"]["range"]["end"], json!({"line": 0, "character": 14}), "{foo}");
    assert!(items2.iter().all(|i| i["label"] != "note.txt"), "non-header must be excluded: {items2:?}");

    // 3. `#include "sub/fo` replaces only `"fo"` (col 14..16).
    let r3 = comp(&mut p, "#include \"sub/fo", None);
    let foo3 = r3["result"]["items"].as_array().unwrap().iter().find(|i| i["label"] == "foo.h").expect("foo.h missing");
    assert_eq!(foo3["textEdit"]["range"]["start"], json!({"line": 0, "character": 14}), "{foo3}");
    assert_eq!(foo3["textEdit"]["range"]["end"], json!({"line": 0, "character": 16}), "{foo3}");

    // 4. `#include <` excludes `sibling.h` (current dir), includes `sub/` and `vector` (extensionless in -isystem).
    let r4 = comp(&mut p, "#include <", Some("<"));
    let items4 = r4["result"]["items"].as_array().unwrap();
    assert!(items4.iter().all(|i| i["label"] != "sibling.h"), "angle include must not include current-file dir: {items4:?}");
    assert!(items4.iter().any(|i| i["label"] == "sub/"), "{items4:?}");
    assert!(items4.iter().any(|i| i["label"] == "vector" && i["kind"] == 17), "extensionless system header missing: {items4:?}");

    // 5. `#include <sub/` completes `foo.h` from `-I inc`.
    let r5 = comp(&mut p, "#include <sub/", Some("/"));
    let items5 = r5["result"]["items"].as_array().unwrap();
    assert!(items5.iter().any(|i| i["label"] == "foo.h"), "{items5:?}");
}

#[test]
fn completion_include_rejects_absolute_paths_and_angle_parent_traversal() {
    let mut p = Project::with_args(
        &[
            ("parent_hdr.h", "#pragma once\n"),
            ("inc/sub/foo.h", "#pragma once\n"),
            ("inc/😀dir/hi.h", "#pragma once\n"),
            ("src/a.cpp", "int main() { return 0; }\n"),
        ],
        &["src/a.cpp"],
        &["-I", "{root}/inc"],
    );
    let a_path = format!("{}/src/a.cpp", p.root);
    p.client.open(&a_path, "int main() { return 0; }\n");

    let comp_line = |p: &mut Project, line: &str, col_utf16: usize| -> Value {
        let src = format!("{line}\nint main() {{ return 0; }}\n");
        p.client.change(&a_path, &src);
        p.client.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": path_to_uri(&a_path)},
                "position": {"line": 0, "character": col_utf16},
            }),
        )
    };

    // Absolute, UNC, drive-letter, and leading-slash/backslash paths must return empty (never probe host FS).
    for bad in [
        "#include \"/",
        "#include \"/etc/",
        "#include \"C:/",
        "#include \"C:/Windows/",
        "#include \"\\\\server\\share/",
        "#include \"//server/share/",
        "#include </",
        "#include <C:/",
        "#include <../",
        "#include <../../",
    ] {
        let r = comp_line(&mut p, bad, bad.encode_utf16().count());
        assert_eq!(r["result"]["items"].as_array().unwrap().len(), 0, "must reject `{bad}`: {r}");
    }

    // Quote parent traversal `#include "../` works and finds `parent_hdr.h` without duplicates.
    let q_parent = "#include \"../";
    let rp = comp_line(&mut p, q_parent, q_parent.encode_utf16().count());
    let p_items = rp["result"]["items"].as_array().unwrap();
    assert_eq!(p_items.iter().filter(|i| i["label"] == "parent_hdr.h").count(), 1, "{p_items:?}");

    // Auto-closed `#include "sub/|"` replaces only before the closing quote.
    let auto_closed = "#include \"sub/\"";
    let ra = comp_line(&mut p, auto_closed, "#include \"sub/".len());
    let foo = ra["result"]["items"].as_array().unwrap().iter().find(|i| i["label"] == "foo.h").expect("foo.h missing");
    assert_eq!(foo["textEdit"]["range"]["start"], json!({"line": 0, "character": 14}), "{foo}");
    assert_eq!(foo["textEdit"]["range"]["end"], json!({"line": 0, "character": 14}), "{foo}");

    // UTF-16 surrogate pair in `#include "😀dir/h` computes UTF-16 columns accurately (`😀` = 2 UTF-16 units).
    let utf16_line = "#include \"😀dir/h";
    let col = utf16_line.encode_utf16().count(); // 10 + 2 + 4 + 1 = 17
    let ru = comp_line(&mut p, utf16_line, col);
    let hi = ru["result"]["items"].as_array().unwrap().iter().find(|i| i["label"] == "hi.h").expect("hi.h missing");
    assert_eq!(hi["textEdit"]["range"]["start"], json!({"line": 0, "character": col - 1}), "{hi}");
    assert_eq!(hi["textEdit"]["range"]["end"], json!({"line": 0, "character": col}), "{hi}");
}

#[test]
fn completion_template_params_do_not_leak_after_closed_definition() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let cases = [
        ("immediately after closed fn }", "template <typename TLeak> void f(TLeak x) {}"),
        ("next line at EOF after closed fn", "template <typename TLeak> void f(TLeak x) {}\n"),
        ("immediately after closed prototype ;", "template <typename TLeak> void f(TLeak x);"),
        ("next line after closed prototype ;", "template <typename TLeak> void f(TLeak x);\n"),
        ("after closed template struct", "template <typename TLeak> struct Box { TLeak v; };\n"),
    ];
    std::fs::write(&a, cases[0].1).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, cases[0].1);

    for (label, src) in cases {
        c.change(&a, src);
        let (line, character) = offset_to_position(src, &LineIndex::new(src), src.len() as u32);
        let r = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
        );
        let items = r["result"]["items"].as_array().unwrap();
        assert!(items.iter().all(|i| i["label"] != "TLeak"), "{label}: TLeak leaked: {items:?}");
    }

    // Genuinely unclosed template function with a nested closed block still has `TKeep` in scope.
    let unclosed = "template <typename TKeep> void f(TKeep x) { { int a = 1; } ";
    c.change(&a, unclosed);
    let (line, character) = offset_to_position(unclosed, &LineIndex::new(unclosed), unclosed.len() as u32);
    let r = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
    );
    let items = r["result"]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["label"] == "TKeep" && i["kind"] == 25), "TKeep must stay in scope in unclosed body: {items:?}");
}

#[test]
fn completion_preserves_distinct_enclosing_namespace_overloads() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "namespace outer {\n",
        "  void foo(int a);\n",
        "  namespace inner {\n",
        "    void foo(double b);\n",
        "    void test() {\n",
        "      f\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let off = src.find("      f\n").unwrap() + 7;
    let (line, character) = offset_to_position(src, &LineIndex::new(src), off as u32);
    let r = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
    );
    let foos: Vec<&Value> = r["result"]["items"].as_array().unwrap().iter().filter(|i| i["label"] == "foo").collect();
    assert_eq!(foos.len(), 2, "outer::foo and outer::inner::foo must both appear: {foos:?}");
    let inner = foos.iter().find(|i| i["labelDetails"]["description"] == "outer::inner").expect("outer::inner::foo missing");
    let outer = foos.iter().find(|i| i["labelDetails"]["description"] == "outer").expect("outer::foo missing");
    assert!(inner["sortText"].as_str().unwrap().starts_with("1_"), "{inner}");
    assert!(outer["sortText"].as_str().unwrap().starts_with("2_"), "{outer}");
    assert!(!inner["detail"].as_str().unwrap_or("").contains("overload"), "{inner}");
    assert!(!outer["detail"].as_str().unwrap_or("").contains("overload"), "{outer}");
}

#[test]
fn completion_include_sorts_dirs_before_files_when_exceeding_limit() {
    let mut files: Vec<(String, String)> = Vec::new();
    for i in 0..205 {
        files.push((format!("inc/a_{i:03}.h"), "#pragma once\n".into()));
    }
    files.push(("inc/zzz_sub/deep.h".into(), "#pragma once\n".into()));
    files.push(("a.cpp".into(), "int main() { return 0; }\n".into()));
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut p = Project::with_args(&refs, &["a.cpp"], &["-I", "{root}/inc"]);
    let a_path = format!("{}/a.cpp", p.root);
    let src = "#include \"\nint main() { return 0; }\n";
    p.client.open(&a_path, src);

    let r = p.client.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": path_to_uri(&a_path)}, "position": {"line": 0, "character": 10}}),
    );
    let items = r["result"]["items"].as_array().unwrap();
    assert_eq!(r["result"]["isIncomplete"], true, "206 entries > 200 limit must mark isIncomplete");
    assert!(items.iter().any(|i| i["label"] == "zzz_sub/" && i["kind"] == 19), "subdirectory must not be truncated by 205 a_*.h files");
}

#[test]
fn completion_trigger_crlf_ctrl_space_and_utf16() {
    let mut p = Project::with_args(
        &[
            ("inc/sub/foo.h", "#pragma once\n"),
            ("a.cpp", "namespace N { int val; }\r\nvoid f() {\r\n  N::\r\n}\r\n"),
        ],
        &["a.cpp"],
        &["-I", "{root}/inc"],
    );
    let a_path = format!("{}/a.cpp", p.root);

    // 1. CRLF with past-EOL column on `N::\r\n` must NOT fast-reject triggerCharacter `:`.
    let crlf_ns = "namespace N { int val; }\r\nvoid f() {\r\n  N::\r\n}\r\n";
    p.client.open(&a_path, crlf_ns);
    let r1 = p.client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": 2, "character": 6}, // past `  N::` (len 5), into `\r`
            "context": {"triggerKind": 2, "triggerCharacter": ":"},
        }),
    );
    assert!(r1["result"]["items"].as_array().unwrap().iter().any(|i| i["label"] == "val"), "CRLF N:: past-EOL must not fast-reject: {r1}");

    // 2. CRLF with past-EOL column on `#include "sub/\r\n` must NOT fast-reject `/`.
    let crlf_inc = "#include \"sub/\r\nint x;\r\n";
    p.client.change(&a_path, crlf_inc);
    let r2 = p.client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": 0, "character": 15}, // past `#include "sub/` (len 14), into `\r`
            "context": {"triggerKind": 2, "triggerCharacter": "/"},
        }),
    );
    assert!(r2["result"]["items"].as_array().unwrap().iter().any(|i| i["label"] == "foo.h"), "CRLF #include past-EOL must not fast-reject: {r2}");

    // 3. `triggerKind: 1` (Ctrl+Space) is never fast-rejected even after `public:` / `>`.
    let manual_src = "struct S { int member_ok; void m() { int ok_var = 1; int x = ok_var >\n  } };\n";
    p.client.change(&a_path, manual_src);
    let off_gt = manual_src.find("ok_var >").unwrap() + "ok_var >".len();
    let (lg, cg) = offset_to_position(manual_src, &LineIndex::new(manual_src), off_gt as u32);
    let r3 = p.client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": lg, "character": cg},
            "context": {"triggerKind": 1},
        }),
    );
    assert!(r3["result"]["items"].as_array().unwrap().iter().any(|i| i["label"] == "ok_var"), "Ctrl+Space (triggerKind=1) must not be fast-rejected: {r3}");

    // 4. UTF-16 surrogate pair before trigger character (`/* 😀 */ N::` vs `/* 😀 */ public:`).
    let utf16_src = "namespace N { int val; }\nstruct S { /* 😀 */ public:\n  void f() { /* 😀 */ N::\n  }\n};\n";
    p.client.change(&a_path, utf16_src);
    let line_ns = "  void f() { /* 😀 */ N::";
    let r4 = p.client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": 2, "character": line_ns.encode_utf16().count()},
            "context": {"triggerKind": 2, "triggerCharacter": ":"},
        }),
    );
    assert!(r4["result"]["items"].as_array().unwrap().iter().any(|i| i["label"] == "val"), "UTF-16 N:: must pass trigger gate: {r4}");

    let line_pub = "struct S { /* 😀 */ public:";
    let r5 = p.client.request(
        "textDocument/completion",
        json!({
            "textDocument": {"uri": path_to_uri(&a_path)},
            "position": {"line": 1, "character": line_pub.encode_utf16().count()},
            "context": {"triggerKind": 2, "triggerCharacter": ":"},
        }),
    );
    assert_eq!(r5["result"]["items"].as_array().unwrap().len(), 0, "UTF-16 public: must fast-reject: {r5}");
}

#[test]
fn completion_locals_cover_catch_if_init_and_lambda_params() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "void demo() {\n",
        "  if (int cond_v = 1) {\n",
        "    \n",
        "  }\n",
        "  try {} catch (const int& err_v) {\n",
        "    \n",
        "  }\n",
        "  auto lam = [](int lam_a, double lam_b) {\n",
        "    \n",
        "  };\n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let items_on_line = |c: &mut Client, line: u32| -> Vec<Value> {
        let r = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": 4}}),
        );
        r["result"]["items"].as_array().unwrap().clone()
    };

    let if_items = items_on_line(&mut c, 2);
    assert!(if_items.iter().any(|i| i["label"] == "cond_v" && i["kind"] == 6 && i["sortText"].as_str().unwrap_or("").starts_with("0_")), "{if_items:?}");

    let catch_items = items_on_line(&mut c, 5);
    assert!(catch_items.iter().any(|i| i["label"] == "err_v" && i["kind"] == 6 && i["sortText"].as_str().unwrap_or("").starts_with("0_")), "{catch_items:?}");

    let lam_items = items_on_line(&mut c, 8);
    assert!(lam_items.iter().any(|i| i["label"] == "lam_a" && i["kind"] == 6 && i["labelDetails"]["description"] == "parameter"), "{lam_items:?}");
    assert!(lam_items.iter().any(|i| i["label"] == "lam_b" && i["kind"] == 6 && i["labelDetails"]["description"] == "parameter"), "{lam_items:?}");
}

#[test]
fn completion_member_ranking_prefers_direct_public_and_filters_noise() {
    let src = "\
class Grand {
public:
    int grandField;
};
class Base : public Grand {
public:
    int baseField;
};
class Derived : public Base {
public:
    Derived();
    ~Derived();
    void deletedFn() = delete;
    void operator=(const Derived&);
    int __internal;
    static int staticField;
    int m_directField;
    void getTexture();
private:
    int m_privField;
};
void use(Derived* d) {
    d->;
    d->gt;
}
";
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let off = src.find("d->;\n").unwrap() + 3;
    let (line, character) = offset_to_position(src, &LineIndex::new(src), off as u32);
    let r = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
    );
    let items = r["result"]["items"].as_array().unwrap();
    let labels: Vec<&str> = items.iter().filter_map(|i| i["label"].as_str()).collect();
    let pos = |name: &str| labels.iter().position(|&l| l == name).unwrap_or_else(|| panic!("missing {name} in {labels:?}"));

    assert!(!labels.contains(&"Derived"), "ctor should be filtered on ->: {labels:?}");
    assert!(!labels.contains(&"~Derived"), "dtor should be filtered on ->: {labels:?}");
    assert!(!labels.contains(&"deletedFn"), "= delete should be filtered on ->: {labels:?}");

    assert!(pos("getTexture") < pos("m_directField"), "methods before fields: {labels:?}");
    assert!(pos("m_directField") < pos("staticField"), "instance members before static: {labels:?}");
    assert!(pos("m_directField") < pos("m_privField"), "public before private: {labels:?}");
    assert!(pos("m_directField") < pos("__internal"), "normal names before __internal: {labels:?}");
    assert!(pos("getTexture") < pos("operator="), "methods before operator=: {labels:?}");
    assert!(pos("m_privField") < pos("baseField"), "direct class before base: {labels:?}");
    assert!(pos("baseField") < pos("grandField"), "immediate base before grandparent: {labels:?}");

    // Case-insensitive subsequence match on known receiver (`d->gt` -> `getTexture`).
    let off2 = src.find("d->gt;\n").unwrap() + 5;
    let (l2, ch2) = offset_to_position(src, &LineIndex::new(src), off2 as u32);
    let r2 = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": l2, "character": ch2}}),
    );
    let labels2: Vec<&str> = r2["result"]["items"].as_array().unwrap().iter().filter_map(|i| i["label"].as_str()).collect();
    assert!(labels2.contains(&"getTexture"), "expected subsequence match for gt -> getTexture: {labels2:?}");
}

#[test]
fn completion_function_auto_parens_respects_arity_existing_parens_and_addr() {
    let src = "\
class Widget {
public:
    void reset();
    void setValue(int v);
    void overloaded();
    void overloaded(int x);
};
void use(Widget* w) {
    w->;
    w->set(1);
    auto ptr = &Widget::set;
}
";
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);

    let comp_at_off = |c: &mut Client, off: usize| -> Vec<Value> {
        let (line, character) = offset_to_position(src, &LineIndex::new(src), off as u32);
        let r = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
        );
        r["result"]["items"].as_array().unwrap().clone()
    };

    let items = comp_at_off(&mut c, src.find("w->;\n").unwrap() + 3);
    let find = |lbl: &str| items.iter().find(|i| i["label"] == lbl).unwrap();
    assert_eq!(find("reset")["insertText"], "reset()");
    assert_eq!(find("reset")["insertTextFormat"], 1);
    assert_eq!(find("setValue")["insertText"], "setValue($1)$0");
    assert_eq!(find("setValue")["insertTextFormat"], 2);
    assert_eq!(find("overloaded")["insertText"], "overloaded($1)$0");
    assert_eq!(find("overloaded")["insertTextFormat"], 2);

    // Already followed by `(` -> do not duplicate parens.
    let items_paren = comp_at_off(&mut c, src.find("w->set(1)").unwrap() + 6);
    let sv_paren = items_paren.iter().find(|i| i["label"] == "setValue").unwrap();
    assert!(sv_paren.get("insertText").is_none(), "must not add parens before existing `(`: {sv_paren}");

    // Taking function address (`&Widget::set`) -> do not add parens.
    let items_addr = comp_at_off(&mut c, src.find("&Widget::set;").unwrap() + 12);
    let sv_addr = items_addr.iter().find(|i| i["label"] == "setValue").unwrap();
    assert!(sv_addr.get("insertText").is_none(), "must not add parens when taking address: {sv_addr}");
}

#[test]
fn code_action_only_filter_matches_dot_hierarchy_not_naive_prefix() {
    let widget_h = "#pragma once\nstruct Widget { int n; };\n";
    let foo_h = "#pragma once\nclass Foo {\npublic:\n  int a();\n};\n";
    let foo_cpp = "#include \"foo.h\"\n";
    let other_cpp = "#include \"widget.h\"\nWidget w;\n";
    let main_cpp = "int f() { Widget w; return w.n; }\n";
    let mut p = Project::new(
        &[("widget.h", widget_h), ("foo.h", foo_h), ("foo.cpp", foo_cpp), ("other.cpp", other_cpp), ("main.cpp", main_cpp)],
        &["foo.cpp", "other.cpp", "main.cpp"],
    );

    let req_only = |p: &mut Project, file: &str, needle: &str, only: Value| -> Vec<Value> {
        let text = p.text(file);
        let pos = pos_of(&text, needle, 0);
        let r = p.client.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": p.uri(file)},
                "range": {"start": pos, "end": pos},
                "context": {"diagnostics": [], "only": only},
            }),
        );
        r["result"].as_array().unwrap().clone()
    };

    // Naive prefixes must NOT match.
    assert!(req_only(&mut p, "foo.h", "a();", json!(["ref"])).is_empty(), "`ref` must not match refactor.rewrite");
    assert!(req_only(&mut p, "foo.h", "a();", json!([""])).is_empty(), "empty filter must not match refactor.rewrite");
    assert!(req_only(&mut p, "foo.h", "a();", json!([])).is_empty(), "empty only array must return nothing");
    assert!(req_only(&mut p, "main.cpp", "Widget w", json!(["quick"])).is_empty(), "`quick` must not match quickfix");
    assert!(req_only(&mut p, "main.cpp", "Widget w", json!([""])).is_empty(), "empty filter must not match quickfix");

    // Exact and dot-hierarchy parent kinds MUST match.
    let by_parent = req_only(&mut p, "foo.h", "a();", json!(["refactor"]));
    assert_eq!(by_parent.len(), 1, "{by_parent:?}");
    assert_eq!(by_parent[0]["kind"], "refactor.rewrite");

    let by_exact = req_only(&mut p, "foo.h", "a();", json!(["refactor.rewrite"]));
    assert_eq!(by_exact.len(), 1, "{by_exact:?}");
    assert_eq!(by_exact[0]["kind"], "refactor.rewrite");

    // Non-matching kind excludes the other category.
    assert!(req_only(&mut p, "foo.h", "a();", json!(["quickfix"])).is_empty());
    assert!(req_only(&mut p, "main.cpp", "Widget w", json!(["refactor"])).is_empty());
    let qf = req_only(&mut p, "main.cpp", "Widget w", json!(["quickfix"]));
    assert_eq!(qf.len(), 1, "{qf:?}");
    assert_eq!(qf[0]["kind"], "quickfix");
}

#[test]
fn code_action_defers_edit_to_resolve_when_client_supports_resolve() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });

    let shape_h = "#pragma once\nstruct Shape {\n  virtual double area() const = 0;\n  virtual int sides() const = 0;\n};\n";
    let sq_cpp = "#include \"shape.h\"\nstruct Sq : Shape {\n  int x;\n};\n";
    let widget_h = "#pragma once\nstruct Widget { int n; };\n";
    let other_cpp = "#include \"widget.h\"\nWidget w;\n";
    let main_cpp = "#include \"a.h\"\n#include \"z.h\"\n\nint f() { Widget w; return w.n; }\n";
    let foo_h = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b(int x = 1) const {\n    return x + 1;\n  }\n  int c(int y);\n};\n";
    let foo_cpp = "#include \"foo.h\"\nint Foo::c(int y) {\n  return y * 2;\n}\n";
    let files = [
        ("a.h", "#pragma once\n"),
        ("z.h", "#pragma once\n"),
        ("shape.h", shape_h),
        ("sq.cpp", sq_cpp),
        ("widget.h", widget_h),
        ("other.cpp", other_cpp),
        ("main.cpp", main_cpp),
        ("foo.h", foo_h),
        ("foo.cpp", foo_cpp),
    ];
    let tus = ["sq.cpp", "other.cpp", "main.cpp", "foo.cpp"];

    let mut p_res = Project::with_caps(&files, &tus, resolve_caps);
    let mut p_inl = Project::new(&files, &tus);

    let cases: &[(&str, &str, &str, &[&str])] = &[
        ("foo.h", "a();", "Implement", &["foo.cpp"]),
        ("sq.cpp", "Sq : Shape", "pure virtual", &["sq.cpp"]),
        ("foo.h", "b(int", "Move", &["foo.h", "foo.cpp"]),
        ("foo.cpp", "Foo::c", "Move", &["foo.h", "foo.cpp"]),
        ("main.cpp", "Widget w", "Add #include", &["main.cpp"]),
    ];

    let mut add_include_action = Value::Null;
    let mut impl_action = Value::Null;
    for &(file, needle, title_sub, check_files) in cases {
        let res_acts = implement_action::actions(&mut p_res, file, needle, 0);
        let inl_acts = implement_action::actions(&mut p_inl, file, needle, 0);
        let ra = res_acts.iter().find(|a| a["title"].as_str().unwrap_or("").contains(title_sub)).unwrap_or_else(|| panic!("missing deferred action `{title_sub}` at {file}:{needle}: {res_acts:?}"));
        let ia = inl_acts.iter().find(|a| a["title"].as_str().unwrap_or("").contains(title_sub)).unwrap_or_else(|| panic!("missing inline action `{title_sub}` at {file}:{needle}: {inl_acts:?}"));

        // Deferred action has title, kind, data, and NO edit.
        assert_eq!(ra["title"], ia["title"], "title mismatch for {title_sub}");
        assert_eq!(ra["kind"], ia["kind"], "kind mismatch for {title_sub}");
        assert!(ra.get("edit").is_none(), "deferred action must omit edit: {ra}");
        assert!(ra.get("data").is_some_and(Value::is_object), "deferred action must include data: {ra}");

        // Resolving produces exact same edits as inline mode.
        let resolved_resp = p_res.client.request("codeAction/resolve", ra.clone());
        assert!(resolved_resp.get("error").is_none(), "codeAction/resolve failed: {resolved_resp}");
        let resolved = &resolved_resp["result"];
        assert!(resolved.get("edit").is_some_and(Value::is_object), "resolved action must have edit: {resolved}");
        for &target in check_files {
            assert_eq!(
                implement_action::edit_result(&p_res, resolved, target),
                implement_action::edit_result(&p_inl, ia, target),
                "resolved edit diverged from inline edit for {title_sub} on {target}"
            );
        }

        // Idempotent: resolving an already-resolved action returns valid CodeAction with same edit.
        let again = p_res.client.request("codeAction/resolve", resolved.clone());
        assert_eq!(&again["result"], resolved, "codeAction/resolve must be idempotent");

        if title_sub == "Add #include" {
            add_include_action = ra.clone();
        } else if title_sub == "Implement" {
            impl_action = ra.clone();
        }
    }

    // Stale data: once `widget.h` is included in `main.cpp`, resolving the old `addInclude` action
    // returns a valid CodeAction without `edit` (never null).
    let main_path = format!("{}/main.cpp", p_res.root);
    p_res.client.open(&main_path, "#include \"widget.h\"\nint f() { Widget w; return w.n; }\n");
    let stale_inc = p_res.client.request("codeAction/resolve", add_include_action.clone());
    assert!(stale_inc.get("error").is_none(), "{stale_inc}");
    assert!(stale_inc["result"].is_object(), "stale resolve must return CodeAction object, never null: {stale_inc}");
    assert!(stale_inc["result"].get("edit").is_none(), "already-included addInclude must not emit edit: {stale_inc}");

    // Stale data: unknown action or deleted declaration returns valid CodeAction without `edit`.
    let bogus = json!({"title": "Stale", "kind": "refactor.rewrite", "data": {"action": "unknown", "uri": p_res.uri("foo.h")}});
    let stale_bogus = p_res.client.request("codeAction/resolve", bogus.clone());
    assert_eq!(stale_bogus["result"], bogus);

    let foo_path = format!("{}/foo.h", p_res.root);
    p_res.client.open(&foo_path, "#pragma once\nclass Foo {};\n");
    let stale_impl = p_res.client.request("codeAction/resolve", impl_action.clone());
    assert!(stale_impl["result"].is_object() && stale_impl["result"].get("edit").is_none(), "{stale_impl}");
}

#[test]
fn code_action_returns_inline_edit_when_client_lacks_resolve_support() {
    let foo_h = "#pragma once\nclass Foo {\npublic:\n  int a();\n};\n";
    let foo_cpp = "#include \"foo.h\"\n";
    let files = [("foo.h", foo_h), ("foo.cpp", foo_cpp)];

    // Verify server advertises `resolveProvider: true` in capabilities.
    let (_dir, root) = tmp();
    std::fs::write(format!("{root}/foo.h"), foo_h).unwrap();
    std::fs::write(format!("{root}/foo.cpp"), foo_cpp).unwrap();
    write_cdb_for(&root, &["foo.cpp"]);
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let cap = &out[0]["result"]["capabilities"]["codeActionProvider"];
    assert_eq!(cap["resolveProvider"], json!(true), "server must advertise resolveProvider: true: {cap}");
    assert_eq!(cap["codeActionKinds"], json!(["refactor.rewrite", "quickfix"]), "{cap}");

    // Partial or missing client capabilities must keep inline `edit` and omit `data`.
    let non_resolve_caps = [
        json!({}),
        json!({"textDocument": {"codeAction": {"dataSupport": true}}}),
        json!({"textDocument": {"codeAction": {"resolveSupport": {"properties": ["edit"]}}}}),
        json!({"textDocument": {"codeAction": {"dataSupport": true, "resolveSupport": {"properties": ["command"]}}}}),
    ];
    for caps in non_resolve_caps {
        let mut p = Project::with_caps(&files, &["foo.cpp"], caps.clone());
        let acts = implement_action::actions(&mut p, "foo.h", "a();", 0);
        assert_eq!(acts.len(), 1, "expected 1 action for caps {caps}: {acts:?}");
        assert!(acts[0].get("edit").is_some_and(Value::is_object), "must return inline edit for caps {caps}: {}", acts[0]);
        assert!(acts[0].get("data").is_none(), "must omit data when resolve not supported for caps {caps}: {}", acts[0]);

        // Calling codeAction/resolve on an already-inline action is idempotent.
        let r = p.client.request("codeAction/resolve", acts[0].clone());
        assert_eq!(r["result"], acts[0], "resolve on inline action must be idempotent");
    }
}

#[test]
fn code_action_move_in_preview_rejects_unmergeable_params() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let h = concat!(
        "#pragma once\n",
        "#define MY_IN\n",
        "struct W {};\n",
        "struct S {\n",
        "  void f(void);\n",
        "  void sal(MY_IN W);\n",
        "  void fp(int (*)(int));\n",
        "  void cv(const int& a);\n",
        "};\n",
    );
    let cpp = concat!(
        "#include \"s.h\"\n",
        "void S::f() {}\n",
        "void S::sal(W w) {}\n",
        "void S::fp(int (*p)(int)) {}\n",
        "void S::cv(int const& b) {}\n",
    );
    let mut p = Project::with_caps(&[("s.h", h), ("s.cpp", cpp)], &["s.cpp"], resolve_caps);

    for needle in ["S::f()", "S::sal(", "S::fp(", "S::cv("] {
        let acts = implement_action::actions(&mut p, "s.cpp", needle, 0);
        assert!(
            !acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Move")),
            "unmergeable `{needle}` must not offer Move preview: {acts:?}"
        );
    }
}

#[test]
fn code_action_move_in_function_try_block_preview_and_resolve_parity() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let h = concat!(
        "#pragma once\n",
        "struct S {\n",
        "  int m;\n",
        "  S(int);\n",
        "};\n",
        "struct Bad {\n",
        "  int m;\n",
        "  Bad(int);\n",
        "};\n",
    );
    let cpp = concat!(
        "#include \"s.h\"\n",
        "S::S(int v) try : m(v) { } catch (...) { }\n",
        "Bad::Bad(int v) try : m(v) { } catch (...) {\n",
    );
    let mut p = Project::with_caps(&[("s.h", h), ("s.cpp", cpp)], &["s.cpp"], resolve_caps);

    let acts = implement_action::actions(&mut p, "s.cpp", "S::S(int", 0);
    let mv = acts.iter().find(|a| a["title"].as_str().unwrap_or("").starts_with("Move")).expect("expected Move preview for valid function-try-block");
    let resolved = p.client.request("codeAction/resolve", mv.clone())["result"].clone();
    assert!(resolved.get("edit").is_some_and(Value::is_object), "function-try-block must resolve with edit: {resolved}");
    let h2 = implement_action::edit_result(&p, &resolved, "s.h");
    let c2 = implement_action::edit_result(&p, &resolved, "s.cpp");
    assert!(h2.contains("try : m(v) { } catch (...) { }"), "header must contain catch handler: {h2}");
    assert!(!c2.contains("S::S(int") && !c2.contains("catch (...) { }"), "cpp must drop moved try-block: {c2}");

    let bad_acts = implement_action::actions(&mut p, "s.cpp", "Bad::Bad(int", 0);
    assert!(
        !bad_acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Move")),
        "unclosed catch must not offer Move preview: {bad_acts:?}"
    );
}

#[test]
fn code_action_override_pure_preview_parity_multi_base_unclosed_and_macro() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let h = concat!(
        "#pragma once\n",
        "#define PURE_AREA virtual double area() const = 0;\n",
        "struct A { virtual void f() = 0; };\n",
        "struct B { virtual void f() = 0; };\n",
        "template <class T> struct TA { virtual void g(T) = 0; };\n",
        "struct NB { virtual void g(int) = 0; };\n",
        "struct MBase { PURE_AREA };\n",
    );
    let cpp = concat!(
        "#include \"b.h\"\n",
        "struct C : A, B {\n  int cx;\n};\n",
        "struct D : TA<int>, NB {\n  int dx;\n};\n",
        "struct MDerived : MBase {\n  int mx;\n};\n",
    );
    let braceless = "#include \"b.h\"\nstruct Braceless : A\nstruct After {};\n";
    let unclosed = "#include \"b.h\"\nstruct Unclosed : A {\n  int ux;\n";
    let files = [("b.h", h), ("c.cpp", cpp), ("braceless.cpp", braceless), ("unclosed.cpp", unclosed)];
    let tus = ["c.cpp", "braceless.cpp", "unclosed.cpp"];

    let mut p_res = Project::with_caps(&files, &tus, resolve_caps);
    let mut p_inl = Project::new(&files, &tus);

    for (needle, label) in [("C : A", "multi non-template"), ("D : TA", "template + non-template")] {
        let ra = implement_action::actions(&mut p_res, "c.cpp", needle, 0)
            .into_iter()
            .find(|a| a["title"].as_str().unwrap_or("").contains("pure virtual"))
            .unwrap_or_else(|| panic!("missing override preview for {label}"));
        let ia = implement_action::actions(&mut p_inl, "c.cpp", needle, 0)
            .into_iter()
            .find(|a| a["title"].as_str().unwrap_or("").contains("pure virtual"))
            .unwrap_or_else(|| panic!("missing inline override for {label}"));
        assert_eq!(ra["title"], "Implement 1 pure virtual method", "preview count mismatch for {label}: {ra}");
        assert_eq!(ra["title"], ia["title"], "preview vs inline title mismatch for {label}");
        let resolved = p_res.client.request("codeAction/resolve", ra)["result"].clone();
        assert_eq!(
            implement_action::edit_result(&p_res, &resolved, "c.cpp"),
            implement_action::edit_result(&p_inl, &ia, "c.cpp"),
            "resolved edit mismatch for {label}"
        );
    }

    // Macro-declared pure virtual must NOT offer a dead preview.
    let macro_acts = implement_action::actions(&mut p_res, "c.cpp", "MDerived :", 0);
    assert!(
        !macro_acts.iter().any(|a| a["title"].as_str().unwrap_or("").contains("pure virtual")),
        "macro-declared pure virtual must not offer dead preview: {macro_acts:?}"
    );

    // Brace-less and unclosed classes must NOT offer dead previews.
    let bl_acts = implement_action::actions(&mut p_res, "braceless.cpp", "Braceless", 0);
    assert!(
        !bl_acts.iter().any(|a| a["title"].as_str().unwrap_or("").contains("pure virtual")),
        "brace-less class must not offer preview: {bl_acts:?}"
    );
    let uc_acts = implement_action::actions(&mut p_res, "unclosed.cpp", "Unclosed :", 0);
    assert!(
        !uc_acts.iter().any(|a| a["title"].as_str().unwrap_or("").contains("pure virtual")),
        "unclosed class must not offer preview: {uc_acts:?}"
    );
}

#[test]
fn code_action_implement_preview_rejects_macro_and_unclosed_paren() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let h = concat!(
        "#pragma once\n",
        "#define DECL_FOO void foo();\n",
        "class Foo {\n",
        "public:\n",
        "  DECL_FOO\n",
        "};\n",
        "class Bar {\n",
        "public:\n",
        "  int broken(int x\n",
        "};\n",
    );
    let cpp = "#include \"m.h\"\n";
    let mut p = Project::with_caps(&[("m.h", h), ("m.cpp", cpp)], &["m.cpp"], resolve_caps);

    let macro_acts = implement_action::actions(&mut p, "m.h", "DECL_FOO", 1);
    assert!(
        !macro_acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Implement")),
        "macro-declared method must not offer Implement preview: {macro_acts:?}"
    );

    let broken_acts = implement_action::actions(&mut p, "m.h", "broken", 0);
    assert!(
        !broken_acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Implement")),
        "unclosed-paren method must not offer Implement preview: {broken_acts:?}"
    );
}

#[test]
fn code_action_resolve_rejects_shifted_declaration() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let foo_h = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b();\n};\n";
    let foo_cpp = "#include \"foo.h\"\n";
    let mut p = Project::with_caps(&[("foo.h", foo_h), ("foo.cpp", foo_cpp)], &["foo.cpp"], resolve_caps);

    let acts = implement_action::actions(&mut p, "foo.h", "a();", 0);
    let impl_a = acts.iter().find(|a| a["title"] == "Implement 'Foo::a' in foo.cpp").unwrap().clone();

    let foo_path = format!("{}/foo.h", p.root);
    p.client.open(&foo_path, "#pragma once\nclass Foo {\npublic:\n  int b();\n};\n");

    let resolved = p.client.request("codeAction/resolve", impl_a.clone());
    assert!(resolved.get("error").is_none(), "{resolved}");
    assert_eq!(resolved["result"], impl_a, "shifted declaration must NOT attach Foo::b edit to Foo::a action");
}

#[test]
fn code_action_resolve_rejects_empty_or_missing_include_header() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let widget_h = "#pragma once\nstruct Widget { int n; };\n";
    let main_cpp = "#include \"widget.h\"\nint f() { Widget w; return w.n; }\n";
    let mut p = Project::with_caps(&[("widget.h", widget_h), ("main.cpp", main_cpp)], &["main.cpp"], resolve_caps);

    for header_field in [json!(""), Value::Null] {
        let mut data = json!({
            "action": "addInclude",
            "uri": p.uri("main.cpp"),
            "position": {"line": 1, "character": 10},
            "spelling": "widget.h",
            "angle": false,
        });
        if !header_field.is_null() {
            data["header"] = header_field;
        }
        let bad = json!({"title": "Add #include \"widget.h\"", "kind": "quickfix", "data": data});
        let r = p.client.request("codeAction/resolve", bad.clone());
        assert_eq!(r["result"], bad, "empty/missing header must be rejected without edit");
    }
}

#[test]
fn code_action_resolve_utf16_surrogate_and_include_cursor_boundaries() {
    let resolve_caps = json!({
        "textDocument": {
            "codeAction": {
                "dataSupport": true,
                "resolveSupport": {"properties": ["edit"]}
            }
        }
    });
    let foo_h = "#pragma once\nclass Foo {\npublic:\n  /* 😀 */ int a();\n};\n";
    let foo_cpp = "#include \"foo.h\"\n";
    let widget_h = "#pragma once\nstruct Widget { ~Widget(); int n; };\n";
    let other_cpp = "#include \"widget.h\"\nWidget w;\n";
    // Note: `Widget` at very end of file (no trailing newline) plus surrogate pair and destructor `~Widget`.
    let main_cpp = "void f(void* p) { /* 😀 */ Widget w; w.~Widget(); }\nWidget";
    let files = [
        ("foo.h", foo_h),
        ("foo.cpp", foo_cpp),
        ("widget.h", widget_h),
        ("other.cpp", other_cpp),
        ("main.cpp", main_cpp),
    ];
    let mut p = Project::with_caps(&files, &["foo.cpp", "other.cpp", "main.cpp"], resolve_caps);

    // 1. UTF-16 surrogate pair before `int a()` through deferred codeAction -> resolve.
    let acts = implement_action::actions(&mut p, "foo.h", "a();", 0);
    let ra = acts.iter().find(|a| a["title"] == "Implement 'Foo::a' in foo.cpp").unwrap().clone();
    assert!(ra.get("edit").is_none());
    let res = p.client.request("codeAction/resolve", ra)["result"].clone();
    assert!(implement_action::edit_result(&p, &res, "foo.cpp").contains("int Foo::a()"), "{res}");

    // 2. UTF-16 surrogate pair before `Widget w`, `~Widget` on `'~'`, and `Widget|` right at EOF.
    let li = LineIndex::new(main_cpp);
    let eof_off = main_cpp.len() as u32;
    let (eof_line, eof_char) = offset_to_position(main_cpp, &li, eof_off);
    let positions = [
        pos_of(main_cpp, "Widget w", 0),
        pos_of(main_cpp, "~Widget()", 0),
        json!({"line": eof_line, "character": eof_char}),
    ];
    for pos in positions {
        let r = p.client.request(
            "textDocument/codeAction",
            json!({"textDocument": {"uri": p.uri("main.cpp")}, "range": {"start": pos, "end": pos}, "context": {"diagnostics": []}}),
        );
        let inc = r["result"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["title"] == "Add #include \"widget.h\"")
            .unwrap_or_else(|| panic!("expected Add #include at {pos}: {r}"))
            .clone();
        assert!(inc.get("edit").is_none());
        let resolved = p.client.request("codeAction/resolve", inc)["result"].clone();
        let out = implement_action::edit_result(&p, &resolved, "main.cpp");
        assert!(out.starts_with("#include \"widget.h\"\n"), "resolved include failed at {pos}: {out}");
    }

    // 3. UTF-8 non-ASCII identifier/comment byte adjacent to non-identifier punctuation does not panic and skips cleanly.
    let ws_pos = pos_of(main_cpp, "{ /* 😀 */", 0);
    let empty = p.client.request(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": p.uri("main.cpp")}, "range": {"start": ws_pos, "end": ws_pos}, "context": {"diagnostics": []}}),
    );
    assert!(empty["result"].as_array().unwrap().is_empty(), "{empty}");
}

#[test]
fn signature_help_handles_comparisons_and_template_args_inside_call() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "template <class A, class B> struct Pair { Pair(A a, B b); };\n",
        "void foo(int a, int b, int c);\n",
        "void run(int a, int b, int c, int d, int e, int x) {\n",
        "  foo(a < b, c\n",
        "  foo(a < b, c > d, e\n",
        "  foo((a > b), c\n",
        "  foo((a > b, c), d\n",
        "  foo(Pair<int, int>{1, 2}, x\n",
        "  foo(std::pair<int, int>{1, 2}, x\n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);
    let li = LineIndex::new(src);
    let sig_after = |c: &mut Client, needle: &str| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        c.request(
            "textDocument/signatureHelp",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
        )
    };

    for (needle, want_param) in [
        ("foo(a < b, c", 1),
        ("foo(a < b, c > d, e", 2),
        ("foo((a > b), c", 1),
        ("foo((a > b, c), d", 1),
        ("foo(Pair<int, int>{1, 2}, x", 1),
        ("foo(std::pair<int, int>{1, 2}, x", 1),
    ] {
        let r = sig_after(&mut c, needle);
        assert_eq!(r["result"]["activeParameter"], want_param, "case `{needle}`: {r}");
        assert_eq!(r["result"]["signatures"][0]["label"], "foo(int a, int b, int c)", "case `{needle}`: {r}");
    }
}

#[test]
fn signature_help_respects_active_signature_help_on_retrigger() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "void pick(int a);\n",
        "void pick(int a, int b);\n",
        "void pick(int a, int b, int c);\n",
        "void helper(double x);\n",
        "void logf(const char* fmt, ...);\n",
        "void run() {\n",
        "  pick(1\n",
        "  pick(1, \n",
        "  pick(1, 2, \n",
        "  pick(1, helper(\n",
        "  logf(\"x\", 1, 2, \n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);
    let li = LineIndex::new(src);
    let sig_at = |c: &mut Client, needle: &str, context: Option<Value>| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        let mut params = json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}});
        if let Some(ctx) = context {
            params["context"] = ctx;
        }
        c.request("textDocument/signatureHelp", params)
    };

    // Initial request returns all 3 overloads with activeSignature == 0.
    let init = sig_at(&mut c, "pick(1", None)["result"].clone();
    assert_eq!(init["activeSignature"], 0, "{init}");
    let labels: Vec<&str> = init["signatures"].as_array().unwrap().iter().map(|s| s["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["pick(int a)", "pick(int a, int b)", "pick(int a, int b, int c)"]);

    // User manually cycled to overload #2 (`pick(int a, int b, int c)`), then retriggered after `, `.
    let mut prev2 = init.clone();
    prev2["activeSignature"] = json!(2);
    let r = sig_at(&mut c, "pick(1, ", Some(json!({"triggerKind": 2, "triggerCharacter": ",", "isRetrigger": true, "activeSignatureHelp": prev2})))["result"].clone();
    let active_idx = r["activeSignature"].as_u64().unwrap() as usize;
    assert_eq!(r["signatures"][active_idx]["label"], "pick(int a, int b, int c)", "sticky selection lost on retrigger: {r}");
    assert_eq!(r["activeParameter"], 1, "{r}");

    // When `isRetrigger` is false, activeSignatureHelp is ignored and best overload (0) wins.
    let r_no_retrigger = sig_at(&mut c, "pick(1", Some(json!({"triggerKind": 1, "isRetrigger": false, "activeSignatureHelp": prev2})))["result"].clone();
    assert_eq!(r_no_retrigger["activeSignature"], 0, "must not stick when isRetrigger=false: {r_no_retrigger}");

    // Once argument count exceeds selected overload's arity (overload #1 has 2 params, now typing arg #2),
    // server switches back to best viable overload (`activeSignature == 0`, which is the 3-param overload).
    let mut prev1 = init.clone();
    prev1["activeSignature"] = json!(1);
    let r_exceeded = sig_at(&mut c, "pick(1, 2, ", Some(json!({"triggerKind": 2, "triggerCharacter": ",", "isRetrigger": true, "activeSignatureHelp": prev1})))["result"].clone();
    assert_eq!(r_exceeded["activeSignature"], 0, "exceeded arity must switch back to best viable overload: {r_exceeded}");
    assert_eq!(r_exceeded["signatures"][0]["label"], "pick(int a, int b, int c)", "{r_exceeded}");

    // Switching callee to a nested call `pick(1, helper(` resets to `helper` with activeSignature == 0.
    let r_nested = sig_at(&mut c, "pick(1, helper(", Some(json!({"triggerKind": 2, "triggerCharacter": "(", "isRetrigger": true, "activeSignatureHelp": prev1})))["result"].clone();
    assert_eq!(r_nested["activeSignature"], 0, "{r_nested}");
    assert_eq!(r_nested["signatures"][0]["label"], "helper(double x)", "{r_nested}");

    // Variadic overload clamps activeParameter to the last parameter (`...`).
    let r_var = sig_at(&mut c, "logf(\"x\", 1, 2, ", None)["result"].clone();
    assert_eq!(r_var["signatures"][0]["label"], "logf(const char* fmt, ...)", "{r_var}");
    assert_eq!(r_var["activeParameter"], 1, "variadic activeParameter must clamp to last param: {r_var}");

    // Even when maxOverloads truncates below the selected overload's rank, sticky selection keeps it visible.
    c.notify("workspace/didChangeConfiguration", json!({"settings": {"signatureHelp": {"maxOverloads": 2}}}));
    let r_trunc = sig_at(&mut c, "pick(1", Some(json!({"triggerKind": 3, "isRetrigger": true, "activeSignatureHelp": prev2})))["result"].clone();
    let trunc_idx = r_trunc["activeSignature"].as_u64().unwrap() as usize;
    assert_eq!(r_trunc["signatures"].as_array().unwrap().len(), 2, "{r_trunc}");
    assert_eq!(r_trunc["signatures"][trunc_idx]["label"], "pick(int a, int b, int c)", "sticky overload past truncation cap must remain selected: {r_trunc}");
}

#[test]
fn signature_help_supports_brace_init_and_ignores_blocks() {
    use lightspeed::base::hash::hash_bytes;

    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let orig = concat!(
        "struct Base { Base(); };\n",
        "struct Widget {\n",
        "  Widget();\n",
        "  Widget(int a);\n",
        "  Widget(int a, const char* b);\n",
        "};\n",
        "using WAlias = Widget;\n",
        "template <class T> struct Box { Box(T a, T b); };\n",
    );
    std::fs::write(&a, orig).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    // Verify capabilities advertise `{` as a signatureHelp trigger character.
    let mut s = Server::new(None);
    let mut out = Vec::new();
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_uri(&root), "capabilities": {}}}), &mut out);
    let triggers: Vec<&str> = out[0]["result"]["capabilities"]["signatureHelpProvider"]["triggerCharacters"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(triggers.contains(&"{"), "expected `{{` in signatureHelpProvider.triggerCharacters: {triggers:?}");

    let src = concat!(
        "struct Base { Base(); };\n",
        "struct Widget {\n",
        "  Widget();\n",
        "  Widget(int a);\n",
        "  Widget(int a, const char* b);\n",
        "};\n",
        "using WAlias = Widget;\n",
        "template <class T> struct Box { Box(T a, T b); };\n",
        "struct Sub : public Widget {\n",
        "  Sub(int x) : Widget{x, \n",
        "};\n",
        "class Sub2 : Widget {\n",
        "};\n",
        "class Sub3 : Base, Widget {\n",
        "};\n",
        "struct BadFn {\n",
        "  void f() const { \n",
        "  void g() override { \n",
        "};\n",
        "struct MemberInit {\n",
        "public:\n",
        "  Widget member{1, \n",
        "};\n",
        "auto trail() -> Widget { \n",
        "auto declt() -> decltype(Widget{}) { \n",
        "namespace Widget { \n",
        "void run() {\n",
        "  if (true) { \n",
        "  Widget{1, \n",
        "  Widget w{1, \n",
        "  WAlias{1, \n",
        "  Box<int>{1, \n",
        "}\n",
    );

    let mut c = Client::new(&root);
    c.open(&a, orig);
    c.change(&a, src);

    let is_indexed = |c: &Client, text: &str| {
        let idx = c.server.index().unwrap();
        idx.file_index(&a).is_some_and(|i| idx.files[i].content_hash == hash_bytes(text.as_bytes()))
    };
    assert!(!is_indexed(&c, src), "buffer should start pending");

    let li = LineIndex::new(src);
    let sig_after = |c: &mut Client, needle: &str, ctx: Option<Value>| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        let mut p = json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}});
        if let Some(ctx) = ctx {
            p["context"] = ctx;
        }
        c.request("textDocument/signatureHelp", p)
    };

    // Fast-reject triggerCharacter `{` on non-brace-init blocks MUST return null WITHOUT applying pending edits!
    let brace_ctx = Some(json!({"triggerKind": 2, "triggerCharacter": "{"}));
    for block in [
        "if (true) {",
        "void f() const {",
        "void g() override {",
        "struct Widget {",
        "struct Sub : public Widget {",
        "auto trail() -> Widget {",
        "auto declt() -> decltype(Widget{}) {",
        "namespace Widget {",
    ] {
        let r = sig_after(&mut c, block, brace_ctx.clone());
        assert!(r["result"].is_null(), "fast-reject expected null for `{block}`: {r}");
        assert!(!is_indexed(&c, src), "fast-reject for `{block}` must NOT trigger apply()/re-index");
    }

    // Positive brace-init sites return constructors with activeParameter == 1.
    for (needle, expected_prefix) in [
        ("Widget{1, ", "Widget("),
        ("Widget w{1, ", "Widget("),
        ("WAlias{1, ", "Widget("),
        ("Box<int>{1, ", "Box("),
        ("Sub(int x) : Widget{x, ", "Widget("),
        ("Widget member{1, ", "Widget("),
    ] {
        let r = sig_after(&mut c, needle, None);
        assert!(!r["result"].is_null(), "expected signatureHelp for `{needle}`: {r}");
        assert_eq!(r["result"]["activeParameter"], 1, "case `{needle}`: {r}");
        let label = r["result"]["signatures"][0]["label"].as_str().unwrap();
        assert!(label.starts_with(expected_prefix), "case `{needle}` got `{label}`: {r}");
    }

    // Even on manual invocation (no trigger fast-reject), block/class/namespace/trailing-return headers MUST return null.
    for block in [
        "struct Widget {",
        "struct Sub : public Widget {",
        "class Sub2 : Widget {",
        "class Sub3 : Base, Widget {",
        "void f() const { ",
        "void g() override { ",
        "auto trail() -> Widget { ",
        "auto declt() -> decltype(Widget{}) { ",
        "namespace Widget { ",
        "if (true) { ",
    ] {
        let r = sig_after(&mut c, block, None);
        assert!(r["result"].is_null(), "manual signatureHelp must return null for `{block}`: {r}");
    }
}

#[test]
fn signature_help_preserves_doc_comments_with_more_overloads() {
    let (_d, root) = tmp();
    let h = format!("{root}/send.h");
    let a = format!("{root}/a.cpp");
    let htxt = concat!(
        "#pragma once\n",
        "/// Doc for send overload 0.\n",
        "void send();\n",
        "/// Doc for send overload 1.\n",
        "void send(int a);\n",
        "/// Doc for send overload 2.\n",
        "void send(int a, int b);\n",
        "/// Doc for send overload 3.\n",
        "void send(int a, int b, int c);\n",
        "/// Doc for send overload 4.\n",
        "void send(int a, int b, int c, int d);\n",
    );
    let atxt = concat!(
        "#include \"send.h\"\n",
        "void send() {}\n",
        "void run() {\n",
        "  send(\n",
        "}\n",
    );
    std::fs::write(&h, htxt).unwrap();
    std::fs::write(&a, atxt).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let mut c = Client::new(&root);
    c.open(&a, atxt);
    c.notify("workspace/didChangeConfiguration", json!({"settings": {"signatureHelp": {"maxOverloads": 2}}}));

    let off = (atxt.find("  send(").unwrap() + "  send(".len()) as u32;
    let (line, character) = offset_to_position(atxt, &LineIndex::new(atxt), off);
    let r = c.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
    );
    let sigs = r["result"]["signatures"].as_array().unwrap();
    assert_eq!(sigs.len(), 2, "{r}");
    let doc0 = sigs[0]["documentation"]["value"].as_str().unwrap_or("");
    let doc1 = sigs[1]["documentation"]["value"].as_str().unwrap_or("");
    assert!(doc0.contains("Doc for send overload 0.") && doc0.contains("+3 more overloads"), "doc0: {doc0:?}");
    assert!(doc1.contains("Doc for send overload 1.") && doc1.contains("+3 more overloads"), "doc1: {doc1:?}");

    // When all 5 overloads fit (more == 0), doc comment is still shown without any `+N more overloads` suffix.
    c.notify("workspace/didChangeConfiguration", json!({"settings": {"signatureHelp": {"maxOverloads": 5}}}));
    let r_all = c.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
    );
    let sigs_all = r_all["result"]["signatures"].as_array().unwrap();
    assert_eq!(sigs_all.len(), 5, "{r_all}");
    let doc_all0 = sigs_all[0]["documentation"]["value"].as_str().unwrap_or("");
    assert!(doc_all0.contains("Doc for send overload 0.") && !doc_all0.contains("more overload"), "doc_all0: {doc_all0:?}");
}

#[test]
fn signature_help_template_vs_comparison_edge_cases() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "template <class T> T min(T a, T b);\n",
        "void foo(int a, int b, int c);\n",
        "void run(int a, int b, int c, int d, int e, int x) {\n",
        "  foo(min < b, c >= d, e\n",
        "  foo(min < b, c > d, e\n",
        "  foo(a < b, c > (d), e\n",
        "  foo(min<int>(a, b), x\n",
        "  foo(std::make_pair<int, int>(1, 2), x\n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);
    let li = LineIndex::new(src);
    let sig_after = |c: &mut Client, needle: &str| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        c.request(
            "textDocument/signatureHelp",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
        )
    };

    for (needle, want_param) in [
        ("foo(min < b, c >= d, e", 2),
        ("foo(min < b, c > d, e", 2),
        ("foo(a < b, c > (d), e", 2),
        ("foo(min<int>(a, b), x", 1),
        ("foo(std::make_pair<int, int>(1, 2), x", 1),
    ] {
        let r = sig_after(&mut c, needle);
        assert_eq!(r["result"]["activeParameter"], want_param, "case `{needle}`: {r}");
    }
}

#[test]
fn signature_help_brace_init_trailing_return_attrs_shadowing_and_fast_reject() {
    use lightspeed::base::hash::hash_bytes;

    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let orig = concat!(
        "using MyInt = int;\n",
        "struct Widget { Widget(); Widget(int a, int b); };\n",
        "struct state { state(); state(const char* s); };\n",
        "template <class T> struct Box { Box(T a, T b); };\n",
        "namespace ns { struct Widget { Widget(int a, int b); }; }\n",
    );
    std::fs::write(&a, orig).unwrap();
    write_cdb_for(&root, &["a.cpp"]);

    let src = concat!(
        "using MyInt = int;\n",
        "struct Widget { Widget(); Widget(int a, int b); };\n",
        "struct state { state(); state(const char* s); };\n",
        "template <class T> struct Box { Box(T a, T b); };\n",
        "namespace ns { struct Widget { Widget(int a, int b); }; }\n",
        "struct Sub : Widget { \n",
        "class SubV : virtual Widget { \n",
        "enum class E : MyInt { \n",
        "namespace A::B { \n",
        "struct Box<int> { \n",
        "struct __declspec(dllexport) SubA : Widget { \n",
        "class alignas(16) SubB : Widget { \n",
        "struct [[nodiscard]] MY_API Widget { \n",
        "auto f1() -> const Widget { \n",
        "auto f2() -> volatile Widget { \n",
        "auto f3() -> const Box<int> { \n",
        "auto f4() -> typename ns::Widget { \n",
        "auto f5() -> Box<int> { \n",
        "void run() {\n",
        "  auto lam = []() -> const Widget { \n",
        "  Widget state{1, \n",
        "  Box<int> state2{1, \n",
        "}\n",
    );

    let mut c = Client::new(&root);
    c.open(&a, orig);
    c.change(&a, src);

    let is_indexed = |c: &Client, text: &str| {
        let idx = c.server.index().unwrap();
        idx.file_index(&a).is_some_and(|i| idx.files[i].content_hash == hash_bytes(text.as_bytes()))
    };
    assert!(!is_indexed(&c, src), "buffer should start pending");

    let li = LineIndex::new(src);
    let sig_after = |c: &mut Client, needle: &str, ctx: Option<Value>| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        let mut p = json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}});
        if let Some(ctx) = ctx {
            p["context"] = ctx;
        }
        c.request("textDocument/signatureHelp", p)
    };

    // Findings 2 & 5: `{` trigger fast-rejects block/trailing-return headers before apply(false).
    let brace_ctx = Some(json!({"triggerKind": 2, "triggerCharacter": "{"}));
    for block in [
        "struct Sub : Widget {",
        "class SubV : virtual Widget {",
        "enum class E : MyInt {",
        "namespace A::B {",
        "struct Box<int> {",
        "auto f1() -> const Widget {",
        "auto f2() -> volatile Widget {",
        "auto f3() -> const Box<int> {",
        "auto f4() -> typename ns::Widget {",
        "auto f5() -> Box<int> {",
        "[]() -> const Widget {",
    ] {
        let r = sig_after(&mut c, block, brace_ctx.clone());
        assert!(r["result"].is_null(), "fast-reject expected null for `{block}`: {r}");
        assert!(!is_indexed(&c, src), "fast-reject for `{block}` must NOT trigger apply()/re-index");
    }

    // Finding 4: `Widget state{1, ` resolves `Widget`'s constructors, NOT unrelated `struct state`.
    let r = sig_after(&mut c, "Widget state{1, ", None);
    assert_eq!(r["result"]["signatures"][0]["label"], "Widget(int a, int b)", "must pick Widget over shadowed var name `state`: {r}");
    assert_eq!(r["result"]["activeParameter"], 1, "{r}");

    let r = sig_after(&mut c, "Box<int> state2{1, ", None);
    assert_eq!(r["result"]["signatures"][0]["label"], "Box(T a, T b)", "{r}");
    assert_eq!(r["result"]["activeParameter"], 1, "{r}");

    // Findings 2 & 3: manual signatureHelp also returns null for trailing-return cv/typename and multi-attr/declspec/alignas headers.
    for block in [
        "auto f1() -> const Widget { ",
        "auto f2() -> volatile Widget { ",
        "auto f3() -> const Box<int> { ",
        "auto f4() -> typename ns::Widget { ",
        "[]() -> const Widget { ",
        "struct __declspec(dllexport) SubA : Widget { ",
        "class alignas(16) SubB : Widget { ",
        "struct [[nodiscard]] MY_API Widget { ",
    ] {
        let r = sig_after(&mut c, block, None);
        assert!(r["result"].is_null(), "manual signatureHelp must return null for `{block}`: {r}");
    }
}

#[test]
fn signature_help_fn_ptr_ellipsis_not_variadic_and_omits_empty_documentation() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let src = concat!(
        "void set_logger(int level, void (*cb)(const char* fmt, ...));\n",
        "void set_logger2(int level, void (*cb)(const char* fmt, ...));\n",
        "void set_logger2(int level, int a, int b);\n",
        "void run(void (*cb)(const char*, ...)) {\n",
        "  set_logger(1, cb, 3\n",
        "  set_logger2(1, 2, \n",
        "}\n",
    );
    std::fs::write(&a, src).unwrap();
    write_cdb_for(&root, &["a.cpp"]);
    let mut c = Client::new(&root);
    c.open(&a, src);
    let li = LineIndex::new(src);
    let sig_after = |c: &mut Client, needle: &str| -> Value {
        let off = (src.find(needle).unwrap() + needle.len()) as u32;
        let (line, character) = offset_to_position(src, &li, off);
        c.request(
            "textDocument/signatureHelp",
            json!({"textDocument": {"uri": path_to_uri(&a)}, "position": {"line": line, "character": character}}),
        )
    };

    // Finding 6: nested `...` inside function-pointer param does NOT make `set_logger` variadic,
    // so activeParameter stays 2 (not clamped to 1).
    let r = sig_after(&mut c, "set_logger(1, cb, 3");
    assert_eq!(r["result"]["activeParameter"], 2, "fn-ptr ellipsis must not clamp activeParameter: {r}");
    // Finding 7: `documentation` field is omitted when neither a doc comment nor `more > 0` exists.
    assert!(r["result"]["signatures"][0].get("documentation").is_none(), "empty documentation must be omitted: {r}");

    // Non-variadic 2-param fn-ptr overload must not outrank the 3-param overload at activeParameter == 2.
    let r2 = sig_after(&mut c, "set_logger2(1, 2, ");
    assert_eq!(r2["result"]["signatures"][0]["label"], "set_logger2(int level, int a, int b)", "{r2}");
    assert_eq!(r2["result"]["activeParameter"], 2, "{r2}");
}

#[test]
fn code_action_expand_macro_inline() {
    let (_d, root) = tmp();
    let src = "\
#define ANSWER 40 + 2
#define ADD(a, b) ((a) + (b))
int f() {
    int x = ANSWER;
    int y = ADD(x, 10);
    return x + y;
}
";
    let p = format!("{root}/a.cpp");
    let u = path_to_uri(&p);
    std::fs::write(&p, src).unwrap();
    let mut c = Client::new(&root);
    c.open(&p, src);

    // Object-like macro `ANSWER`
    let pos_obj = pos_of(src, "ANSWER;", 0);
    let r = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": u},
            "range": {"start": pos_obj, "end": pos_obj},
            "context": {"diagnostics": []},
        }),
    );
    let acts = r["result"].as_array().unwrap();
    let act = acts.iter().find(|a| a["title"] == "Expand macro 'ANSWER' inline").expect("expected object-like expand action");
    let changes = act["edit"]["changes"][&u].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["newText"], "40 + 2");

    // Function-like macro `ADD(x, 10)`
    let pos_fn = pos_of(src, "ADD(x, 10)", 0);
    let r2 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": u},
            "range": {"start": pos_fn, "end": pos_fn},
            "context": {"diagnostics": []},
        }),
    );
    let acts2 = r2["result"].as_array().unwrap();
    let act2 = acts2.iter().find(|a| a["title"] == "Expand macro 'ADD' inline").expect("expected function-like expand action");
    let changes2 = act2["edit"]["changes"][&u].as_array().unwrap();
    assert_eq!(changes2.len(), 1);
    assert_eq!(changes2[0]["newText"], "((x) + (10))");

    // `#define ANSWER` definition site should NOT offer expand
    let pos_def = pos_of(src, "ANSWER 40", 0);
    let r3 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": u},
            "range": {"start": pos_def, "end": pos_def},
            "context": {"diagnostics": []},
        }),
    );
    let acts3 = r3["result"].as_array().unwrap();
    assert!(!acts3.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Expand macro")));
}

#[test]
fn code_action_expand_macro_in_header_with_inherited_flags() {
    let (_d, root) = tmp();
    let inc_dir = format!("{root}/inc");
    let refl_dir = format!("{inc_dir}/Engine.Reflection");
    std::fs::create_dir_all(&refl_dir).unwrap();
    let decl_h = format!("{refl_dir}/DeclareModule.h");
    std::fs::write(
        &decl_h,
        "\
#pragma once
namespace fb {
class ModuleInfo {};
class RuntimeModule;
struct ModuleBindContext;
class TestList;
#define FB_DECLARE_MODULE(name) \\
    struct name##_Module \\
    { \\
        static FB_##name##_API ::fb::ModuleInfo c_ModuleInfo; \\
        static constexpr auto getName() -> decltype(#name) { return #name; } \\
        static FB_##name##_API ::fb::RuntimeModule* bind(const ::fb::ModuleBindContext& bindContext); \\
        static FB_##name##_API ::fb::RuntimeModule* bind(); \\
        static FB_##name##_API ::fb::TestList& testList(); \\
        static FB_##name##_API void forceLinkTypes(); \\
    }
}
",
    )
    .unwrap();

    let mod_h = format!("{root}/Module.h");
    let mod_src = "\
#pragma once
#include <Engine.Reflection/DeclareModule.h>
#define FB_ToolAssetHub_API
FB_DECLARE_MODULE(ToolAssetHub);
";
    std::fs::write(&mod_h, mod_src).unwrap();

    let main_cpp = format!("{root}/main.cpp");
    std::fs::write(&main_cpp, "#include \"Module.h\"\nint main() { return 0; }\n").unwrap();

    // Only main.cpp is in compile_commands.json; Module.h inherits -I<inc_dir> via flag_entry.
    let cdb = json!([{
        "directory": root,
        "command": format!("clang++ -I{inc_dir} -c main.cpp"),
        "file": main_cpp,
    }]);
    std::fs::write(format!("{root}/compile_commands.json"), cdb.to_string()).unwrap();

    let mut c = Client::new(&root);
    c.open(&mod_h, mod_src);

    let u = path_to_uri(&mod_h);
    let pos = pos_of(mod_src, "FB_DECLARE_MODULE(ToolAssetHub)", 0);
    let r = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": u},
            "range": {"start": pos, "end": pos},
            "context": {"diagnostics": []},
        }),
    );
    let acts = r["result"].as_array().unwrap();
    let act = acts
        .iter()
        .find(|a| a["title"] == "Expand macro 'FB_DECLARE_MODULE' inline")
        .expect("expected expand macro action for FB_DECLARE_MODULE in header");
    let changes = act["edit"]["changes"][&u].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    let expanded = changes[0]["newText"].as_str().unwrap();
    assert!(expanded.contains("struct ToolAssetHub_Module"), "expanded was:\n{expanded}");
    assert!(expanded.contains("c_ModuleInfo;"), "expanded was:\n{expanded}");
    assert!(expanded.contains("return \"ToolAssetHub\";"), "expanded was:\n{expanded}");
    assert!(expanded.contains('\n'), "complex struct macro should format onto multiple lines:\n{expanded}");
}

#[test]
fn code_action_expand_macro_skips_non_expandable() {
    let (_d, root) = tmp();
    let src = "\
#define EMPTY_API
#define EXPORT_API __declspec(dllexport)
#define FORCE_INL __forceinline
#define NO_DISC [[nodiscard]]
#define FLAG_ON 1
#ifdef FLAG_ON
EMPTY_API EXPORT_API FORCE_INL NO_DISC int f() {
    return __LINE__;
}
#endif
";
    let p = format!("{root}/b.cpp");
    let u = path_to_uri(&p);
    std::fs::write(&p, src).unwrap();
    let mut c = Client::new(&root);
    c.open(&p, src);

    for needle in ["FLAG_ON\nEMPTY_API", "EMPTY_API EXPORT_API", "EXPORT_API FORCE_INL", "FORCE_INL NO_DISC", "NO_DISC int", "__LINE__"] {
        let pos = pos_of(src, needle, 0);
        let r = c.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": u},
                "range": {"start": pos, "end": pos},
                "context": {"diagnostics": []},
            }),
        );
        let acts = r["result"].as_array().unwrap();
        assert!(
            !acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Expand macro")),
            "should not offer expand for {needle:?}, got: {acts:?}"
        );
    }
}

#[test]
fn code_action_move_definition_only_on_function_name() {
    let h = "#pragma once\nclass Foo {\npublic:\n  int a();\n  int b(int x) {\n    return x + 1;\n  }\n};\n";
    let c = "#include \"foo.h\"\nint Foo::a() {\n  return 42;\n}\n";
    let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);

    // On function name -> offered.
    assert!(implement_action::actions(&mut p, "foo.h", "b(int", 0).iter().any(|a| a["title"].as_str().unwrap().starts_with("Move")));
    assert!(implement_action::actions(&mut p, "foo.cpp", "Foo::a", 0).iter().any(|a| a["title"].as_str().unwrap().starts_with("Move")));
    assert!(implement_action::actions(&mut p, "foo.cpp", "a() {", 0).iter().any(|a| a["title"].as_str().unwrap().starts_with("Move")));

    // Inside function body -> NOT offered.
    assert!(!implement_action::actions(&mut p, "foo.h", "return x + 1", 0).iter().any(|a| a["title"].as_str().unwrap().starts_with("Move")));
    assert!(!implement_action::actions(&mut p, "foo.cpp", "return 42", 0).iter().any(|a| a["title"].as_str().unwrap().starts_with("Move")));
}

#[test]
fn code_action_implement_single_missing_member_from_class() {
    let h = "#pragma once\nclass Foo {\npublic:\n  int onlyOne();\n};\n";
    let c = "#include \"foo.h\"\n";
    let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
    let acts = implement_action::actions(&mut p, "foo.h", "Foo {", 0);
    let act = acts
        .iter()
        .find(|a| a["title"] == "Implement 'Foo::onlyOne' in foo.cpp")
        .unwrap_or_else(|| panic!("expected single-member implement action on class header: {acts:?}"));
    let out = implement_action::edit_result(&p, act, "foo.cpp");
    assert!(out.contains("int Foo::onlyOne() {\n}"), "{out}");
}

#[test]
fn code_action_override_virtuals_inline_and_out_of_line() {
    let base = "#pragma once\nstruct Base {\n  virtual ~Base() = default;\n  virtual void tick() = 0;\n  virtual int score(int x = 1) const = 0;\n  virtual void onStart();\n  virtual void sealed() final;\n};\n";
    let derived_h = "#pragma once\n#include \"base.h\"\nclass Derived : public Base {\n  int m_val;\n};\n";
    let derived_cpp = "#include \"derived.h\"\n";
    let mut p = Project::new(
        &[("base.h", base), ("derived.h", derived_h), ("derived.cpp", derived_cpp)],
        &["derived.cpp"],
    );

    let acts = implement_action::actions(&mut p, "derived.h", "Derived : public", 0);

    // 1. Pure virtuals inline.
    let pure_inl = acts
        .iter()
        .find(|a| a["title"] == "Override 2 pure virtual methods inline")
        .unwrap_or_else(|| panic!("missing inline pure override: {acts:?}"));
    let h_inl = implement_action::edit_result(&p, pure_inl, "derived.h");
    assert!(h_inl.contains("void tick() override {}"), "{h_inl}");
    assert!(h_inl.contains("int score(int x = 1) const override { return {}; }"), "{h_inl}");

    // 2. Pure virtuals out-of-line (.h + .cpp).
    let pure_ool = acts
        .iter()
        .find(|a| a["title"] == "Override 2 pure virtual methods in derived.cpp")
        .unwrap_or_else(|| panic!("missing out-of-line pure override: {acts:?}"));
    let h_ool = implement_action::edit_result(&p, pure_ool, "derived.h");
    let c_ool = implement_action::edit_result(&p, pure_ool, "derived.cpp");
    assert!(h_ool.contains("void tick() override;"), "{h_ool}");
    assert!(h_ool.contains("int score(int x = 1) const override;"), "{h_ool}");
    assert!(c_ool.contains("void Derived::tick() {\n}"), "{c_ool}");
    assert!(c_ool.contains("int Derived::score(int x) const {\n    return {};\n}"), "{c_ool}");

    // 3. Non-pure virtuals (onStart offered inline + out-of-line; final `sealed` skipped).
    let np_inl = acts
        .iter()
        .find(|a| a["title"] == "Override 'Base::onStart' inline")
        .unwrap_or_else(|| panic!("missing non-pure inline override: {acts:?}"));
    assert!(implement_action::edit_result(&p, np_inl, "derived.h").contains("void onStart() override {}"));
    let np_ool = acts
        .iter()
        .find(|a| a["title"] == "Override 'Base::onStart' in derived.cpp")
        .unwrap_or_else(|| panic!("missing non-pure out-of-line override: {acts:?}"));
    assert!(implement_action::edit_result(&p, np_ool, "derived.cpp").contains("void Derived::onStart() {\n}"));
    assert!(!acts.iter().any(|a| a["title"].as_str().unwrap_or("").contains("sealed")), "final method must not be offered: {acts:?}");
}

#[test]
fn code_action_fill_missing_switch_cases() {
    let src = "\
enum class Color { Red, Green, Blue };
void paint(Color c) {
    switch (c) {
    case Color::Red:
        break;
    default:
        break;
    }
}
";
    let mut p = Project::new(&[("a.cpp", src)], &["a.cpp"]);
    let acts = implement_action::actions(&mut p, "a.cpp", "switch (c)", 0);
    let act = acts
        .iter()
        .find(|a| a["title"] == "Add 2 missing switch cases")
        .unwrap_or_else(|| panic!("missing switch cases action: {acts:?}"));
    let out = implement_action::edit_result(&p, act, "a.cpp");
    assert!(out.contains("case Color::Green:\n"), "{out}");
    assert!(out.contains("case Color::Blue:\n"), "{out}");
    assert!(out.find("case Color::Blue:").unwrap() < out.find("default:").unwrap(), "{out}");
}

#[test]
fn code_action_generate_ctor_and_accessors() {
    let h = "\
#pragma once
struct Name {};
class Person {
    Name m_name;
    int m_age;
public:
    int publicTag;
};
";
    let c = "#include \"person.h\"\n";
    let mut p = Project::new(&[("person.h", h), ("person.cpp", c)], &["person.cpp"]);

    // Constructor from fields on class name.
    let acts = implement_action::actions(&mut p, "person.h", "Person {", 0);
    let ctor = acts
        .iter()
        .find(|a| a["title"] == "Generate constructor for 'Person'")
        .unwrap_or_else(|| panic!("missing generate ctor: {acts:?}"));
    let out = implement_action::edit_result(&p, ctor, "person.h");
    assert!(out.contains("Person(const Name& name, int age, int publicTag_) : m_name(name), m_age(age), publicTag(publicTag_) {}"), "{out}");

    // Getter/setter on private field `m_name`.
    let acts = implement_action::actions(&mut p, "person.h", "m_name", 0);
    let acc = acts
        .iter()
        .find(|a| a["title"] == "Generate getter and setter for 'm_name'")
        .unwrap_or_else(|| panic!("missing getter/setter: {acts:?}"));
    let out = implement_action::edit_result(&p, acc, "person.h");
    assert!(out.contains("const Name& getName() const { return m_name; }"), "{out}");
    assert!(out.contains("void setName(const Name& value) { m_name = value; }"), "{out}");

    // Not offered on public field.
    let pub_acts = implement_action::actions(&mut p, "person.h", "publicTag", 0);
    assert!(!pub_acts.iter().any(|a| a["title"].as_str().unwrap_or("").contains("getter")), "{pub_acts:?}");
}

#[test]
fn code_action_declare_in_header_and_replace_auto() {
    let h = "#pragma once\nclass Foo {\npublic:\n  int existing();\n};\n";
    let c = "\
#include \"foo.h\"
int Foo::existing() { return 1; }
int Foo::helper(int x) const {
    auto v = existing();
    return v + x;
}
";
    let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);

    // Declare missing Foo::helper in foo.h.
    let acts = implement_action::actions(&mut p, "foo.cpp", "Foo::helper", 0);
    let decl = acts
        .iter()
        .find(|a| a["title"] == "Declare 'Foo::helper' in foo.h")
        .unwrap_or_else(|| panic!("missing declare-in-header action: {acts:?}"));
    let h_out = implement_action::edit_result(&p, decl, "foo.h");
    assert!(h_out.contains("int helper(int x) const;"), "{h_out}");

    // Replace `auto` with `int` from anywhere on the line (on `auto`, before `auto`, on var name, or on RHS).
    for needle in ["auto v", "    auto v", "v = existing()", "existing();"] {
        let acts = implement_action::actions(&mut p, "foo.cpp", needle, 0);
        let rep = acts
            .iter()
            .find(|a| a["title"] == "Replace 'auto' with 'int'")
            .unwrap_or_else(|| panic!("missing replace-auto action at {needle:?}: {acts:?}"));
        let c_out = implement_action::edit_result(&p, rep, "foo.cpp");
        assert!(c_out.contains("int v = existing();"), "{c_out}");
    }

    // Other lines without `auto` must not offer replace-auto.
    let acts = implement_action::actions(&mut p, "foo.cpp", "return v + x;", 0);
    assert!(
        !acts.iter().any(|a| a["title"].as_str().unwrap_or("").starts_with("Replace 'auto'")),
        "unexpected replace-auto on non-auto line: {acts:?}"
    );
}

#[test]
fn replace_auto_strips_leading_and_enclosing_namespaces() {
    let h = "\
#pragma once
namespace other {
template <typename T> struct Handle {};
struct Gadget {};
}
namespace app {
namespace sub { struct Widget {}; }
template <typename T> struct Handle {};
struct Item {};
struct Store {
    template <typename T> Handle<T> edit();
    sub::Widget makeWidget();
    ::other::Gadget makeGadget();
};
struct System {
    Store& getStore();
    void tick();
};
}
";
    let c = "\
#include \"sys.h\"
namespace app {
void System::tick() {
    auto h = getStore().edit<Item>();
    auto w = getStore().makeWidget();
    auto g = getStore().makeGadget();
    auto selfPtr = this;
}
}
";
    let mut p = Project::new(&[("sys.h", h), ("sys.cpp", c)], &["sys.cpp"]);

    for (needle, expected_ty) in [
        ("auto h", "Handle<Item>"),
        ("auto w", "sub::Widget"),
        ("auto g", "other::Gadget"),
        ("auto selfPtr", "System*"),
    ] {
        let acts = implement_action::actions(&mut p, "sys.cpp", needle, 0);
        let expected_title = format!("Replace 'auto' with '{expected_ty}'");
        let rep = acts
            .iter()
            .find(|a| a["title"] == expected_title)
            .unwrap_or_else(|| panic!("expected {expected_title:?} at {needle:?}, got: {acts:?}"));
        let out = implement_action::edit_result(&p, rep, "sys.cpp");
        assert!(out.contains(expected_ty), "{out}");
        assert!(!out.contains("::app::"), "redundant ::app:: prefix in {out}");
        assert!(!out.contains("::other::"), "leading :: prefix in {out}");
    }
}

#[test]
fn auto_replace_auto_setting_defaults_off_and_triggers_only_on_edited_lines() {
    let (_d, root) = tmp();
    let cpp = format!("{root}/main.cpp");
    let src = "\
int makeVal();
void f() {
    auto existing = makeVal();
    auto a = makeVal()
    auto b = makeVal()
    auto saved = makeVal()
}
";
    std::fs::write(&cpp, src).unwrap();
    std::fs::write(
        format!("{root}/compile_commands.json"),
        json!([{"directory": root, "file": cpp, "arguments": ["clang++", "-c", cpp]}]).to_string(),
    )
    .unwrap();

    let mut srv = Server::new(None);
    let mut out = Vec::new();
    srv.handle(
        json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": path_to_uri(&root),
                "capabilities": {
                    "workspace": {
                        "applyEdit": true,
                        "workspaceEdit": {"documentChanges": true}
                    }
                }
            }
        }),
        &mut out,
    );
    out.clear();

    let uri = path_to_uri(&cpp);
    srv.handle(
        json!({"method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri, "languageId": "cpp", "version": 1, "text": src}}}),
        &mut out,
    );
    out.clear();

    // 1. Setting defaults to OFF: editing line 3 and typing `;` must NOT emit workspace/applyEdit.
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"range": {"start": {"line": 3, "character": 22}, "end": {"line": 3, "character": 22}}, "text": " "}]
        }}),
        &mut out,
    );
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 3},
            "contentChanges": [{"range": {"start": {"line": 3, "character": 23}, "end": {"line": 3, "character": 23}}, "text": ";"}]
        }}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "workspace/applyEdit"),
        "autoReplaceAuto must default to off: {out:?}"
    );
    out.clear();

    // Enable autoReplaceAuto via didChangeConfiguration.
    srv.handle(
        json!({"method": "workspace/didChangeConfiguration", "params": {"settings": {"lightspeed": {"autoReplaceAuto": true}}}}),
        &mut out,
    );
    out.clear();

    // 2. Pressing Enter on an UNTOUCHED line (line 2: `auto existing = makeVal();`) must NOT trigger.
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 4},
            "contentChanges": [{"range": {"start": {"line": 2, "character": 30}, "end": {"line": 2, "character": 30}}, "text": "\n    "}]
        }}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "workspace/applyEdit"),
        "pressing Enter on an untouched line must not trigger: {out:?}"
    );
    out.clear();

    // 3. Editing line 5 (shifted from 4 by the inserted newline above) and typing `;` MUST trigger.
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 5},
            "contentChanges": [{"range": {"start": {"line": 5, "character": 22}, "end": {"line": 5, "character": 22}}, "text": " "}]
        }}),
        &mut out,
    );
    out.clear();
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 6},
            "contentChanges": [{"range": {"start": {"line": 5, "character": 23}, "end": {"line": 5, "character": 23}}, "text": ";"}]
        }}),
        &mut out,
    );
    let apply_semi = out
        .iter()
        .find(|m| m["method"] == "workspace/applyEdit")
        .unwrap_or_else(|| panic!("expected workspace/applyEdit on `;`: {out:?}"));
    let dc = &apply_semi["params"]["edit"]["documentChanges"][0];
    assert_eq!(dc["textDocument"]["version"], 6);
    assert_eq!(dc["edits"][0]["newText"], "int");
    assert_eq!(dc["edits"][0]["range"]["start"]["line"], 5);
    assert_eq!(dc["edits"][0]["range"]["start"]["character"], 4);
    assert_eq!(dc["edits"][0]["range"]["end"]["character"], 8);
    out.clear();

    // 4. Editing line 4 (shifted from 3, now `auto a = makeVal() ;`) and pressing Enter MUST trigger.
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 7},
            "contentChanges": [{"range": {"start": {"line": 4, "character": 24}, "end": {"line": 4, "character": 24}}, "text": "\n    "}]
        }}),
        &mut out,
    );
    let apply_enter = out
        .iter()
        .find(|m| m["method"] == "workspace/applyEdit")
        .unwrap_or_else(|| panic!("expected workspace/applyEdit on Enter: {out:?}"));
    let dc = &apply_enter["params"]["edit"]["documentChanges"][0];
    assert_eq!(dc["textDocument"]["version"], 7);
    assert_eq!(dc["edits"][0]["newText"], "int");
    assert_eq!(dc["edits"][0]["range"]["start"]["line"], 4);
    out.clear();

    // 5. Editing line 7 (`auto saved = makeVal()`), saving, then pressing Enter must NOT trigger.
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 8},
            "contentChanges": [{"range": {"start": {"line": 7, "character": 26}, "end": {"line": 7, "character": 26}}, "text": ";"}]
        }}),
        &mut out,
    );
    srv.handle(
        json!({"method": "textDocument/didSave", "params": {"textDocument": {"uri": uri}}}),
        &mut out,
    );
    out.clear();
    srv.handle(
        json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 9},
            "contentChanges": [{"range": {"start": {"line": 7, "character": 27}, "end": {"line": 7, "character": 27}}, "text": "\n    "}]
        }}),
        &mut out,
    );
    assert!(
        !out.iter().any(|m| m["method"] == "workspace/applyEdit"),
        "pressing Enter after didSave must not trigger: {out:?}"
    );
}

#[test]
fn xmacro_inl_rename_refuses_macro_originated_class_over_rpc() {
    let (_d, root) = tmp();
    let inl = format!("{root}/tpl.h.inl");
    let hdr = format!("{root}/my_types.h");
    let cpp = format!("{root}/main.cpp");
    let inl_src = "class MY_CLASS {\npublic:\n    int len() const;\n};\n";
    let hdr_src = concat!(
        "#pragma once\n",
        "#define MY_CLASS Foo\n",
        "#include \"tpl.h.inl\"\n",
        "#undef MY_CLASS\n",
        "#define MY_CLASS Bar\n",
        "#include \"tpl.h.inl\"\n",
        "#undef MY_CLASS\n",
    );
    let cpp_src = "#include \"my_types.h\"\nint use(Foo& a, Bar& b) { return a.len() + b.len(); }\n";
    std::fs::write(&inl, inl_src).unwrap();
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&cpp, cpp_src).unwrap();
    write_cdb_for(&root, &["main.cpp"]);

    let mut c = Client::new(&root);
    c.open(&cpp, cpp_src);

    // Definition & hover on `Foo` resolve into `tpl.h.inl`.
    let foo_pos = pos_of(cpp_src, "Foo&", 0);
    let def = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&cpp)}, "position": foo_pos}));
    assert!(def["result"][0]["uri"].as_str().unwrap_or("").ends_with("tpl.h.inl"), "{def}");
    let hov = c.request("textDocument/hover", json!({"textDocument": {"uri": path_to_uri(&cpp)}, "position": foo_pos}));
    assert!(hov["result"]["contents"]["value"].as_str().unwrap_or("").contains("tpl.h.inl:1"), "{hov}");

    // prepareRename and rename on `Foo` MUST refuse so `MY_CLASS` in `tpl.h.inl` is never corrupted.
    let prep = c.request("textDocument/prepareRename", json!({"textDocument": {"uri": path_to_uri(&cpp)}, "position": foo_pos}));
    assert!(prep["result"].is_null(), "prepareRename must refuse macro-originated class Foo: {prep}");
    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": path_to_uri(&cpp)}, "position": foo_pos, "newName": "RenamedFoo"}),
    );
    assert!(ren.get("error").is_some(), "rename must refuse macro-originated class Foo: {ren}");
    assert!(ren.get("result").is_none(), "rename must not return workspace edits: {ren}");
}

#[test]
fn typedef_struct_same_name_definition_and_references() {
    let (_d, root) = tmp();
    let hdr = format!("{root}/level.h");
    let src = format!("{root}/entities.c");
    let hdr_src = concat!(
        "typedef struct emp_level_asset_t {\n", // line 0
        "    int count;\n",                     // line 1
        "} emp_level_asset_t;\n",               // line 2
        "\n",                                   // line 3
        "typedef struct {\n",                   // line 4
        "    int y;\n",                         // line 5
        "} emp_anon_t;\n",                      // line 6
    );
    let c_src = concat!(
        "#include \"level.h\"\n",                             // line 0
        "void foo(emp_level_asset_t *level, emp_anon_t *a) {\n", // line 1
        "    emp_level_asset_t local;\n",                     // line 2
        "    local.count = level->count + a->y;\n",           // line 3
        "}\n",                                                // line 4
    );
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&src, c_src).unwrap();
    write_cdb_for(&root, &["entities.c"]);

    let mut c = Client::new(&root);
    c.open(&hdr, hdr_src);
    c.open(&src, c_src);

    let locs = |r: &Value| -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = r["result"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .map(|x| {
                let u = x["uri"].as_str().unwrap_or("");
                let name = u.rsplit('/').next().unwrap_or(u).to_owned();
                let line = x["range"]["start"]["line"].as_u64().unwrap_or(999);
                (name, line)
            })
            .collect();
        out.sort();
        out
    };

    let tag_pos = pos_of(hdr_src, "emp_level_asset_t {", 0);
    let alias_pos = pos_of(hdr_src, "emp_level_asset_t;", 0);
    let use_pos = pos_of(c_src, "emp_level_asset_t *level", 0);

    // Go to definition from `.c` lands on the top `struct` line (0), not the trailing typedef line (2).
    let def_use = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&src)}, "position": use_pos}));
    assert_eq!(locs(&def_use), vec![("level.h".into(), 0)], "definition from use site: {def_use}");

    // Go to definition from the trailing typedef name also jumps to the top `struct` line (0).
    let def_alias = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": alias_pos}));
    assert_eq!(locs(&def_alias), vec![("level.h".into(), 0)], "definition from typedef name: {def_alias}");

    // Find all references from struct tag, typedef name, and `.c` use site must all return the full set.
    let want_all = vec![
        ("entities.c".into(), 1),
        ("entities.c".into(), 2),
        ("level.h".into(), 0),
        ("level.h".into(), 2),
    ];
    for (label, file, pos) in [("tag", &hdr, tag_pos), ("alias", &hdr, alias_pos), ("use", &src, use_pos)] {
        let r = c.request(
            "textDocument/references",
            json!({"textDocument": {"uri": path_to_uri(file)}, "position": pos, "context": {"includeDeclaration": true}}),
        );
        assert_eq!(locs(&r), want_all, "references (includeDeclaration=true) from {label}: {r}");

        let r_no_decl = c.request(
            "textDocument/references",
            json!({"textDocument": {"uri": path_to_uri(file)}, "position": pos, "context": {"includeDeclaration": false}}),
        );
        assert_eq!(
            locs(&r_no_decl),
            vec![("entities.c".into(), 1), ("entities.c".into(), 2)],
            "references (includeDeclaration=false) from {label}: {r_no_decl}"
        );
    }

    // Anonymous `typedef struct { ... } emp_anon_t;` still resolves to its typedef line and finds all refs.
    let anon_use = pos_of(c_src, "emp_anon_t *a", 0);
    let anon_def = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&src)}, "position": anon_use}));
    assert_eq!(locs(&anon_def), vec![("level.h".into(), 6)], "anon typedef definition: {anon_def}");
}

#[test]
fn rename_works_for_out_of_source_build_root_like_vs_sln() {
    let (_d, base) = tmp();
    let build_root = format!("{base}/build");
    let src_dir = format!("{base}/src");
    let inc_dir = format!("{base}/inc");
    std::fs::create_dir_all(&build_root).unwrap();
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&inc_dir).unwrap();

    let hdr = format!("{inc_dir}/app.h");
    let src = format!("{src_dir}/app.c");
    let hdr_src = "void update_player(int dt);\n";
    let c_src = "#include \"app.h\"\nvoid update_player(int dt) { (void)dt; }\nint main(void) { update_player(1); return 0; }\n";
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&src, c_src).unwrap();

    // compile_commands.json lives in `build/` (the LSP rootUri, like a CMake-generated VS `.sln`),
    // while source and header files live in sibling `../src` and `../inc`.
    let cdb = json!([{
        "directory": build_root,
        "file": src,
        "arguments": ["clang", format!("-I{inc_dir}"), "-c", src]
    }]);
    std::fs::write(format!("{build_root}/compile_commands.json"), cdb.to_string()).unwrap();

    let mut c = Client::new(&build_root);
    c.open(&hdr, hdr_src);
    c.open(&src, c_src);

    let pos = pos_of(c_src, "update_player(1)", 0);
    let prep = c.request("textDocument/prepareRename", json!({"textDocument": {"uri": path_to_uri(&src)}, "position": pos}));
    assert!(!prep["result"].is_null(), "prepareRename should succeed for out-of-source VS sln: {prep}");

    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": path_to_uri(&src)}, "position": pos, "newName": "tick_player"}),
    );
    assert!(ren.get("error").is_none(), "rename should succeed for out-of-source VS sln: {ren}");
    let changes = ren["result"]["changes"].as_object().expect("changes map");
    assert_eq!(changes.len(), 2, "expected edits in both app.h and app.c: {ren}");
}

#[test]
fn parallel_batch_rename_burst_updates_all_files_cleanly() {
    let (_d, root) = tmp();
    let hdr = format!("{root}/types.h");
    let hdr_v1 = "typedef unsigned char MyByte;\n";
    std::fs::write(&hdr, hdr_v1).unwrap();

    const N: usize = 48;
    let mut c_names = Vec::with_capacity(N);
    let mut c_paths = Vec::with_capacity(N);
    for i in 0..N {
        let fname = format!("unit_{i:02}.c");
        let fpath = format!("{root}/{fname}");
        let src = format!("#include \"types.h\"\nMyByte fn_{i}(MyByte v) {{ return v; }}\n");
        std::fs::write(&fpath, &src).unwrap();
        c_names.push(fname);
        c_paths.push(fpath);
    }
    let name_refs: Vec<&str> = c_names.iter().map(String::as_str).collect();
    write_cdb_for(&root, &name_refs);

    let mut c = Client::new(&root);
    c.open(&hdr, hdr_v1);
    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": pos_of(hdr_v1, "MyByte", 0), "newName": "U8Val"}),
    );
    assert!(ren.get("error").is_none(), "rename failed: {ren}");
    let changes = ren["result"]["changes"].as_object().expect("changes map");
    assert_eq!(changes.len(), N + 1, "expected edits in header + all {N} TUs");

    // Simulate a multi-file WorkspaceEdit burst: open, change, and save all N+1 files at once.
    let hdr_v2 = "typedef unsigned char U8Val;\n";
    std::fs::write(&hdr, hdr_v2).unwrap();
    c.notify("textDocument/didChange", json!({"textDocument": {"uri": path_to_uri(&hdr), "version": 2}, "contentChanges": [{"text": hdr_v2}]}));
    c.notify("textDocument/didSave", json!({"textDocument": {"uri": path_to_uri(&hdr)}, "text": hdr_v2}));
    for (i, fpath) in c_paths.iter().enumerate() {
        let src_v2 = format!("#include \"types.h\"\nU8Val fn_{i}(U8Val v) {{ return v; }}\n");
        std::fs::write(fpath, &src_v2).unwrap();
        c.open(fpath, &src_v2);
        c.notify("textDocument/didChange", json!({"textDocument": {"uri": path_to_uri(fpath), "version": 2}, "contentChanges": [{"text": src_v2}]}));
        c.notify("textDocument/didSave", json!({"textDocument": {"uri": path_to_uri(fpath)}, "text": src_v2}));
    }

    // Subsequent definition & references queries must see the renamed symbol across all N+1 files.
    let def = c.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": path_to_uri(&c_paths[N - 1])}, "position": {"line": 1, "character": 1}}),
    );
    assert!(def["result"][0]["uri"].as_str().unwrap_or("").ends_with("types.h"), "definition after burst rename: {def}");

    let refs = c.request(
        "textDocument/references",
        json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": pos_of(hdr_v2, "U8Val", 0), "context": {"includeDeclaration": true}}),
    );
    assert_eq!(refs["result"].as_array().map(Vec::len), Some(1 + 2 * N), "expected all {} refs after burst: {refs}", 1 + 2 * N);
}

#[test]
fn global_qualified_ctor_and_class_unscoped_enum_member_rename() {
    let (_d, root) = tmp();
    let hdr = format!("{root}/aabb.h");
    let src = format!("{root}/variant.cpp");
    let hdr_src = concat!(
        "struct AABB {\n",            // line 0
        "    AABB() = default;\n",    // line 1
        "    float x = 0;\n",         // line 2
        "};\n",                       // line 3
        "class Variant {\n",          // line 4
        "public:\n",                  // line 5
        "    enum Type {\n",          // line 6
        "        NIL,\n",             // line 7
        "        AABB,\n",            // line 8
        "    };\n",                   // line 9
        "    Type type = NIL;\n",     // line 10
        "    ::AABB as_aabb() const;\n", // line 11
        "};\n",                       // line 12
    );
    let cpp_src = concat!(
        "#include \"aabb.h\"\n",              // line 0
        "::AABB Variant::as_aabb() const {\n",// line 1
        "    if (type == Variant::AABB) {\n", // line 2
        "        return ::AABB();\n",        // line 3
        "    }\n",                            // line 4
        "    return ::AABB();\n",            // line 5
        "}\n",                                // line 6
    );
    std::fs::write(&hdr, hdr_src).unwrap();
    std::fs::write(&src, cpp_src).unwrap();
    write_cdb_for(&root, &["variant.cpp"]);

    let mut c = Client::new(&root);
    c.open(&hdr, hdr_src);
    c.open(&src, cpp_src);

    // 1. Go to definition on `Variant::AABB` must resolve to `enum Type { AABB }` (line 8), not `struct AABB`.
    let enum_use = pos_of(cpp_src, "Variant::AABB", 0);
    let enum_use = json!({"line": enum_use["line"], "character": enum_use["character"].as_u64().unwrap() + 9});
    let def_enum = c.request("textDocument/definition", json!({"textDocument": {"uri": path_to_uri(&src)}, "position": enum_use}));
    assert_eq!(
        def_enum["result"][0]["range"]["start"]["line"].as_u64(),
        Some(8),
        "Variant::AABB should resolve to Variant::Type::AABB (line 8): {def_enum}"
    );

    // 2. Rename on `struct AABB` must catch BOTH `return ::AABB();` calls AND skip `Variant::AABB` with ZERO uncertain hits.
    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": pos_of(hdr_src, "struct AABB", 0), "newName": "Bounds"}),
    );
    // Use the identifier column (past "struct ").
    let _ = ren;
    let struct_pos = json!({"line": 0, "character": 7});
    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": struct_pos, "newName": "Bounds"}),
    );
    assert!(ren.get("error").is_none(), "rename failed: {ren}");
    let changes = ren["result"]["changes"].as_object().expect("changes");
    let cpp_edits = changes.get(&path_to_uri(&src)).and_then(Value::as_array).expect("variant.cpp edits");
    let cpp_lines: Vec<u64> = cpp_edits.iter().map(|e| e["range"]["start"]["line"].as_u64().unwrap()).collect();
    assert_eq!(cpp_lines, vec![1, 3, 5], "expected edits on lines 1, 3, 5 (NOT Variant::AABB on line 2): {cpp_edits:?}");

    // 3. References with certainOnly=false must NOT include `Variant::AABB` as an uncertain hit either.
    c.notify("workspace/didChangeConfiguration", json!({"settings": {"references": {"certainOnly": false}}}));
    let refs_all = c.request(
        "textDocument/references",
        json!({"textDocument": {"uri": path_to_uri(&hdr)}, "position": struct_pos, "context": {"includeDeclaration": true}}),
    );
    let cpp_ref_lines: Vec<u64> = refs_all["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["uri"].as_str().unwrap_or("").ends_with("variant.cpp"))
        .map(|r| r["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(cpp_ref_lines, vec![1, 3, 5], "Variant::AABB must not leak into uncertain refs: {refs_all}");
}

#[test]
fn code_action_implement_and_override_strict_cursor_gating() {
    let base = "#pragma once\nstruct Base {\n  virtual ~Base() = default;\n  virtual void tick() = 0;\n  virtual void onStart();\n};\n";
    let derived_h = concat!(
        "#pragma once\n",
        "#include \"base.h\"\n",
        "class Derived : public Base {\n",
        "public:\n",
        "  int compute(int x) const;\n",
        "  int m_val;\n",
        "};\n",
    );
    let derived_cpp = "#include \"derived.h\"\n";
    let mut p = Project::new(
        &[("base.h", base), ("derived.h", derived_h), ("derived.cpp", derived_cpp)],
        &["derived.cpp"],
    );

    let titles = |p: &mut Project, needle: &str| -> Vec<String> {
        implement_action::actions(p, "derived.h", needle, 0)
            .into_iter()
            .filter_map(|a| a["title"].as_str().map(String::from))
            .collect()
    };

    // On class name `Derived` -> class-level Implement + Override actions ARE offered.
    let on_class = titles(&mut p, "Derived : public");
    assert!(on_class.iter().any(|t| t.starts_with("Implement 'Derived::compute'")), "{on_class:?}");
    assert!(on_class.iter().any(|t| t.contains("pure virtual")), "{on_class:?}");
    assert!(on_class.iter().any(|t| t.contains("Base::onStart")), "{on_class:?}");

    // On `class` keyword, base class `Base`, `public:`, field `m_val`, or closing `};` -> NOT offered.
    for bad in ["class Derived", "Base {", "public:", "m_val;", "};"] {
        let ts = titles(&mut p, bad);
        assert!(
            !ts.iter().any(|t| t.starts_with("Implement") || t.starts_with("Override")),
            "expected no Implement/Override actions at {bad:?}, got {ts:?}"
        );
    }

    // On member function name `compute` -> Implement member IS offered.
    let on_fn = titles(&mut p, "compute(int");
    assert!(on_fn.iter().any(|t| t == "Implement 'Derived::compute' in derived.cpp"), "{on_fn:?}");

    // On return type `int compute`, parameter `int x`, or `const;` -> NOT offered.
    for bad in ["int compute", "int x)", "const;"] {
        let ts = titles(&mut p, bad);
        assert!(
            !ts.iter().any(|t| t.starts_with("Implement") || t.starts_with("Override")),
            "expected no Implement/Override actions at {bad:?}, got {ts:?}"
        );
    }
}

#[test]
fn move_definition_nested_class_preserves_qualification_and_respects_namespace() {
    // 1. Inline nested class inside namespace, .cpp HAS `namespace ns { ... }`.
    {
        let h = concat!(
            "#pragma once\n",
            "namespace ns {\n",
            "class Outer {\n",
            "public:\n",
            "  class Inner {\n",
            "  public:\n",
            "    int work(int x) {\n",
            "      return x + 1;\n",
            "    }\n",
            "  };\n",
            "};\n",
            "}\n",
        );
        let c = "#include \"foo.h\"\nnamespace ns {\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let acts = implement_action::actions(&mut p, "foo.h", "work(int", 0);
        let act = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Move")).expect("Move action");
        let c2 = implement_action::edit_result(&p, act, "foo.cpp");
        assert!(c2.contains("int Outer::Inner::work(int x)"), "expected Outer::Inner::work without duplicate ns:::\n{c2}");
        assert!(!c2.contains("ns::Outer::Inner::work"), "must not double-add ns:: inside namespace ns:\n{c2}");
    }

    // 2. Inline nested class inside namespace, .cpp does NOT have `namespace ns`.
    {
        let h = concat!(
            "#pragma once\n",
            "namespace ns {\n",
            "class Outer {\n",
            "public:\n",
            "  class Inner {\n",
            "  public:\n",
            "    int work(int x) {\n",
            "      return x + 1;\n",
            "    }\n",
            "  };\n",
            "};\n",
            "}\n",
        );
        let c = "#include \"foo.h\"\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let acts = implement_action::actions(&mut p, "foo.h", "work(int", 0);
        let act = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Move")).expect("Move action");
        let c2 = implement_action::edit_result(&p, act, "foo.cpp");
        assert!(c2.contains("int ns::Outer::Inner::work(int x)"), "expected ns::Outer::Inner::work outside namespace:\n{c2}");
    }

    // 3. Out-of-line nested class definition `class Outer::Inner { ... };` inside namespace, .cpp HAS `namespace ns`.
    {
        let h = concat!(
            "#pragma once\n",
            "namespace ns {\n",
            "class Outer {\n",
            "public:\n",
            "  class Inner;\n",
            "};\n",
            "class Outer::Inner {\n",
            "public:\n",
            "  int compute(int x) {\n",
            "    return x * 2;\n",
            "  }\n",
            "};\n",
            "}\n",
        );
        let c = "#include \"foo.h\"\nnamespace ns {\n}\n";
        let mut p = Project::new(&[("foo.h", h), ("foo.cpp", c)], &["foo.cpp"]);
        let acts = implement_action::actions(&mut p, "foo.h", "compute(int", 0);
        let act = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Move")).expect("Move action");
        let c2 = implement_action::edit_result(&p, act, "foo.cpp");
        assert!(c2.contains("int Outer::Inner::compute(int x)"), "expected Outer::Inner::compute:\n{c2}");
        assert!(!c2.contains("ns::Outer::Inner::compute"), "must not double-add ns:::\n{c2}");
    }

    // 4. Out-of-line nested class definition `class Outer::Inner { ... };` in a separate header from `Outer`.
    {
        let outer_h = "#pragma once\nclass Outer {\npublic:\n  class Inner;\n};\n";
        let inner_h = concat!(
            "#pragma once\n",
            "#include \"outer.h\"\n",
            "class Outer::Inner {\n",
            "public:\n",
            "  int step() {\n",
            "    return 1;\n",
            "  }\n",
            "};\n",
        );
        let inner_cpp = "#include \"inner.h\"\n";
        let mut p = Project::new(&[("outer.h", outer_h), ("inner.h", inner_h), ("inner.cpp", inner_cpp)], &["inner.cpp"]);
        let acts = implement_action::actions(&mut p, "inner.h", "step()", 0);
        let act = acts.iter().find(|a| a["title"].as_str().unwrap().starts_with("Move")).expect("Move action");
        let c2 = implement_action::edit_result(&p, act, "inner.cpp");
        assert!(c2.contains("int Outer::Inner::step()"), "expected Outer::Inner::step:\n{c2}");
    }
}