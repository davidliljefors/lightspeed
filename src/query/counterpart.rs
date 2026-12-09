//! The other half of a header/source pair.

use std::collections::BTreeMap;

use super::implement::{dir, is_header, stem};
use super::Query;
use crate::symbols::SymbolId;

const SOURCE_EXTS: [&str; 6] = ["cpp", "cc", "cxx", "c", "mm", "m"];
const HEADER_EXTS: [&str; 6] = ["h", "hpp", "hh", "hxx", "inl", "ipp"];

impl Query<'_> {
    /// The source file for a header, or the header for a source file. `None` when there is no sensible partner.
    pub fn counterpart(&self, path: &str) -> Option<String> {
        let (db, idx) = (&self.idx.db, self.idx);
        let header = is_header(path);
        let Some(fi) = idx.file_index(path) else { return counterpart_on_disk(path, header) };
        let near = |a: &str| (dir(a) != dir(path), a.len());
        if header {
            let same_stem = idx.live_files().filter(|(f, info)| *f != fi && !is_header(&info.path) && stem(&info.path).eq_ignore_ascii_case(stem(path))).min_by_key(|(_, info)| near(&info.path));
            if let Some((_, info)) = same_stem {
                return Some(info.path.clone());
            }
            // The file that defines most of what this header declares.
            let mut count: BTreeMap<usize, usize> = BTreeMap::new();
            for id in idx.file_symbols(fi).filter(|&id| db.symbol(id).kind.is_callable()) {
                for d in self.definitions_of(id) {
                    if let Some(f) = idx.file_index(db.file_path(d)).filter(|&f| f != fi && !is_header(&idx.files[f].path)) {
                        *count.entry(f).or_default() += 1;
                    }
                }
            }
            if let Some((&f, _)) = count.iter().max_by_key(|&(f, n)| (*n, std::cmp::Reverse(*f))) {
                return Some(idx.files[f].path.clone());
            }
            return counterpart_on_disk(path, header);
        }
        let own = idx.included_files(fi).filter(|&f| is_header(&idx.files[f].path));
        let by_stem = own.filter(|&f| stem(&idx.files[f].path).eq_ignore_ascii_case(stem(path))).min_by_key(|&f| near(&idx.files[f].path));
        if let Some(f) = by_stem {
            return Some(idx.files[f].path.clone());
        }
        // The header that declares most of what this file defines.
        let mut count: BTreeMap<usize, usize> = BTreeMap::new();
        for id in idx.file_symbols(fi).filter(|&id| db.symbol(id).kind.is_callable()) {
            let decl = idx.hier.canonical(id);
            if decl != id && let Some(f) = idx.file_index(db.file_path(decl)).filter(|&f| f != fi && is_header(&idx.files[f].path)) {
                *count.entry(f).or_default() += 1;
            }
        }
        if let Some((&f, _)) = count.iter().max_by_key(|&(f, n)| (*n, std::cmp::Reverse(*f))) {
            return Some(idx.files[f].path.clone());
        }
        counterpart_on_disk(path, header)
    }

    fn definitions_of(&self, decl: SymbolId) -> Vec<SymbolId> {
        let db = &self.idx.db;
        if db.symbol(decl).parent.is_some_and(|p| db.symbol(p).kind.is_record()) {
            self.idx.hier.out_of_line_defs(decl).to_vec()
        } else {
            self.linked_functions(decl)
        }
    }
}

/// A file with the same stem next to `path` (or in a sibling `include`/`src` folder) that has the other kind of extension.
fn counterpart_on_disk(path: &str, header: bool) -> Option<String> {
    let exts: &[&str] = if header { &SOURCE_EXTS } else { &HEADER_EXTS };
    let d = dir(path);
    let parent = d.rsplit_once('/').map_or("", |(p, _)| p);
    let swaps: [(&str, &str); 3] = [("", ""), ("include", "src"), ("src", "include")];
    let leaf = d.rsplit('/').next().unwrap_or("");
    for (from, to) in swaps {
        let folder = if from.is_empty() {
            d.to_string()
        } else if leaf.eq_ignore_ascii_case(if header { from } else { to }) {
            format!("{parent}/{}", if header { to } else { from })
        } else {
            continue;
        };
        for e in exts {
            let c = format!("{folder}/{}.{e}", stem(path));
            if std::path::Path::new(&c).is_file() {
                return Some(c);
            }
        }
    }
    None
}
