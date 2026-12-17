//! Go-to-definition on overloaded C++ operators (declarations, member calls, and free operators).

use super::{Cx, Ty, expr_start, matching_back, matching_fwd, split_call_args};
use crate::lexer::{Keyword, Token, TokenKind as K};
use crate::query::Query;
use crate::symbols::{SymbolFlags, SymbolId, SymbolKind};

impl Query<'_> {
    /// Resolves go-to-definition when `offset` sits on an `operator` keyword or operator punctuation.
    pub(crate) fn operator_definition(&self, toks: &[Token], path: &str, text: &str, offset: u32) -> Vec<SymbolId> {
        let Some(i) = tok_at(toks, offset) else { return Vec::new() };

        // 1. Cursor on an `operator...` declaration/definition (or its operator tokens).
        if let Some(op_kw) = enclosing_operator_kw(toks, i) {
            let defs = self.operator_decl_def(toks, path, text, op_kw);
            if !defs.is_empty() {
                return defs;
            }
        }

        // 2. Cursor on an operator usage in an expression.
        let Some(hit) = classify_operator_use(toks, text, i) else {
            return Vec::new();
        };

        let scopes = self.scopes_at(self.idx.file_index(path), toks[hit.op_start].start);
        let cx = Cx { path, text, scopes: &scopes, offset: toks[hit.op_start].start };

        match hit.form {
            OpForm::Arrow => {
                let Some(lhs) = self.eval_lhs(&cx, toks, hit.op_start) else { return Vec::new() };
                if lhs.ptr > 0 {
                    return Vec::new();
                }
                self.resolve_member_op(&cx, &lhs, "operator->", &[])
            }
            OpForm::Subscript { open, close } => {
                let Some(lhs) = self.eval_lhs(&cx, toks, open) else { return Vec::new() };
                if lhs.ptr > 0 {
                    return Vec::new();
                }
                let args = self.eval_arg_list(&cx, toks, open, close);
                self.resolve_member_op(&cx, &lhs, "operator[]", &args)
            }
            OpForm::Call { open, close } => {
                // Ignore keywords like `if (...)`, `return (...)`, `sizeof(...)`.
                if open == 0 || toks[open - 1].kind == K::Keyword {
                    return Vec::new();
                }
                let Some(lhs) = self.eval_lhs(&cx, toks, open) else { return Vec::new() };
                if lhs.ptr > 0 {
                    return Vec::new();
                }
                let args = self.eval_arg_list(&cx, toks, open, close);
                self.resolve_member_op(&cx, &lhs, "operator()", &args)
            }
            OpForm::UnaryPrefix => {
                let Some(rhs) = self.eval_rhs(&cx, toks, hit.op_end) else { return Vec::new() };
                if rhs.ptr == 0 {
                    let mem = self.resolve_member_op(&cx, &rhs, &hit.op_name, &[]);
                    if !mem.is_empty() {
                        return mem;
                    }
                }
                self.resolve_free_op(&cx, &hit.op_name, &[Some(rhs)])
            }
            OpForm::UnaryPostfix => {
                let Some(lhs) = self.eval_lhs(&cx, toks, hit.op_start) else { return Vec::new() };
                let int_ty = Ty { head: "int".to_owned(), ..Ty::default() };
                if lhs.ptr == 0 {
                    let mem = self.resolve_member_op(&cx, &lhs, &hit.op_name, &[Some(int_ty.clone())]);
                    if !mem.is_empty() {
                        return mem;
                    }
                }
                self.resolve_free_op(&cx, &hit.op_name, &[Some(lhs), Some(int_ty)])
            }
            OpForm::Binary => {
                let lhs = self.eval_lhs(&cx, toks, hit.op_start);
                let rhs = self.eval_rhs(&cx, toks, hit.op_end);
                if let Some(ref l) = lhs
                    && l.ptr == 0
                {
                    let mem = self.resolve_member_op(&cx, l, &hit.op_name, &[rhs.clone()]);
                    if !mem.is_empty() {
                        return mem;
                    }
                }
                if lhs.is_none() && rhs.is_none() {
                    return Vec::new();
                }
                // Primitive-only binary expressions never invoke overloaded operators.
                if lhs.as_ref().is_none_or(is_primitive_or_ptr) && rhs.as_ref().is_none_or(is_primitive_or_ptr) {
                    return Vec::new();
                }
                self.resolve_free_op(&cx, &hit.op_name, &[lhs, rhs])
            }
        }
    }

    fn operator_decl_def(&self, toks: &[Token], path: &str, text: &str, op_kw: usize) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let tok_start = toks[op_kw].start;
        // Reconstruct the indexed operator name (`operator+`, `operator[]`, `operator()`, ...).
        let mut op_end = op_kw + 1;
        if op_end < toks.len() && toks[op_end].kind == K::LParen && toks.get(op_end + 1).is_some_and(|t| t.kind == K::RParen) {
            op_end += 2;
        } else if op_end < toks.len() && toks[op_end].kind == K::LBracket && toks.get(op_end + 1).is_some_and(|t| t.kind == K::RBracket) {
            op_end += 2;
        } else {
            while op_end < toks.len() && !matches!(toks[op_end].kind, K::LParen | K::Semi | K::LBrace | K::RBrace) {
                op_end += 1;
            }
        }
        let mut name = String::from("operator");
        for t in &toks[op_kw + 1..op_end] {
            let s = t.text(text);
            if name.as_bytes().last().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && s.as_bytes().first().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                name.push(' ');
            }
            name.push_str(s);
        }
        for &sym in db.lookup(&name) {
            let s = db.symbol(sym);
            if s.name_offset == tok_start && db.file_path(sym) == path {
                if s.flags.contains(SymbolFlags::DEFINITION) {
                    return vec![sym];
                }
                if s.kind == SymbolKind::Method {
                    let defs = hier.out_of_line_defs(hier.canonical(sym));
                    return if defs.is_empty() { vec![sym] } else { defs.to_vec() };
                }
                if s.kind == SymbolKind::Function {
                    let defs = self.linked_functions(sym);
                    return if defs.is_empty() { vec![sym] } else { defs };
                }
                return vec![sym];
            }
        }
        Vec::new()
    }

    fn eval_lhs(&self, cx: &Cx, toks: &[Token], end: usize) -> Option<Ty> {
        if end == 0 {
            return None;
        }
        let mut start = expr_start(&toks[..end]);
        if start == end && matches!(toks[end - 1].kind, K::Number | K::String | K::Char) {
            start = end - 1;
        }
        if start >= end {
            return None;
        }
        self.expr_ty(cx, &toks[..start], &toks[start..end], 0)
    }

    fn eval_rhs(&self, cx: &Cx, toks: &[Token], start: usize) -> Option<Ty> {
        let end = rhs_expr_end(toks, start);
        if end <= start {
            return None;
        }
        self.expr_ty(cx, &toks[..start], &toks[start..end], 0)
    }

    fn eval_arg_list(&self, cx: &Cx, toks: &[Token], open: usize, close: usize) -> Vec<Option<Ty>> {
        if open + 1 >= close {
            return Vec::new();
        }
        split_call_args(&toks[open + 1..close])
            .into_iter()
            .map(|a| self.expr_ty(cx, &toks[..=open], a, 1))
            .collect()
    }

    fn resolve_member_op(&self, cx: &Cx, recv: &Ty, op_name: &str, args: &[Option<Ty>]) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let records = self.resolve_records(self.lookup_ty(recv));
        if records.is_empty() {
            return Vec::new();
        }
        let mut cands = Vec::new();
        for r in records {
            let mut chain = vec![r];
            self.idx.hier.all_bases(r, &mut chain);
            for c in chain {
                for &m in db.children(c) {
                    if db.name(m) == op_name && db.symbol(m).kind == SymbolKind::Method && !cands.contains(&m) {
                        cands.push(m);
                    }
                }
            }
        }
        if cands.is_empty() {
            return Vec::new();
        }
        let picked = self.rank_op_overloads(cx, cands, args, false);
        self.expand_op_defs(picked)
    }

    fn resolve_free_op(&self, cx: &Cx, op_name: &str, args: &[Option<Ty>]) -> Vec<SymbolId> {
        let db = &self.idx.db;
        let cands: Vec<SymbolId> = db
            .lookup(op_name)
            .iter()
            .copied()
            .filter(|&id| db.symbol(id).kind == SymbolKind::Function && db.signature(id).is_none_or(|s| usize::from(s.arity) == args.len()))
            .collect();
        if cands.is_empty() {
            return Vec::new();
        }
        let picked = self.rank_op_overloads(cx, cands, args, true);
        self.expand_op_defs(picked)
    }

    fn rank_op_overloads(&self, cx: &Cx, cands: Vec<SymbolId>, args: &[Option<Ty>], require_positive: bool) -> Vec<SymbolId> {
        let fits: Vec<(SymbolId, (bool, i32))> = cands.into_iter().map(|c| (c, self.call_fit(cx, c, args))).collect();
        let viable: Vec<(SymbolId, (bool, i32))> = fits
            .into_iter()
            .filter(|&(_, (ok, score))| ok && (!require_positive || score > 0))
            .collect();
        if viable.is_empty() {
            return Vec::new();
        }
        let best = viable.iter().map(|f| f.1).max();
        viable.into_iter().filter(|f| Some(f.1) == best).map(|f| f.0).collect()
    }

    fn expand_op_defs(&self, picked: Vec<SymbolId>) -> Vec<SymbolId> {
        let (db, hier) = (&self.idx.db, &self.idx.hier);
        let mut out = Vec::new();
        let push_uniq = |out: &mut Vec<SymbolId>, id: SymbolId| {
            if !out.contains(&id) {
                out.push(id);
            }
        };
        for c in picked {
            let s = db.symbol(c);
            if s.flags.contains(SymbolFlags::DEFINITION) {
                push_uniq(&mut out, c);
            } else if s.kind == SymbolKind::Method {
                let defs = hier.out_of_line_defs(hier.canonical(c));
                if defs.is_empty() {
                    push_uniq(&mut out, c);
                } else {
                    for &d in defs {
                        push_uniq(&mut out, d);
                    }
                }
            } else if s.kind == SymbolKind::Function {
                let linked = self.linked_functions(c);
                if linked.is_empty() {
                    push_uniq(&mut out, c);
                } else {
                    for d in linked {
                        push_uniq(&mut out, d);
                    }
                }
            } else {
                push_uniq(&mut out, c);
            }
        }
        out
    }
}

