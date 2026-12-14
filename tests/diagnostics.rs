//! Integration tests for Phase 1 native diagnostics (LSP protocol & `lightspeed check` CLI).

mod common;

use std::process::Command;

use lightspeed::diagnostics::DiagnosticsMode;
use lightspeed::lsp::{Server, path_to_uri};
use serde_json::{Value, json};

fn tmp() -> (tempfile::TempDir, String) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path().to_str().unwrap().replace('\\', "/");
    (d, r)
}

fn diag_notifs(msgs: &[Value]) -> Vec<&Value> {
    msgs.iter().filter(|m| m["method"] == "textDocument/publishDiagnostics").collect()
}

fn init_server(root: &str, cli_mode: Option<DiagnosticsMode>, init_opts: Value) -> (Server, Vec<Value>) {
    let mut server = Server::new(None);
    server.set_diagnostics(cli_mode);
    let mut out = Vec::new();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": path_to_uri(root),
                "capabilities": {},
                "initializationOptions": init_opts,
            }
        }),
        &mut out,
    );
    server.handle(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}), &mut out);
    (server, out)
}

#[test]
fn diagnostics_off_by_default_emits_nothing() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let bad = "struct Foo {\n    int x;\n}\nclass Bar {};\n";
    std::fs::write(&a, bad).unwrap();
    common::write_cdb(&root, true);

    let (mut server, mut out) = init_server(&root, None, json!({}));
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": bad}}
        }),
        &mut out,
    );
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    assert!(diag_notifs(&out).is_empty(), "expected zero publishDiagnostics when off, got: {:?}", diag_notifs(&out));
}

#[test]
fn diagnostics_lifecycle_open_edit_fix_dedup_and_close() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let bad = "struct Foo {\n    int x;\n}\nclass Bar {};\n";
    std::fs::write(&a, bad).unwrap();
    common::write_cdb(&root, true);

    let (mut server, mut out) = init_server(&root, None, json!({"diagnostics": true}));
    out.clear();

    // Open file with missing semicolon -> publishes diagnostic with version 1.
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": bad}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["uri"], path_to_uri(&a));
    assert_eq!(published[0]["params"]["version"], 1);
    let diags = published[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0]["code"], "missing-semicolon");
    assert_eq!(diags[0]["source"], "lightspeed");
    assert_eq!(diags[0]["severity"], 1);

    // Repeating a request with no edits must NOT spam duplicate publishDiagnostics.
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    assert!(diag_notifs(&out).is_empty(), "unexpected duplicate publishDiagnostics: {:?}", diag_notifs(&out));

    // Edit to fix the error (version 2), then trigger index apply via documentSymbol.
    let fixed = "struct Foo {\n    int x;\n};\nclass Bar {};\n";
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": path_to_uri(&a), "version": 2},
                "contentChanges": [{"text": fixed}],
            }
        }),
        &mut out,
    );
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["version"], 2);
    assert!(published[0]["params"]["diagnostics"].as_array().unwrap().is_empty());

    // Closing the document clears diagnostics for its URI.
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["uri"], path_to_uri(&a));
    assert!(published[0]["params"]["diagnostics"].as_array().unwrap().is_empty());
}

