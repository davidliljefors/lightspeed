//! `using namespace` directives, using-declarations and namespace aliases.
//!
//! They make names visible without a qualifier (or give a qualifier another
//! spelling), so lookups need them from the file itself and from everything it
//! includes. [`scan`] extracts them from a token stream in one linear pass;
//! the index stores each file's namespace-level ones and unions them over the
//! include closure on demand.

use crate::lexer::{Keyword, Token, TokenKind};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScopeDecls {
    /// Every identifier named by a using-directive or using-declaration:
    /// `using namespace a::b;` contributes `a` and `b`.
    pub names: Vec<String>,
    /// `namespace alias = a::b;` as `("alias", "a::b")`.
    pub aliases: Vec<(String, String)>,
}

impl ScopeDecls {
    pub fn heap_bytes(&self) -> usize {
        self.names.iter().map(|s| s.capacity() + 24).sum::<usize>() + self.aliases.iter().map(|(a, b)| a.capacity() + b.capacity() + 48).sum::<usize>()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.aliases.is_empty()
    }

    pub fn names_contain(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }

    /// What the namespace alias `alias` stands for.
    pub fn alias(&self, alias: &str) -> Option<&str> {
        self.aliases.iter().find(|(a, _)| a == alias).map(|(_, t)| t.as_str())
    }

    pub fn merge(&mut self, other: &ScopeDecls) {
        self.names.extend_from_slice(&other.names);
        self.aliases.extend_from_slice(&other.aliases);
    }

    pub fn normalize(&mut self) {
        self.names.sort_unstable();
        self.names.dedup();
        self.aliases.sort_unstable();
        self.aliases.dedup();
    }
}

/// Whether the `{` at `toks[i]` opens a namespace (or `extern "C"`) block.
fn opens_namespace(toks: &[Token], i: usize) -> bool {
    let mut k = i;
    while k > 0 && matches!(toks[k - 1].kind, TokenKind::Ident | TokenKind::ColonColon) {
        k -= 1;
    }
    if k > 0 && toks[k - 1].is_keyword(Keyword::Namespace) {
        return true;
    }
    i >= 2 && toks[i - 1].kind == TokenKind::String && toks[i - 2].is_keyword(Keyword::Extern)
}

/// Incremental scanner for `using` directives/declarations and namespace aliases.
///
/// Advances monotonically through a token stream in O(Δtokens) instead of
/// rescanning from token 0 on every lookup.
#[derive(Debug, Clone)]
pub struct ScopeDeclCursor {
    pos: usize,
    /// Smallest `at` for which the last executed step ran; any `target >= min_at`
    /// can reuse the cursor state without resetting.
    min_at: usize,
    exported: bool,
    names: Vec<(usize, String)>,
    aliases: Vec<(usize, String, String)>,
    blocks: Vec<bool>,
    ns_only: bool,
}

impl ScopeDeclCursor {
    pub fn new(exported: bool) -> Self {
        Self {
            pos: 0,
            min_at: 0,
            exported,
            names: Vec::new(),
            aliases: Vec::new(),
            blocks: Vec::new(),
            ns_only: true,
        }
    }

    pub fn reset(&mut self, exported: bool) {
        self.pos = 0;
        self.min_at = 0;
        self.exported = exported;
        self.names.clear();
        self.aliases.clear();
        self.blocks.clear();
        self.ns_only = true;
    }

    pub fn can_advance_to(&self, target: usize, exported: bool) -> bool {
        self.exported == exported && target >= self.min_at
    }