enum OpForm {
    Arrow,
    Subscript { open: usize, close: usize },
    Call { open: usize, close: usize },
    UnaryPrefix,
    UnaryPostfix,
    Binary,
}

struct OpHit {
    op_start: usize,
    op_end: usize,
    op_name: String,
    form: OpForm,
}

fn tok_at(toks: &[Token], offset: u32) -> Option<usize> {
    let i = toks.partition_point(|t| t.end() <= offset);
    if let Some(t) = toks.get(i)
        && t.start <= offset
        && offset < t.end()
    {
        return Some(i);
    }
    if i > 0 && toks[i - 1].end() == offset {
        return Some(i - 1);
    }
    None
}

fn enclosing_operator_kw(toks: &[Token], i: usize) -> Option<usize> {
    if toks[i].keyword == Keyword::Operator {
        return Some(i);
    }
    // Cursor on the punctuation immediately after `operator`, e.g. `+` in `operator+` or `]` in `operator[]`.
    let start = i.saturating_sub(3);
    for k in (start..i).rev() {
        if toks[k].keyword == Keyword::Operator {
            return Some(k);
        }
        if matches!(toks[k].kind, K::Semi | K::LBrace | K::RBrace | K::Comma | K::Ident) {
            break;
        }
    }
    None
}

fn is_expr_end(t: &Token, text: &str) -> bool {
    matches!(t.kind, K::Ident | K::Number | K::String | K::Char | K::RParen | K::RBracket)
        || (t.kind == K::Op && matches!(t.text(text), "++" | "--"))
}