#[test]
fn cli_flag_takes_precedence_over_init_options() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let bad = "int x = 1);\n";
    std::fs::write(&a, bad).unwrap();
    common::write_cdb(&root, true);

    // CLI Off overrides initializationOptions true.
    let (mut server, mut out) = init_server(&root, Some(DiagnosticsMode::Off), json!({"diagnostics": true}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": bad}}
        }),
        &mut out,
    );
    assert!(diag_notifs(&out).is_empty());

    // CLI All overrides initializationOptions false.
    let (mut server, mut out) = init_server(&root, Some(DiagnosticsMode::All), json!({"diagnostics": false}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": bad}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0]["params"]["diagnostics"][0]["code"], "bracket-mismatch");
}

#[test]
fn cli_check_subcommand_reports_breakdown_and_latency() {
    let (_d, root) = tmp();
    let clean = format!("{root}/clean.cpp");
    let broken = format!("{root}/broken.cpp");
    std::fs::write(&clean, "struct Ok { int x; };\n").unwrap();
    std::fs::write(&broken, "struct Bad {\n    int x;\n}\nclass After {};\n").unwrap();
    let cdb = format!("{root}/compile_commands.json");
    std::fs::write(
        &cdb,
        serde_json::to_string(&json!([
            {"directory": root, "command": format!("clang++ -c {clean}"), "file": clean},
            {"directory": root, "command": format!("clang++ -c {broken}"), "file": broken},
        ]))
        .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_lightspeed");
    let output = Command::new(bin)
        .args(["check", &cdb, "--mode", "syntax", "--sample", "5", "--jobs", "2"])
        .output()
        .expect("run lightspeed check");
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("checked 2 TUs"), "{stdout}");
    assert!(stdout.contains("1 diagnostics"), "{stdout}");
    assert!(stdout.contains("missing-semicolon: 1"), "{stdout}");
    assert!(stdout.contains("[missing-semicolon]"), "{stdout}");
    assert!(stdout.contains("p50") && stdout.contains("p95") && stdout.contains("p99"), "{stdout}");

    // With --fail-on-error, non-zero diagnostics exits with code 1.
    let output = Command::new(bin)
        .args(["check", &cdb, "--fail-on-error"])
        .output()
        .expect("run lightspeed check --fail-on-error");
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn did_change_configuration_toggles_diagnostics_on_off_on() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    let bad = "struct Foo {\n    int x;\n}\nclass Bar {};\n";
    std::fs::write(&a, bad).unwrap();
    common::write_cdb(&root, true);

    // Start with diagnostics enabled.
    let (mut server, mut out) = init_server(&root, None, json!({"diagnostics": true}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": bad}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["diagnostics"].as_array().unwrap().len(), 1);

    // Toggle Off via workspace/didChangeConfiguration -> clears open document diagnostics.
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeConfiguration",
            "params": {"settings": {"lightspeed": {"diagnostics": "off"}}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["uri"], path_to_uri(&a));
    assert!(published[0]["params"]["diagnostics"].as_array().unwrap().is_empty());

    // Toggle back On -> re-publishes diagnostics for open documents.
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeConfiguration",
            "params": {"settings": {"lightspeed": {"diagnostics": "all"}}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    assert_eq!(published.len(), 1, "{out:?}");
    assert_eq!(published[0]["params"]["uri"], path_to_uri(&a));
    let diags = published[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0]["code"], "missing-semicolon");
}

/// Helper: writes files, generates compile_commands.json, opens `main_file` in LSP with
/// `DiagnosticsMode::All`, and returns `(code, message)` pairs for published diagnostics.
fn open_and_collect_diags(files: &[(&str, &str)], main_file: &str, mode: DiagnosticsMode) -> Vec<(String, String)> {
    let (_d, root) = tmp();
    for (rel, content) in files {
        let p = format!("{root}/{rel}");
        if let Some(parent) = std::path::Path::new(&p).parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
    }
    let cdb: Vec<Value> = files
        .iter()
        .filter(|(rel, _)| rel.ends_with(".cpp") || rel.ends_with(".c"))
        .map(|(rel, _)| json!({"directory": root, "file": rel, "arguments": ["clang++", "-c", rel, "-I", root]}))
        .collect();
    std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();
    let main_path = format!("{root}/{main_file}");
    let main_text = std::fs::read_to_string(&main_path).unwrap();

    let (mut server, mut out) = init_server(&root, Some(mode), json!({}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&main_path), "languageId": "cpp", "version": 1, "text": main_text}}
        }),
        &mut out,
    );
    let published = diag_notifs(&out);
    if published.is_empty() {
        return Vec::new();
    }
    published
        .last()
        .unwrap()["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["code"].as_str().unwrap().to_owned(), d["message"].as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn phase2_unknown_member_positive_cases() {
    let src = r#"
struct Base {
    int base_field;
    void base_fn();
};

class Derived : public Base {
public:
    int own_field;
    void check() {
        int ok1 = this->own_field;
        int ok2 = this->base_field;
        int bad_this = this->no_such_this_member;
        (void)ok1; (void)ok2; (void)bad_this;
    }
};

struct Point {
    int x;
    int y;
};

void test(Point p, Point* ptr, Derived d) {
    int a = p.x;
    int b = p.missing_struct_field;
    int c = ptr->missing_ptr_field;
    int e = d.base_field;
    int f = d.missing_derived_field;
    (void)a; (void)b; (void)c; (void)e; (void)f;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", src)], "a.cpp", DiagnosticsMode::Semantic);
    let codes: Vec<&str> = diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["unknown-member", "unknown-member", "unknown-member", "unknown-member"], "{diags:?}");
    assert!(diags.iter().any(|(_, m)| m.contains("no_such_this_member")), "{diags:?}");
    assert!(diags.iter().any(|(_, m)| m.contains("missing_struct_field")), "{diags:?}");
    assert!(diags.iter().any(|(_, m)| m.contains("missing_ptr_field")), "{diags:?}");
    assert!(diags.iter().any(|(_, m)| m.contains("missing_derived_field")), "{diags:?}");
}

#[test]
fn phase2_unknown_member_negative_guards() {
    let src = r#"
#define ACCESS(o) ((o).nonexistent_in_macro)

struct WithAnonAndEnum {
    union {
        int anon_u;
        struct {
            int nested_anon_s;
        };
    };
    enum {
        UnscopedVal = 42
    };
};

struct HasIfdef {
    int a;
#ifdef SOME_FEATURE
    int conditional_member;
#endif
};

struct HasUnresolvedBase : public UnknownExternalBase {
    int x;
};

template <typename T>
struct Templated {
    T val;
};

struct Complete {
    int ok;
};

Complete pickOverload(int x);
Complete pickOverload(double x);

void test(
    WithAnonAndEnum u,
    HasIfdef h,
    HasUnresolvedBase ub,
    Templated<int> tmpl,
    Complete c
) {
    int a = u.anon_u;
    int b = u.nested_anon_s;
    int e = u.UnscopedVal;
    int f = h.anything_because_ifdef;
    int g = ub.from_unknown_base;
    int t = tmpl.anything_template;
    int m = ACCESS(c);
#if 0
    int dead = c.completely_fake_in_if0;
#endif
    int ov = pickOverload(1).guessed_receiver_member;
    (void)a; (void)b; (void)e; (void)f; (void)g; (void)t; (void)m; (void)ov;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", src)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected zero false positives, got: {diags:?}");
}