    pub fn advance_to(&mut self, toks: &[Token], text: &str, at: usize) {
        let end = at.min(toks.len());
        while self.pos < end {
            let i = self.pos;
            let t = &toks[i];
            let mut next_i = i;
            match t.kind {
                TokenKind::LBrace => {
                    self.blocks.push(opens_namespace(toks, i));
                    self.ns_only &= self.blocks[self.blocks.len() - 1];
                }
                TokenKind::RBrace => {
                    self.blocks.pop();
                    self.ns_only = self.blocks.iter().all(|&b| b);
                    if !self.exported {
                        let depth = self.blocks.len();
                        self.names.retain(|(d, _)| *d <= depth);
                        self.aliases.retain(|(d, ..)| *d <= depth);
                    }
                }
                _ if t.is_keyword(Keyword::Using) => {
                    let mut j = i + 1;
                    let mut idents: Vec<&str> = Vec::new();
                    let mut closed = false;
                    while let Some(u) = toks.get(j) {
                        match u.kind {
                            TokenKind::Semi => {
                                closed = true;
                                break;
                            }
                            TokenKind::Eq | TokenKind::LBrace | TokenKind::RBrace => break,
                            TokenKind::Ident => idents.push(u.text(text)),
                            _ => {}
                        }
                        j += 1;
                    }
                    if closed && (!self.exported || self.ns_only) {
                        let depth = self.blocks.len();
                        self.names.extend(idents.into_iter().map(|n| (depth, n.to_owned())));
                    }
                    next_i = j;
                }
                _ if t.is_keyword(Keyword::Namespace)
                    && toks.get(i + 1).is_some_and(|n| n.kind == TokenKind::Ident)
                    && toks.get(i + 2).is_some_and(|n| n.kind == TokenKind::Eq) =>
                {
                    let mut target = String::new();
                    let mut j = i + 3;
                    while let Some(u) = toks.get(j) {
                        match u.kind {
                            TokenKind::Semi => break,
                            TokenKind::Ident => {
                                if !target.is_empty() {
                                    target.push_str("::");
                                }
                                target.push_str(u.text(text));
                            }
                            TokenKind::LBrace | TokenKind::RBrace => {
                                target.clear();
                                break;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    if !target.is_empty() && (!self.exported || self.ns_only) {
                        self.aliases.push((self.blocks.len(), toks[i + 1].text(text).to_owned(), target));
                    }
                    next_i = j;
                }
                _ => {}
            }
            self.min_at = i + 1;
            self.pos = next_i + 1;
        }
    }

    pub fn snapshot(&self) -> ScopeDecls {
        ScopeDecls {
            names: self.names.iter().map(|(_, n)| n.clone()).collect(),
            aliases: self.aliases.iter().map(|(_, a, t)| (a.clone(), t.clone())).collect(),
        }
    }

    pub fn into_decls(self) -> ScopeDecls {
        ScopeDecls {
            names: self.names.into_iter().map(|(_, n)| n).collect(),
            aliases: self.aliases.into_iter().map(|(_, a, t)| (a, t)).collect(),
        }
    }
}

/// Declarations among `toks[..at]`.
///
/// With `exported` only those outside any class or function body are kept and
/// all of them stay valid to the end (what an includer sees). Otherwise every
/// one still in scope at `at` is kept: declared earlier, in a block not yet
/// closed.
pub fn scan(toks: &[Token], text: &str, at: usize, exported: bool) -> ScopeDecls {
    let mut cursor = ScopeDeclCursor::new(exported);
    cursor.advance_to(toks, text, at);
    cursor.into_decls()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex_into;

    fn run(src: &str, at: Option<&str>, exported: bool) -> ScopeDecls {
        let mut toks = Vec::new();
        lex_into(src, &mut toks);
        let at = at.map_or(toks.len(), |m| toks.partition_point(|t| (t.start as usize) < src.find(m).unwrap()));
        let mut d = scan(&toks, src, at, exported);
        d.normalize();
        d
    }

    #[test]
    fn directives_declarations_and_aliases() {
        let src = "using namespace a::b;\nusing c::d;\nusing Id = int;\nnamespace fs = std::filesystem;\nnamespace n { using namespace inner; }\n\
                   struct S { using Base::f; };\nvoid fn() { using namespace local; namespace x = y; }\nint after;\n";
        let d = run(src, None, true);
        assert_eq!(d.names, ["a", "b", "c", "d", "inner"]);
        assert_eq!(d.aliases, [("fs".to_owned(), "std::filesystem".to_owned())]);

        // Position-aware: function-local ones only inside the function, never after it.
        let d = run(src, Some("int after"), false);
        assert!(!d.names_contain("local") && d.names_contain("a") && !d.names_contain("inner"));
        assert_eq!(d.alias("fs"), Some("std::filesystem"));
        assert_eq!(d.alias("x"), None);
        let d = run(src, Some("namespace x"), false);
        assert!(d.names_contain("local"));
    }

    #[test]
    fn cursor_matches_fresh_scan_at_every_token() {
        let src = "\
using namespace top::a;
namespace fs = std::filesystem;
using top::Type;
using Alias = int;
namespace outer::inner {
    using namespace ns1;
    namespace sub = ns1::detail;
    extern \"C\" {
        using ext::sym;
    }
    struct S {
        using Base::f;
        namespace bad_in_struct = a::b;
        void method() {
            using namespace in_method;
            namespace m = foo::bar;
            {
                using namespace nested_block;
                namespace nb = x::y::z;
                int v = 0;
            }
            int after_block = 1;
        }
    };
    using after_struct::Item;
}
void free_fn() {
    using namespace local_fn;
    namespace lf = local::ns;
    int z = 2;
}
using namespace tail::end;
namespace t = tail::alias;
";
        let mut toks = Vec::new();
        lex_into(src, &mut toks);
        for exported in [false, true] {
            let mut cursor = ScopeDeclCursor::new(exported);
            for i in 0..=toks.len() {
                if !cursor.can_advance_to(i, exported) {
                    cursor.reset(exported);
                }
                cursor.advance_to(&toks, src, i);
                let got = cursor.snapshot();
                let expected = scan(&toks, src, i, exported);
                assert_eq!(got, expected, "mismatch at token {i} (exported={exported})");
            }
            // Verify backwards step triggers reset and still matches fresh scan.
            let mid = toks.len() / 2;
            assert!(!cursor.can_advance_to(mid, exported));
            cursor.reset(exported);
            cursor.advance_to(&toks, src, mid);
            assert_eq!(cursor.snapshot(), scan(&toks, src, mid, exported));
        }
    }
}