fn is_primitive_or_ptr(ty: &Ty) -> bool {
    ty.ptr > 0 || super::PRIMS.contains(&ty.head.as_str())
}

fn classify_operator_use(toks: &[Token], text: &str, i: usize) -> Option<OpHit> {
    let t = &toks[i];
    match t.kind {
        K::Arrow => Some(OpHit { op_start: i, op_end: i + 1, op_name: "operator->".to_owned(), form: OpForm::Arrow }),
        K::LBracket => {
            let close = matching_fwd(toks, i)?;
            Some(OpHit { op_start: i, op_end: i + 1, op_name: "operator[]".to_owned(), form: OpForm::Subscript { open: i, close } })
        }
        K::RBracket => {
            let open = matching_back(toks, i)?;
            Some(OpHit { op_start: open, op_end: open + 1, op_name: "operator[]".to_owned(), form: OpForm::Subscript { open, close: i } })
        }
        K::LParen => {
            let close = matching_fwd(toks, i)?;
            Some(OpHit { op_start: i, op_end: i + 1, op_name: "operator()".to_owned(), form: OpForm::Call { open: i, close } })
        }
        K::RParen => {
            let open = matching_back(toks, i)?;
            Some(OpHit { op_start: open, op_end: open + 1, op_name: "operator()".to_owned(), form: OpForm::Call { open, close: i } })
        }
        K::Op if matches!(t.text(text), "++" | "--") => {
            let is_postfix = i > 0 && is_expr_end(&toks[i - 1], text);
            Some(OpHit {
                op_start: i,
                op_end: i + 1,
                op_name: format!("operator{}", t.text(text)),
                form: if is_postfix { OpForm::UnaryPostfix } else { OpForm::UnaryPrefix },
            })
        }
        K::Bang | K::Tilde => Some(OpHit {
            op_start: i,
            op_end: i + 1,
            op_name: format!("operator{}", t.text(text)),
            form: OpForm::UnaryPrefix,
        }),
        K::Star | K::Plus | K::Minus | K::Amp => {
            let is_binary = i > 0 && is_expr_end(&toks[i - 1], text);
            Some(OpHit {
                op_start: i,
                op_end: i + 1,
                op_name: format!("operator{}", t.text(text)),
                form: if is_binary { OpForm::Binary } else { OpForm::UnaryPrefix },
            })
        }
        K::Gt | K::Eq => {
            // Merge adjacent `>` / `>>` / `>=` / `>>=` tokens (lexer always emits single `Gt`).
            let mut s = i;
            if t.kind == K::Eq {
                if s > 0 && toks[s - 1].kind == K::Gt && toks[s - 1].end() == toks[s].start {
                    s -= 1;
                    if s > 0 && toks[s - 1].kind == K::Gt && toks[s - 1].end() == toks[s].start {
                        s -= 1;
                    }
                }
            } else {
                while s > 0 && toks[s - 1].kind == K::Gt && toks[s - 1].end() == toks[s].start {
                    s -= 1;
                }
            }
            let mut e = s + 1;
            if toks[s].kind == K::Gt {
                if e < toks.len() && toks[e].kind == K::Gt && toks[e - 1].end() == toks[e].start {
                    e += 1;
                }
                if e < toks.len() && toks[e].kind == K::Eq && toks[e - 1].end() == toks[e].start {
                    e += 1;
                }
            }
            let mut op_name = String::from("operator");
            for tok in &toks[s..e] {
                op_name.push_str(tok.text(text));
            }
            Some(OpHit { op_start: s, op_end: e, op_name, form: OpForm::Binary })
        }
        K::EqEq | K::NotEq | K::Lt | K::Le | K::Shl | K::Slash | K::Percent | K::Pipe | K::PipePipe | K::Caret | K::AmpAmp | K::Op => {
            Some(OpHit {
                op_start: i,
                op_end: i + 1,
                op_name: format!("operator{}", t.text(text)),
                form: OpForm::Binary,
            })
        }
        _ => None,
    }
}

fn rhs_expr_end(toks: &[Token], start: usize) -> usize {
    let mut i = start;
    while i < toks.len() && matches!(toks[i].kind, K::Star | K::Amp | K::Bang | K::Tilde | K::Plus | K::Minus) {
        i += 1;
    }
    if i >= toks.len() {
        return start;
    }
    if toks[i].kind == K::ColonColon {
        i += 1;
    }
    match toks.get(i).map(|t| t.kind) {
        Some(K::Ident | K::Number | K::String | K::Char) => i += 1,
        Some(K::LParen) => {
            if let Some(close) = matching_fwd(toks, i) {
                i = close + 1;
            } else {
                return start;
            }
        }
        _ => return start,
    }
    loop {
        match toks.get(i).map(|t| t.kind) {
            Some(K::Dot | K::Arrow | K::ColonColon) if toks.get(i + 1).is_some_and(|t| t.kind == K::Ident) => {
                i += 2;
            }
            Some(K::LParen | K::LBracket) => {
                if let Some(close) = matching_fwd(toks, i) {
                    i = close + 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    i
}