#[test]
fn phase2_member_access_op_positive_and_negative() {
    let src = r#"
struct Node {
    int val;
};

struct SmartHandle {
    Node* raw;
    Node* operator->() { return raw; }
};

void test(Node val, Node* ptr, SmartHandle sp) {
    int bad1 = ptr.val;
    int bad2 = val->val;
    int ok_sp = sp->val;
    int bad_sp_member = sp->nope;
    Node arr[4];
    int ok_arr = arr->val;
    (void)bad1; (void)bad2; (void)ok_sp; (void)bad_sp_member; (void)ok_arr;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", src)], "a.cpp", DiagnosticsMode::Semantic);
    let codes: Vec<&str> = diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["member-access-op", "member-access-op", "unknown-member"], "{diags:?}");
    assert!(diags[2].1.contains("nope"), "{diags:?}");
}

#[test]
fn phase2_wrong_arg_count_positive_and_negative() {
    let header = r#"
int add_default(int a, int b = 10);
"#;
    let cpp = r#"
#include "math.h"

int add_default(int a, int b) {
    return a + b;
}

namespace Ns {
    int multi(int a);
    int multi(int a, int b, int c);
}

struct Base {
    void over(int a);
};

struct Derived : public Base {
    void over(int a, int b);
    void exact(int a, int b);
};

void variadic_fn(int a, ...);

template <typename T>
void tmpl_fn(T a);

struct Functor {
    void operator()(int a, int b);
};

namespace AdlNs {
    struct Tag {};
    void adl_fn(Tag t, int extra);
}

void adl_fn(int only_one);

void test(Derived d, AdlNs::Tag tag) {
    // Positive cases:
    d.exact(1);            // too few
    d.exact(1, 2, 3);      // too many
    Ns::multi(1, 2);       // matches neither 1-arg nor 3-arg overload

    // Negative cases (must NOT fire):
    int ok_def = add_default(5);
    int ok_def2 = add_default(5, 6);
    variadic_fn(1, 2, 3, 4);
    tmpl_fn(1);
    d.over(1);             // base-class overload (must not apply name hiding)
    d.over(1, 2);
    auto lam = [](int a) { return a; };
    lam(1, 2);             // local lambda variable -> skipped
    Functor fn;
    fn(1);                 // local functor variable -> skipped
    adl_fn(tag, 42);       // ADL-eligible unqualified call -> skipped
    (void)ok_def; (void)ok_def2;
}
"#;
    let diags = open_and_collect_diags(&[("math.h", header), ("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    let codes: Vec<&str> = diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["wrong-arg-count", "wrong-arg-count", "wrong-arg-count"], "{diags:?}");
    assert!(diags[0].1.contains("exact"), "{diags:?}");
    assert!(diags[1].1.contains("exact"), "{diags:?}");
    assert!(diags[2].1.contains("multi"), "{diags:?}");
}

#[test]
fn cli_check_semantic_and_all_modes() {
    let (_d, root) = tmp();
    let a = format!("{root}/a.cpp");
    std::fs::write(
        &a,
        r#"
struct S {
    int x;
    void f(int a, int b);
};
void run(S s, S* p) {
    int u = s.missing;
    int m = p.x;
    s.f(1);
    (void)u; (void)m;
}
"#,
    )
    .unwrap();
    let cdb = format!("{root}/compile_commands.json");
    std::fs::write(
        &cdb,
        serde_json::to_string(&json!([
            {"directory": root, "command": format!("clang++ -c {a}"), "file": a},
        ]))
        .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_lightspeed");

    // --mode syntax should emit 0 diagnostics on this syntactically valid file.
    let syntax_out = Command::new(bin)
        .args(["check", &cdb, "--mode", "syntax", "--jobs", "2"])
        .output()
        .expect("run lightspeed check --mode syntax");
    assert!(syntax_out.status.success());
    let syntax_stdout = String::from_utf8_lossy(&syntax_out.stdout);
    assert!(syntax_stdout.contains("0 diagnostics"), "{syntax_stdout}");

    // --mode semantic should report all 3 Phase 2 diagnostics.
    let sem_out = Command::new(bin)
        .args(["check", &cdb, "--mode", "semantic", "--jobs", "2"])
        .output()
        .expect("run lightspeed check --mode semantic");
    assert!(sem_out.status.success(), "stderr: {}", String::from_utf8_lossy(&sem_out.stderr));
    let sem_stdout = String::from_utf8_lossy(&sem_out.stdout);
    assert!(sem_stdout.contains("3 diagnostics"), "{sem_stdout}");
    assert!(sem_stdout.contains("unknown-member: 1"), "{sem_stdout}");
    assert!(sem_stdout.contains("member-access-op: 1"), "{sem_stdout}");
    assert!(sem_stdout.contains("wrong-arg-count: 1"), "{sem_stdout}");
}

#[test]
fn semantic_block_scope_and_lambda_shadowing() {
    let cpp = r#"
struct A { int a; };
struct B { int b; };

void block_shadow(B v) {
    { A v; (void)v.a; }
    int x = v.b;
    (void)x;
}

void lambda_shadow(B v) {
    auto fn = [](A* v) { return v->a; };
    int x = v.b;
    (void)fn;
    (void)x;
}

void if_and_for_shadow(B v) {
    if (A* v = 0) {
        (void)v->a;
    }
    for (int i = 0; i < 1; ++i) {
        A v;
        (void)v.a;
    }
    int x = v.b;
    (void)x;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for block/lambda/if/for shadowing, got: {diags:?}");
}

#[test]
fn semantic_inactive_if_else_declaration_does_not_leak() {
    let cpp = r#"
struct Posix { int fd; };
struct Win { int handle; };

void use_handle() {
#if 1
    Posix* h = 0;
#else
    Win* h = 0;
#endif
    int y = h->fd;
    (void)y;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics when inactive #else declares different type, got: {diags:?}");
}

#[test]
fn semantic_wrong_arg_count_skips_inactive_if_comma() {
    let cpp = r#"
struct Logger {
    void logit(int code);
};

void run(Logger& l) {
    l.logit(1
#if 0
            , 2
#endif
    );
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for comma inside inactive #if 0, got: {diags:?}");
}

#[test]
fn semantic_template_param_shadowing_class_name() {
    let cpp = r#"
struct Node { int val; };

template <class Node>
int count(Node* n) {
    return n->next_count;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics when template param shadows class name, got: {diags:?}");
}

#[test]
fn semantic_include_inside_class_body_marks_record_incomplete() {
    let fields = "int alpha;\n";
    let cpp = r#"
struct S {
#include "fields.inl"
};

int use(S s) {
    return s.alpha;
}
"#;
    let diags = open_and_collect_diags(&[("fields.inl", fields), ("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics when struct body contains #include, got: {diags:?}");
}

#[test]
fn semantic_unrelated_tu_record_definition_ignored() {
    let a_cpp = "struct Config { int x; };\n";
    let b_h = "struct Config { int y; };\n";
    let b_cpp = r#"
#include "b.h"

int read_cfg(const Config& c) {
    return c.y;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", a_cpp), ("b.h", b_h), ("b.cpp", b_cpp)], "b.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics in b.cpp when unrelated a.cpp also defines Config, got: {diags:?}");
}

#[test]
fn semantic_local_struct_in_function_body_shadows_unrelated_tu() {
    let a_cpp = "struct LocalCtx { int other; };\n";
    let b_cpp = r#"
int compute() {
    struct LocalCtx { int a; };
    LocalCtx ctx{1};
    return ctx.a;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", a_cpp), ("b.cpp", b_cpp)], "b.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for function-local struct LocalCtx, got: {diags:?}");
}

#[test]
fn semantic_wrong_arg_count_less_than_in_lambda_body() {
    let cpp = r#"
struct Runner {
    template <class F>
    void unused(F);
    void run(void (*cb)(int), int limit);
};

void go(Runner& r) {
    r.run([](int n) { for (int i = 0; i < n; i++) {} }, 42);
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for '<' inside lambda body in call args, got: {diags:?}");
}

#[test]
fn semantic_wrong_arg_count_comparison_operators_across_comma() {
    let cpp = r#"
void check(bool lhs, bool rhs);

void test_cmp(int a, int b, int c, int d) {
    check(a < b, c > d);
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for comparison operators 'a < b, c > d', got: {diags:?}");
}

#[test]
fn semantic_decltype_member_declaration() {
    let cpp = r#"
void helper();

struct S {
    decltype(&helper) fn = nullptr;
};

void use(S* s) {
    s->fn();
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(diags.is_empty(), "expected 0 diagnostics for decltype(&helper) member declaration, got: {diags:?}");
}

#[test]
fn semantic_local_struct_in_outer_fn_used_in_lambda_param() {
    let hdr = "struct Info { int other; };\n";
    let cpp = r#"
#include "info.h"

void run() {
    struct Info { int x; };
    auto cb = [](Info& f) {
        return f.x;
    };
    Info local{1};
    int v = cb(local);
    (void)v;
}
"#;
    let diags = open_and_collect_diags(&[("info.h", hdr), ("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics for local struct Info used in lambda param, got: {diags:?}");
}

#[test]
fn phase3_tier4a_qualified_unresolved_ident_positive_and_negative() {
    let cpp = r#"
namespace Ns {
    int known_ns_fn();
}

struct Base {
    static int base_static;
    enum { BaseEnumVal = 7 };
};

struct Cls : public Base {
    static int valid_static;
    struct Nested { int n; };
};

struct IncompleteIfdef {
    int a;
#ifdef EXTRA
    static int b;
#endif
};

struct ForwardOnly;

void test() {
    // Positive:
    int bad = Cls::nonexistent;

    // Negative:
    int ok1 = Cls::valid_static;
    int ok2 = Cls::base_static;
    int ok3 = Cls::BaseEnumVal;
    Cls::Nested ok4{1};
    int ok5 = Ns::anything_in_open_namespace;
    int ok6 = IncompleteIfdef::anything_incomplete;
    int ok7 = ForwardOnly::anything_fwd;
    (void)bad; (void)ok1; (void)ok2; (void)ok3; (void)ok4; (void)ok5; (void)ok6; (void)ok7;
}
"#;
    // Must NOT fire in Semantic mode.
    let sem_diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(sem_diags.is_empty(), "Tier 4a must not fire in Semantic mode, got: {sem_diags:?}");

    // Must fire ONLY on `Cls::nonexistent` in All mode.
    let all_diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    let codes: Vec<&str> = all_diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["unresolved-ident"], "{all_diags:?}");
    assert!(all_diags[0].1.contains("nonexistent"), "{all_diags:?}");
}

#[test]
fn phase3_tier4b_unqualified_unresolved_ident_positive_and_negative() {
    let other_h = "int workspace_symbol_from_header();\n";
    let cpp = r#"
#include "other.h"

struct Pair {
    int first;
    int second;
};

int test(int param_val, Pair p) {
    // Positive:
    int bad = totally_unknown_typo_xyz;

    // Negative guards:
    int ok_local = param_val;
    int ok_ws = workspace_symbol_from_header();
    int ok_builtin = __builtin_expect(ok_local, 1);
    int ok_reserved = _UPPER_RESERVED;
    size_t sz = 0;
    (void)sz;
    auto [a, b] = p;
    auto lam = [v = 1](int lp) { return v + lp; };
    int ok_lam = lam(a + b);
    const char* udl = "hi"_s;
    (void)udl;
    if (ok_builtin > 0) {
        goto done;
    }
done:
    return bad + ok_ws + ok_reserved + ok_lam;
}
"#;
    // Must NOT fire in Semantic mode.
    let sem_diags = open_and_collect_diags(&[("other.h", other_h), ("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(sem_diags.is_empty(), "Tier 4b must not fire in Semantic mode, got: {sem_diags:?}");

    // Must fire ONLY on `totally_unknown_typo_xyz` in All mode.
    let all_diags = open_and_collect_diags(&[("other.h", other_h), ("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    let codes: Vec<&str> = all_diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["unresolved-ident"], "{all_diags:?}");
    assert!(all_diags[0].1.contains("totally_unknown_typo_xyz"), "{all_diags:?}");
}

#[test]
fn phase3_tier5_return_mismatch_positive_and_negative() {
    let cpp = r#"
void void_fn();

typedef void VoidT;

struct Widget {
    int id;
};

// Positive cases:
int bad_bare_int() {
    return;
}

Widget bad_bare_record() {
    return;
}

void* bad_bare_void_ptr() {
    return;
}

void bad_void_returns_num() {
    return 42;
}

void bad_void_returns_bool() {
    return true;
}

void bad_void_returns_null() {
    return nullptr;
}

// Negative cases (must NOT fire):
void ok_void_returns_void_call() {
    return void_fn();
}

void ok_lambda_inside_void() {
    auto fn = []() { return 1; };
    struct Local {
        int helper() { return 2; }
    };
    Local l;
    (void)fn;
    (void)l;
    return;
}

int ok_lambda_inside_int() {
    auto fn = []() { return; };
    (void)fn;
    return 0;
}

auto ok_auto_return() {
    return;
}

VoidT ok_typedef_void() {
    return;
}
"#;
    // Must NOT fire in Semantic mode.
    let sem_diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Semantic);
    assert!(sem_diags.is_empty(), "Tier 5 must not fire in Semantic mode, got: {sem_diags:?}");

    // Must fire on all 6 positive cases and 0 negative cases in All mode.
    let all_diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    let codes: Vec<&str> = all_diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(
        codes,
        vec![
            "return-mismatch",
            "return-mismatch",
            "return-mismatch",
            "return-mismatch",
            "return-mismatch",
            "return-mismatch",
        ],
        "{all_diags:?}"
    );
}

#[test]
fn end_to_end_mutation_recall_all_phases() {
    let (_d, root) = tmp();
    let hdr = format!("{root}/api.h");
    std::fs::write(
        &hdr,
        r#"
struct Api {
    int count;
    static int version;
    void notify(int a, int b);
};
"#,
    )
    .unwrap();

    // Clean baseline TU + mutated TUs covering Phase 1, Phase 2, and Phase 3.
    let clean = format!("{root}/clean.cpp");
    std::fs::write(
        &clean,
        r#"
#include "api.h"
int ok_fn(Api a, Api* p) {
    a.notify(1, 2);
    return a.count + p->count + Api::version;
}
"#,
    )
    .unwrap();

    let mut_p1 = format!("{root}/mut_p1.cpp");
    std::fs::write(&mut_p1, "struct MissingSemi { int x; }\nclass Next {};\n").unwrap();

    let mut_p2 = format!("{root}/mut_p2.cpp");
    std::fs::write(
        &mut_p2,
        r#"
#include "api.h"
void p2(Api a, Api* p) {
    int u = a.no_such_field;
    int m = p.count;
    a.notify(1);
    (void)u; (void)m;
}
"#,
    )
    .unwrap();

    let mut_p3 = format!("{root}/mut_p3.cpp");
    std::fs::write(
        &mut_p3,
        r#"
#include "api.h"
int p3_ret() {
    int q = Api::missing_static;
    int u = completely_invented_name_999;
    (void)q; (void)u;
    return;
}
void p3_void() {
    return 123;
}
"#,
    )
    .unwrap();

    let cdb = format!("{root}/compile_commands.json");
    let entries: Vec<Value> = [&clean, &mut_p1, &mut_p2, &mut_p3]
        .iter()
        .map(|f| json!({"directory": root, "command": format!("clang++ -c {f} -I {root}"), "file": f}))
        .collect();
    std::fs::write(&cdb, serde_json::to_string(&entries).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_lightspeed");
    let output = Command::new(bin)
        .args(["check", &cdb, "--mode", "all", "--jobs", "2"])
        .output()
        .expect("run lightspeed check --mode all");
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("checked 4 TUs"), "{stdout}");
    assert!(stdout.contains("missing-semicolon: 1"), "{stdout}");
    assert!(stdout.contains("unknown-member: 1"), "{stdout}");
    assert!(stdout.contains("member-access-op: 1"), "{stdout}");
    assert!(stdout.contains("wrong-arg-count: 1"), "{stdout}");
    assert!(stdout.contains("unresolved-ident: 2"), "{stdout}");
    assert!(stdout.contains("return-mismatch: 2"), "{stdout}");
    assert!(stdout.contains("8 diagnostics"), "{stdout}");
}

#[test]
fn tier4b_local_struct_method_params_no_false_positive() {
    let cpp = r#"
int f() {
    struct L {
        int g(int pp) { return pp * 2; }
    };
    L l;
    return l.g(3);
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4b_inline_record_and_aligned_var_decls_no_false_positive() {
    let cpp = r#"
int f() {
    struct S { int a; } s = {1};
    static const struct { int v; } tbl[] = {{1}};
    alignas(16) char buf[16];
    buf[0] = 0;
    return s.a + tbl[0].v + buf[0];
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4b_macro_declared_vars_no_false_positive() {
    let cpp = r#"
#define DECLARE_VAR(T, n) T n
#define MY_FOREACH(decl, arr) for (decl : arr)

int f() {
    DECLARE_VAR(int, foo);
    foo = 1;
    int arr[2] = {1, 2};
    MY_FOREACH(int el, arr) {
        (void)el;
    }
    return foo;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier5_lambda_throw_and_attribute_specifiers_no_false_positive() {
    let cpp = r#"
void v1() {
    [](int x) throw() { return 1; }(0);
}

void v2() {
    auto f = []() __attribute__((noinline)) { return 1; };
    (void)f;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4a_local_using_typedef_enum_hides_global_record() {
    let cpp = r#"
struct Cls { int y; };
struct Other { static int k; };

int f_using() {
    using Cls = Other;
    return Cls::k;
}

int f_typedef() {
    typedef Other Cls;
    return Cls::k;
}

int f_enum() {
    enum Cls { A, B };
    return Cls::A;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4a_inherited_nested_type_preferred_over_global() {
    let cpp = r#"
struct Base {
    struct Inner { static int q; };
};
struct Inner { static int z; };
struct Derived : Base {
    void f() {
        Inner::q = 1;
    }
};
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier3_and_tier4a_reopened_namespace_memoized() {
    let cpp = r#"
namespace ns { int add(int a, int b); }
namespace ns { int sub(int a, int b); }
namespace ns { int mul(int a, int b); }

int f() {
    int a = ns::add(1, 2);
    int b = ns::sub(3, 4);
    int c = ns::mul(5);
    return a + b + c;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    let codes: Vec<&str> = diags.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(codes, vec!["wrong-arg-count"], "{diags:?}");
}

#[test]
fn tier4b_system_header_include_gates_unqualified_unresolved_ident() {
    let (_d, root) = tmp();
    let sys_dir = format!("{root}/sysinc");
    std::fs::create_dir_all(&sys_dir).unwrap();
    // Conditional symbol that is only visible when the TU defines `_SYS_ACTIVE` before `#include`,
    // modeling system SDK headers whose symbols may not be indexed into `SymbolDb`.
    std::fs::write(
        format!("{sys_dir}/fake_sys.h"),
        "#ifdef _SYS_ACTIVE\nint sys_api_call(int x);\n#endif\n",
    )
    .unwrap();
    let cpp = r#"
#define _SYS_ACTIVE 1
#include <fake_sys.h>

int helper(int a, int b);

int f() {
    return sys_api_call(42);
}
"#;
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, cpp).unwrap();
    let cdb = json!([{
        "directory": root,
        "file": "a.cpp",
        "arguments": ["clang++", "-c", "a.cpp", "-I", root, "-isystem", sys_dir]
    }]);
    std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();

    let (mut server, mut out) = init_server(&root, Some(DiagnosticsMode::All), json!({}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": cpp}}
        }),
        &mut out,
    );
    let diags: Vec<Value> = diag_notifs(&out)
        .into_iter()
        .flat_map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
        .collect();
    assert!(diags.is_empty(), "expected 0 diagnostics when TU includes a -isystem header, got: {diags:?}");

    // Ensure other tiers (e.g. Tier 3 wrong-arg-count) still fire when a -isystem header is included.
    let cpp_bad_call = r#"
#define _SYS_ACTIVE 1
#include <fake_sys.h>

struct S { int m(int a, int b); };

int f(S s) {
    return sys_api_call(42) + s.m(1);
}
"#;
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": path_to_uri(&a), "version": 2},
                "contentChanges": [{"text": cpp_bad_call}]
            }
        }),
        &mut out,
    );
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    let codes: Vec<String> = diag_notifs(&out)
        .into_iter()
        .flat_map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(codes, vec!["wrong-arg-count"], "expected Tier 3 to still fire, got: {codes:?}");

    // Real typo in the same file with a -isystem header MUST still fire `unresolved-ident` on `las`
    // while `sys_api_call(42)` stays suppressed via `fake_sys.h`'s `FileInfo::idents`.
    let cpp_typo = r#"
#define _SYS_ACTIVE 1
#include <fake_sys.h>

int f() {
    las.xaa;
    return sys_api_call(42);
}
"#;
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": path_to_uri(&a), "version": 3},
                "contentChanges": [{"text": cpp_typo}]
            }
        }),
        &mut out,
    );
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/documentSymbol",
            "params": {"textDocument": {"uri": path_to_uri(&a)}}
        }),
        &mut out,
    );
    let typo_diags: Vec<(String, String)> = diag_notifs(&out)
        .into_iter()
        .flat_map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
        .map(|d| (d["code"].as_str().unwrap().to_owned(), d["message"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(
        typo_diags,
        vec![("unresolved-ident".to_owned(), "use of undeclared identifier 'las'".to_owned())],
        "expected unresolved-ident on 'las' with -isystem header, got: {typo_diags:?}"
    );
}

#[test]
fn tier4b_conditional_sub_header_lazily_indexed_for_entered_idents() {
    let (_d, root) = tmp();
    let sys_dir = format!("{root}/sysinc");
    std::fs::create_dir_all(&sys_dir).unwrap();
    // Sub-header only entered when TU defines `_ENABLE_SUB` before including `parent.h`.
    std::fs::write(format!("{sys_dir}/sub_sys.h"), "int deep_sys_symbol(int v);\n").unwrap();
    std::fs::write(
        format!("{sys_dir}/parent.h"),
        "#ifdef _ENABLE_SUB\n#include <sub_sys.h>\n#endif\n",
    )
    .unwrap();
    let cpp = r#"
#define _ENABLE_SUB 1
#include <parent.h>

int f() {
    int ok = deep_sys_symbol(1);
    bad_typo.x = 2;
    return ok;
}
"#;
    let a = format!("{root}/a.cpp");
    std::fs::write(&a, cpp).unwrap();
    let cdb = json!([{
        "directory": root,
        "file": "a.cpp",
        "arguments": ["clang++", "-c", "a.cpp", "-I", root, "-isystem", sys_dir]
    }]);
    std::fs::write(format!("{root}/compile_commands.json"), serde_json::to_string(&cdb).unwrap()).unwrap();

    let (mut server, mut out) = init_server(&root, Some(DiagnosticsMode::All), json!({}));
    out.clear();
    server.handle(
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": path_to_uri(&a), "languageId": "cpp", "version": 1, "text": cpp}}
        }),
        &mut out,
    );
    let diags: Vec<(String, String)> = diag_notifs(&out)
        .into_iter()
        .flat_map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
        .map(|d| (d["code"].as_str().unwrap().to_owned(), d["message"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(
        diags,
        vec![("unresolved-ident".to_owned(), "use of undeclared identifier 'bad_typo'".to_owned())],
        "expected deep_sys_symbol suppressed and bad_typo reported, got: {diags:?}"
    );
}

#[test]
fn missing_stmt_semicolon_and_unresolved_ident_both_fire() {
    let cpp = r#"
int f() {
    las.xaa

    return 0;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(
        diags.iter().any(|(c, m)| c == "unresolved-ident" && m.contains("'las'")),
        "expected unresolved-ident on 'las', got: {diags:?}"
    );
    assert!(
        diags.iter().any(|(c, m)| c == "missing-semicolon" && m == "expected ';' after statement"),
        "expected missing-semicolon after statement, got: {diags:?}"
    );
    assert_eq!(diags.len(), 2, "expected exactly 2 diagnostics, got: {diags:?}");
}

#[test]
fn missing_stmt_semicolon_guards_no_false_positives() {
    let cpp = r#"
#define EXPANDED_STMT(x) do { (void)(x); } while (0)
#define MACRO_EXPR(x) ((x) + 1)

int f(int c) {
    if (c)
        return 1;
    else
        return 2;
}

int g(int n) {
    for (int i = 0; i < n; ++i)
        if (i == 3)
            return i;
    if constexpr (sizeof(int) >= 4)
        return 4;
    return 0;
}

int h(int c) {
    if (c) {
        [[likely]]
        return 1;
    }
    EXPANDED_STMT(c)
    return 0;
}

int j(int x) {
    (void)MACRO_EXPR(x)
    return 0;
}

int k(int c) {
#pragma warning(push)
    return c;
}

int l() {
    auto fn = []() throw()
    {
        return 1;
    };
    return fn();
}

int m(int c) {
    do
        return c;
    while (0);
}

int n(int c) {
label:
    return c;
}

int p_asm(int x) {
    __asm mov eax, fs:[0x30]
    return x;
}

int q_asm(int x) {
    __asm mov eax, x ; inline asm comment
    return x;
}

int p(int x) {
    __asm mov eax, x
    return x;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Syntax);
    assert!(diags.is_empty(), "expected 0 missing-semicolon FPs, got: {diags:?}");
}

#[test]
fn missing_stmt_semicolon_unexpanded_all_caps_macro_guard() {
    let cpp = r#"
int f(int x) {
    MY_UNEXPANDED_MACRO(x)
    return x;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::Syntax);
    assert!(diags.is_empty(), "expected 0 diagnostics for unexpanded ALL_CAPS call, got: {diags:?}");
}

#[test]
fn tier4b_macro_call_prefix_var_decl_no_false_positive() {
    let cpp = r#"
#define MY_ALIGN(n) alignas(n)
#define BARE_ALIGN alignas(16)
#define MY_INT int

int f() {
    MY_ALIGN(16) int buf[16];
    buf[0] = 1;
    BARE_ALIGN int buf2[4];
    buf2[0] = 2;
    MY_INT x = 3;
    return buf[0] + buf2[0] + x;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4b_function_pointer_typedefs_no_false_positive() {
    let cpp = r#"
#define CALLCONV __stdcall
#define EMPTY_CC

typedef int (*MyFn)(int);
typedef int (CALLCONV *MyFn2)(int);
typedef int (EMPTY_CC *MyFn3)(int);

int f(MyFn a, MyFn2 b, MyFn3 c) {
    MyFn p1 = a;
    MyFn2 p2 = b;
    MyFn3 p3 = c;
    return (p1 ? p1(1) : 0) + (p2 ? p2(2) : 0) + (p3 ? p3(3) : 0);
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:?}");
}

#[test]
fn tier4a_generated_body_macro_marks_record_incomplete() {
    let cpp = r#"
#define BODY_JOIN2(a, b) a##_##b
#define BODY_JOIN(a, b) BODY_JOIN2(a, b)
#define GENERATED_BODY() BODY_JOIN(FILE_10, GENERATED_BODY)

struct ReflectedData {
    GENERATED_BODY()
    int value = 0;
};

int use() {
    (void)ReflectedData::StaticStruct();
    return 0;
}
"#;
    let diags = open_and_collect_diags(&[("a.cpp", cpp)], "a.cpp", DiagnosticsMode::All);
    assert!(diags.is_empty(), "expected 0 diagnostics for GENERATED_BODY record, got: {diags:?}");
}

#[test]
fn wrapper_header_with_else_not_skipped_as_guard() {
    // Wrapper headers like Clang's `yvals_core.h` use `#ifndef _MSC_VER ... #else ... #endif`.
    // `detect_guard` must NOT treat `_MSC_VER` as an include guard, otherwise the `#else` branch
    // is skipped whenever `_MSC_VER` is defined.
    let wrapper = r#"
#ifndef MY_PLATFORM_MACRO
#include "fallback.h"
#else
#ifndef __WRAPPER_INNER_GUARD
#define __WRAPPER_INNER_GUARD
#include "real_defs.h"
#endif
#endif
"#;
    let real_defs = r#"
#pragma once
int real_platform_helper(int x);
"#;
    let cpp = r#"
#define MY_PLATFORM_MACRO 1
#include "wrapper.h"
int use() {
    return real_platform_helper(42);
}
"#;
    let diags = open_and_collect_diags(
        &[("wrapper.h", wrapper), ("real_defs.h", real_defs), ("a.cpp", cpp)],
        "a.cpp",
        DiagnosticsMode::All,
    );
    assert!(diags.is_empty(), "expected 0 diagnostics when #else branch enters real_defs.h, got: {diags:?}");
}




