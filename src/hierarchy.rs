//! Inheritance DAG and Virtual Function Families.
//!
//! [`Hierarchy::build`] runs one linear pass over a (merged) [`SymbolDb`]:
//! resolve base names to class symbols, order classes bases-first, group
//! virtual methods that override each other into *families*, and link
//! out-of-line definitions to their in-class declarations. Afterwards a
//! polymorphic "find references" needs one array lookup:
//! `family_members(method)` is every method that can be dispatched to from a
//! call through any of them.
//!
//! Tolerance trade-offs (speed over C++ correctness):
//! - Overloads are told apart by a parameter signature (arity + hash of
//!   parameter types, see [`crate::symbols::Signature`]). `override` methods
//!   whose spelling differs only by typedef fall back to equal arity.
//! - A method overriding two unrelated bases merges their families.
//! - Base names are resolved by last identifier plus scope proximity, not by
//!   real lookup rules; templates are treated as ordinary classes.
//! - Inheritance cycles are tolerated: classes in a cycle are processed last,
//!   in ID order.

use crate::base::csr::Csr;
use crate::base::ids::Idx;
use crate::symbols::{FamilyId, NameId, SymbolDb, SymbolFlags, SymbolId, SymbolKind};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HierarchyStats {
    pub records: usize,
    pub bases_resolved: usize,
    pub bases_unresolved: usize,
    /// Classes that are part of (or derive from) an inheritance cycle.
    pub cycle_classes: usize,
    pub families: usize,
    pub virtual_methods: usize,
    pub out_of_line_resolved: usize,
    pub out_of_line_unresolved: usize,
}

/// Reused buffers for [`match_out_of_line`].
#[derive(Default)]
struct OutOfLineScratch {
    /// Class a qualifier (`A::B`) names; many definitions share one.
    classes: FxHashMap<(NameId, Option<SymbolId>), Option<SymbolId>>,
    qname: String,
}

/// The in-class declaration that the out-of-line definition `def` (qualified
/// by `q`, e.g. `A::B`) implements. Best match: same signature, then same
/// arity, then name only; an unclaimed declaration beats a claimed one of
/// equal quality.
fn match_out_of_line(
    db: &SymbolDb,
    def: SymbolId,
    q: NameId,
    scratch: &mut OutOfLineScratch,
    sig: impl Fn(SymbolId) -> Option<(u16, u32)>,
    claimed: impl Fn(SymbolId) -> bool,
) -> Option<SymbolId> {
    let ns = db.symbol(def).parent;
    // The qualifier is looked up from the namespace the definition sits in, innermost first.
    let class = (*scratch.classes.entry((q, ns)).or_insert_with(|| {
        let qual = db.names.get(q);
        let last = qual.rsplit("::").next().unwrap_or(qual);
        let ln = db.names.lookup(last)?;
        let mut def_ns = String::new();
        if let Some(p) = ns {
            db.write_qualified_name(p, &mut def_ns);
        }
        let mut best: Option<((usize, u32), SymbolId)> = None;
        for &c in db.lookup_id(ln) {
            if !db.symbol(c).kind.is_record() {
                continue;
            }
            let qname = &mut scratch.qname;
            qname.clear();
            db.write_qualified_name(c, qname);
            let suffix_ok = qname == qual || (qname.len() >= qual.len() + 2 && qname.ends_with(qual) && qname[..qname.len() - qual.len()].ends_with("::"));
            if !suffix_ok {
                continue;
            }
            // 0: some other namespace; otherwise 1 + the length of the enclosing namespace it shares with the definition.
            let prefix = &qname[..qname.len() - qual.len()];
            let prefix = prefix.strip_suffix("::").unwrap_or(prefix);
            let shared = prefix.is_empty() || def_ns == prefix || (def_ns.starts_with(prefix) && def_ns[prefix.len()..].starts_with("::"));
            let rank = if shared { 1 + prefix.len() } else { 0 };
            let key = (rank, u32::from(is_definition(db, c)) + 1);
            if best.is_none_or(|(k, _)| key > k) {
                best = Some((key, c));
            }
        }
        best.map(|(_, c)| c)
    }))?;
    let name = db.symbol(def).name;
    let want = sig(def);
    let def_is_record = db.symbol(def).kind.is_record();
    let mut best: Option<(u32, SymbolId)> = None;
    for &m in db.children(class) {
        if m == def || db.symbol(m).name != name || db.symbol(m).kind == SymbolKind::TypeAlias || db.symbol(m).kind.is_record() != def_is_record {
            continue;
        }
        let tier = match (want, sig(m)) {
            (Some(a), Some(b)) if a == b => 3,
            (Some(a), Some(b)) if a.0 == b.0 => 2,
            (Some(_), Some(_)) => 1,
            _ => 3,
        };
        let score = tier * 2 + u32::from(!claimed(m));
        if best.is_none_or(|(s, _)| score > s) {
            best = Some((score, m));
        }
    }
    best.map(|(_, m)| m)
}

pub struct Hierarchy {
    bases: Csr<SymbolId, SymbolId>,
    derived: Csr<SymbolId, SymbolId>,
    families: Csr<FamilyId, SymbolId>,
    canonical: Vec<Option<SymbolId>>,
    defs: Csr<SymbolId, SymbolId>,
    /// Buckets of the CSRs above rewritten by [`Hierarchy::patch`].
    bases_ovr: FxHashMap<SymbolId, Vec<SymbolId>>,
    derived_ovr: FxHashMap<SymbolId, Vec<SymbolId>>,
    defs_ovr: FxHashMap<SymbolId, Vec<SymbolId>>,
    families_ovr: FxHashMap<FamilyId, Vec<SymbolId>>,
    /// `base_name -> derived` classes that name `base_name` in a base-specifier.
    by_base_name: FxHashMap<NameId, Vec<SymbolId>>,
    /// `hash_bytes(last_segment(qualifier)) -> (def, qualifier)` for out-of-line definitions.
    ool_by_tail: FxHashMap<u64, Vec<(SymbolId, NameId)>>,
    /// Records that had at least one unresolved base-specifier.
    unresolved_base_records: FxHashSet<SymbolId>,
    next_family: u32,
    pub stats: HierarchyStats,
}

impl Hierarchy {
    pub fn heap_bytes(&self) -> usize {
        self.bases.heap_bytes()
            + self.derived.heap_bytes()
            + self.families.heap_bytes()
            + self.defs.heap_bytes()
            + self.canonical.capacity() * std::mem::size_of::<Option<SymbolId>>()
            + self.unresolved_base_records.capacity() * std::mem::size_of::<SymbolId>()
    }

    /// True if `record` had at least one base-specifier that failed to resolve.
    pub fn has_unresolved_base(&self, record: SymbolId) -> bool {
        self.unresolved_base_records.contains(&record)
    }
}

struct Dsu(Vec<u32>);

impl Dsu {
    fn find(&mut self, mut x: u32) -> u32 {
        while self.0[x as usize] != x {
            let p = self.0[x as usize];
            self.0[x as usize] = self.0[p as usize];
            x = p;
        }
        x
    }

    fn union(&mut self, a: u32, b: u32) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            // Smaller ID wins so family numbering is deterministic.
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            self.0[hi as usize] = lo;
        }
    }
}

fn is_definition(db: &SymbolDb, id: SymbolId) -> bool {
    db.symbol(id).flags.contains(SymbolFlags::DEFINITION)
}

/// The class a base-specifier names: last identifier, preferring classes that
/// match the written qualifier, then ones in an enclosing scope of the deriving
/// class (innermost first; scopes are compared by name since a namespace
/// reopened in another file is a different symbol), then definitions, then
/// the deriving class's own file. `chain` is scratch: the names of the
/// deriving class's enclosing scopes, innermost first.
fn resolve_base(db: &SymbolDb, e: &crate::symbols::BaseEdge, chain: &mut Vec<NameId>) -> Option<SymbolId> {
    chain.clear();
    let mut p = db.symbol(e.derived).parent;
    while let Some(x) = p {
        chain.push(db.symbol(x).name);
        p = db.symbol(x).parent;
    }
    let n = chain.len();
    let derived_file = db.symbol(e.derived).file;
    let qual = e.qual.map(|q| db.names.get(q));
    let mut best: Option<(u32, SymbolId)> = None;
    for &c in db.lookup_id(e.base_name) {
        let s = db.symbol(c);
        if !s.kind.is_record() || c == e.derived {
            continue;
        }
        if let Some(base_enc) = db.enclosing_callable(c) {
            let mut cur = db.symbol(e.derived).parent;
            let mut inside = false;
            while let Some(x) = cur {
                if x == base_enc {
                    inside = true;
                    break;
                }
                cur = db.symbol(x).parent;
            }
            if !inside {
                continue;
            }
        }
        let mut m = 0usize;
        let mut p = s.parent;
        while let Some(x) = p {
            m += 1;
            p = db.symbol(x).parent;
        }
        let qual_ok = qual.is_some_and(|q| {
            let mut scope = s.parent;
            let mut segs = if q.is_empty() { None } else { Some(q.rsplit("::")) };
            let mut ok = true;
            if let Some(it) = segs.as_mut() {
                for seg in it {
                    match scope {
                        Some(x) if db.names.get(db.symbol(x).name) == seg => scope = db.symbol(x).parent,
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                ok
            } else {
                m == 0
            }
        });
        let visible = m <= n && {
            let mut p = s.parent;
            let mut k = n - m;
            let mut same = true;
            while let Some(x) = p {
                same &= db.symbol(x).name == chain[k];
                k += 1;
                p = db.symbol(x).parent;
            }
            same
        };
        let key = (u32::from(qual_ok) << 26)
            | (u32::from(visible) << 25)
            | ((if visible { m.min(255) as u32 } else { 0 }) << 17)
            | (u32::from(is_definition(db, c)) << 16)
            | (u32::from(s.file == derived_file) << 15);
        if best.is_none_or(|(k, _)| key > k) {
            best = Some((key, c));
        }
    }
    best.map(|(_, c)| c)
}

/// Union-find over a handful of symbols; the smaller ID is the root.
#[derive(Default)]
struct MapDsu(FxHashMap<SymbolId, SymbolId>);

impl MapDsu {
    fn find(&mut self, x: SymbolId) -> SymbolId {
        let mut r = x;
        while let Some(&p) = self.0.get(&r) {
            if p == r {
                break;
            }
            r = p;
        }
        let mut y = x;
        while y != r {
            let p = self.0[&y];
            self.0.insert(y, r);
            y = p;
        }
        r
    }

    fn union(&mut self, a: SymbolId, b: SymbolId) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            self.0.insert(hi, lo);
        }
    }
}

impl Hierarchy {
    /// Resolves bases (writing `BaseEdge::base` into `db`), assigns
    /// `Symbol::family`, and builds the graph indexes. Rebuilds the name and
    /// children indexes first if they are stale. O(symbols + edges) plus a
    /// same-name scan per method of a derived class.
    pub fn build(db: &mut SymbolDb) -> Self {
        if !db.indexes_fresh() {
            db.rebuild_indexes();
        }
        let n = db.len();
        let mut stats = HierarchyStats::default();

        // 1. Resolve base names.
        let mut resolved: Vec<Option<SymbolId>> = Vec::with_capacity(db.bases().len());
        let mut chain: Vec<NameId> = Vec::new();
        for e in db.bases() {
            resolved.push(resolve_base(db, e, &mut chain));
        }
        let mut unresolved_base_records: FxHashSet<SymbolId> = FxHashSet::default();
        for (e, r) in db.bases_mut().iter_mut().zip(&resolved) {
            e.base = *r;
            if r.is_none() {
                unresolved_base_records.insert(e.derived);
            }
        }
        stats.bases_resolved = resolved.iter().flatten().count();
        stats.bases_unresolved = resolved.len() - stats.bases_resolved;

        let edges = || db.bases().iter().filter_map(|e| e.base.map(|b| (e.derived, b)));
        let bases = Csr::build(n, edges());
        let derived = Csr::build(n, edges().map(|(d, b)| (b, d)));

        // 2. Classes in bases-first order (Kahn); cycle members go last.
        let mut indeg = vec![0u32; n];
        let mut order: Vec<SymbolId> = Vec::new();
        let mut is_rec = vec![false; n];
        for (id, s) in db.symbols().iter_enumerated() {
            if s.kind.is_record() && !s.flags.contains(SymbolFlags::DEAD) {
                is_rec[id.index()] = true;
                stats.records += 1;
                indeg[id.index()] = bases.get(id).len() as u32;
                if indeg[id.index()] == 0 {
                    order.push(id);
                }
            }
        }
        let mut head = 0;
        while head < order.len() {
            let c = order[head];
            head += 1;
            for &d in derived.get(c) {
                let i = d.index();
                indeg[i] -= 1;
                if indeg[i] == 0 {
                    order.push(d);
                }
            }
        }
        if order.len() < stats.records {
            let mut done = vec![false; n];
            for c in &order {
                done[c.index()] = true;
            }
            for (i, &r) in is_rec.iter().enumerate() {
                if r && !done[i] {
                    order.push(SymbolId::from_usize(i));
                    stats.cycle_classes += 1;
                }
            }
        }

        // 3. Virtual families.
        let mut sig: Vec<Option<(u16, u32)>> = vec![None; n];
        for s in db.signatures() {
            sig[s.symbol.index()] = Some((s.arity, s.hash));
        }
        let mut arity_cands: Vec<SymbolId> = Vec::new();
        let mut dsu = Dsu((0..n as u32).collect());
        let mut eff = vec![false; n];
        let mut dtor_of: Vec<Option<SymbolId>> = vec![None; n];
        for (id, s) in db.symbols().iter_enumerated() {
            if s.kind == SymbolKind::Destructor
                && let Some(p) = s.parent
            {
                dtor_of[p.index()].get_or_insert(id);
            }
        }
        let mut mark = vec![0u32; n];
        // Virtual methods found so far, by name and per class: an override candidate is one of these.
        let mut eff_by_name: FxHashMap<NameId, Vec<SymbolId>> = FxHashMap::default();
        let mut class_eff: Vec<Vec<SymbolId>> = vec![Vec::new(); n];
        let (mut stamp, mut anc, mut stack) = (0u32, Vec::<SymbolId>::new(), Vec::<SymbolId>::new());
        for &c in &order {
            stamp += 1;
            anc.clear();
            stack.clear();
            mark[c.index()] = stamp;
            stack.push(c);
            while let Some(x) = stack.pop() {
                for &b in bases.get(x) {
                    if mark[b.index()] != stamp {
                        mark[b.index()] = stamp;
                        anc.push(b);
                        stack.push(b);
                    }
                }
            }
            for &m in db.children(c) {
                let s = db.symbol(m);
                if s.flags.contains(SymbolFlags::STATIC) {
                    continue;
                }
                let declared = s.flags.is_virtual_like();
                let mut found = false;
                match s.kind {
                    SymbolKind::Destructor => {
                        for &a in &anc {
                            if let Some(d) = dtor_of[a.index()]
                                && eff[d.index()]
                            {
                                dsu.union(m.index() as u32, d.index() as u32);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method if !anc.is_empty() => {
                        // Same name and same parameter types override each other.
                        // If the method says `override` but no spelling matches
                        // exactly (typedef vs. alias), fall back to equal arity.
                        arity_cands.clear();
                        let mine = sig[m.index()];
                        let by_name = eff_by_name.get(&s.name).map_or(&[][..], |v| &v[..]);
                        if by_name.len() <= anc.len() * 4 {
                            for &o in by_name {
                                let os = db.symbol(o);
                                if os.kind == SymbolKind::Method
                                    && let Some(p) = os.parent
                                    && p != c
                                    && mark[p.index()] == stamp
                                {
                                    match (mine, sig[o.index()]) {
                                        (Some(a), Some(b)) if a != b => {
                                            if a.0 == b.0 {
                                                arity_cands.push(o);
                                            }
                                        }
                                        _ => {
                                            dsu.union(m.index() as u32, o.index() as u32);
                                            found = true;
                                        }
                                    }
                                }
                            }
                        } else {
                            for &a in &anc {
                                for &o in &class_eff[a.index()] {
                                    if db.symbol(o).name == s.name {
                                        match (mine, sig[o.index()]) {
                                            (Some(a), Some(b)) if a != b => {
                                                if a.0 == b.0 {
                                                    arity_cands.push(o);
                                                }
                                            }
                                            _ => {
                                                dsu.union(m.index() as u32, o.index() as u32);
                                                found = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !found && s.flags.contains(SymbolFlags::OVERRIDE) {
                            for &o in &arity_cands {
                                dsu.union(m.index() as u32, o.index() as u32);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method => {}
                    _ => continue,
                }
                eff[m.index()] = declared || found;
                if eff[m.index()] {
                    eff_by_name.entry(s.name).or_default().push(m);
                    if s.kind == SymbolKind::Method {
                        class_eff[c.index()].push(m);
                    }
                }
            }
        }

        let mut fam_of_root = vec![u32::MAX; n];
        let mut fam_of: Vec<Option<FamilyId>> = vec![None; n];
        let mut nfam = 0usize;
        for i in 0..n {
            if eff[i] {
                stats.virtual_methods += 1;
                let r = dsu.find(i as u32) as usize;
                if fam_of_root[r] == u32::MAX {
                    fam_of_root[r] = nfam as u32;
                    nfam += 1;
                }
                fam_of[i] = Some(FamilyId::from_usize(fam_of_root[r] as usize));
            }
        }
        stats.families = nfam;

        // 4. Out-of-line definitions -> in-class declarations.
        let mut canonical: Vec<Option<SymbolId>> = vec![None; n];
        let mut claimed = vec![false; n];
        let mut scratch = OutOfLineScratch::default();
        for &(def, q) in db.out_of_line() {
            if db.symbol(def).kind.is_record() {
                continue;
            }
            let member = match_out_of_line(db, def, q, &mut scratch, |x| sig[x.index()], |m| claimed[m.index()]);
            match member {
                Some(m) => {
                    claimed[m.index()] = true;
                    canonical[def.index()] = Some(m);
                    fam_of[def.index()] = fam_of[m.index()];
                    stats.out_of_line_resolved += 1;
                }
                None => stats.out_of_line_unresolved += 1,
            }
        }

        let families = Csr::build(nfam, fam_of.iter().enumerate().filter_map(|(i, f)| f.map(|f| (f, SymbolId::from_usize(i)))));
        for (i, f) in fam_of.iter().enumerate() {
            db.symbol_mut(SymbolId::from_usize(i)).family = *f;
        }

        let defs = Csr::build(n, canonical.iter().enumerate().filter_map(|(i, c)| c.map(|c| (c, SymbolId::from_usize(i)))));
        let mut by_base_name: FxHashMap<NameId, Vec<SymbolId>> = FxHashMap::default();
        for e in db.bases() {
            let list = by_base_name.entry(e.base_name).or_default();
            if list.last() != Some(&e.derived) {
                list.push(e.derived);
            }
        }
        let mut ool_by_tail: FxHashMap<u64, Vec<(SymbolId, NameId)>> = FxHashMap::default();
        for &(def, q) in db.out_of_line() {
            if db.symbol(def).kind.is_record() {
                continue;
            }
            let qual = db.names.get(q);
            let last = qual.rsplit("::").next().unwrap_or(qual);
            ool_by_tail.entry(crate::base::hash::hash_bytes(last.as_bytes())).or_default().push((def, q));
        }
        Self {
            bases,
            derived,
            families,
            canonical,
            defs,
            bases_ovr: FxHashMap::default(),
            derived_ovr: FxHashMap::default(),
            defs_ovr: FxHashMap::default(),
            families_ovr: FxHashMap::default(),
            by_base_name,
            ool_by_tail,
            unresolved_base_records,
            next_family: nfam as u32,
            stats,
        }
    }

    /// Updates the hierarchy after the file whose symbols were `old` was
    /// tombstoned and re-merged as `new` (name/children indexes already
    /// patched). Only the classes related to the file's classes (its
    /// inheritance component) are recomputed, and out-of-line definitions are
    /// re-matched individually, so the cost does not depend on database size.
    pub fn patch(&mut self, db: &mut SymbolDb, old: std::ops::Range<usize>, new: std::ops::Range<usize>) {
        self.canonical.resize(db.len(), None);
        let records = |r: &std::ops::Range<usize>, db: &SymbolDb| -> Vec<SymbolId> {
            r.clone().map(SymbolId::from_usize).filter(|&s| db.symbol(s).kind.is_record()).collect()
        };
        let (old_recs, new_recs) = (records(&old, db), records(&new, db));
        let is_old_def = |h: &Self, m: SymbolId| h.canonical.get(m.index()).copied().flatten().is_some_and(|c| c != m);
        // Snapshot each old record's effective virtual methods before clearing `old`'s families.
        let mut old_rec_eff: Vec<Vec<(NameId, SymbolKind, Option<(u16, u32)>, FamilyId)>> = vec![Vec::new(); old_recs.len()];
        if !old_recs.is_empty() && old_recs.len() == new_recs.len() {
            for i in old.clone() {
                let sym = SymbolId::from_usize(i);
                if is_old_def(self, sym) {
                    continue;
                }
                let s = db.symbol(sym);
                if let (Some(p), Some(f)) = (s.parent, s.family)
                    && let Ok(idx) = old_recs.binary_search(&p)
                {
                    old_rec_eff[idx].push((s.name, s.kind, db.signature(sym).map(|sig| (sig.arity, sig.hash)), f));
                }
            }
        }
        let mut old_fams: FxHashSet<FamilyId> = FxHashSet::default();
        for i in old.clone() {
            let sym = SymbolId::from_usize(i);
            if let Some(m) = self.canonical[i].take() {
                self.defs_vec(m).retain(|&d| d != sym);
            }
            if let Some(f) = db.symbol_mut(sym).family.take() {
                old_fams.insert(f);
                self.families_vec(f).retain(|&d| d != sym);
            }
            for d in self.out_of_line_defs(sym).to_vec() {
                if let Some(f) = db.symbol_mut(d).family.take() {
                    old_fams.insert(f);
                    self.families_vec(f).retain(|&x| x != d);
                }
            }
        }
        if !old_recs.is_empty() || !new_recs.is_empty() {
            self.patch_classes(db, &old_recs, &new_recs, &new, &old_fams, &old_rec_eff);
        }
        let mut scratch = OutOfLineScratch::default();
        let first = db.out_of_line().partition_point(|e| e.0.index() < new.start);
        let added: Vec<(SymbolId, NameId)> = db.out_of_line()[first..].to_vec();
        for &(def, q) in &added {
            if db.symbol(def).kind.is_record() {
                continue;
            }
            let qual = db.names.get(q);
            let last = qual.rsplit("::").next().unwrap_or(qual);
            self.ool_by_tail.entry(crate::base::hash::hash_bytes(last.as_bytes())).or_default().push((def, q));
            self.match_def(db, def, q, &mut scratch);
        }
        // Definitions elsewhere whose class was replaced, or that can now find theirs.
        if !old_recs.is_empty() || !new_recs.is_empty() {
            let new_names: FxHashSet<NameId> = new_recs.iter().map(|&r| db.symbol(r).name).collect();
            let mut touch_hashes: FxHashSet<u64> = FxHashSet::default();
            for &r in old_recs.iter().chain(&new_recs) {
                touch_hashes.insert(crate::base::hash::hash_bytes(db.name(r).as_bytes()));
            }
            let mut relevant: FxHashMap<NameId, bool> = FxHashMap::default();
            let mut todo: Vec<(SymbolId, NameId)> = Vec::new();
            for h in touch_hashes {
                let Some(list) = self.ool_by_tail.get_mut(&h) else { continue };
                list.retain(|&(def, _)| !db.is_dead(def));
                for &(def, q) in list.iter() {
                    if def.index() >= new.start {
                        continue;
                    }
                    let need = match self.canonical[def.index()] {
                        Some(m) => db.is_dead(m),
                        None => *relevant.entry(q).or_insert_with(|| {
                            let qual = db.names.get(q);
                            db.names.lookup(qual.rsplit("::").next().unwrap_or(qual)).is_some_and(|n| new_names.contains(&n))
                        }),
                    };
                    if need {
                        todo.push((def, q));
                    }
                }
            }
            todo.sort_unstable_by_key(|&(def, _)| def);
            todo.dedup();
            for (def, q) in todo {
                self.canonical[def.index()] = None;
                if let Some(f) = db.symbol_mut(def).family.take() {
                    self.families_vec(f).retain(|&d| d != def);
                }
                self.match_def(db, def, q, &mut scratch);
            }
        }
    }

    fn match_def(&mut self, db: &mut SymbolDb, def: SymbolId, q: NameId, scratch: &mut OutOfLineScratch) {
        let found = match_out_of_line(db, def, q, scratch, |x| db.signature(x).map(|s| (s.arity, s.hash)), |m| !self.out_of_line_defs(m).is_empty());
        let Some(m) = found else { return };
        self.canonical[def.index()] = Some(m);
        self.defs_vec(m).push(def);
        let fam = db.symbol(m).family;
        db.symbol_mut(def).family = fam;
        if let Some(f) = fam {
            self.families_vec(f).push(def);
        }
    }

    fn defs_vec(&mut self, m: SymbolId) -> &mut Vec<SymbolId> {
        self.defs_ovr.entry(m).or_insert_with(|| self.defs.get(m).to_vec())
    }

    fn families_vec(&mut self, f: FamilyId) -> &mut Vec<SymbolId> {
        self.families_ovr.entry(f).or_insert_with(|| self.families.get(f).to_vec())
    }

    fn derived_vec(&mut self, b: SymbolId) -> &mut Vec<SymbolId> {
        self.derived_ovr.entry(b).or_insert_with(|| self.derived.get(b).to_vec())
    }

    /// Class edges, the component of related classes, and its families.
    fn patch_classes(
        &mut self,
        db: &mut SymbolDb,
        old_recs: &[SymbolId],
        new_recs: &[SymbolId],
        new: &std::ops::Range<usize>,
        old_fams: &FxHashSet<FamilyId>,
        old_rec_eff: &[Vec<(NameId, SymbolKind, Option<(u16, u32)>, FamilyId)>],
    ) {
        let live_rec = |db: &SymbolDb, c: SymbolId| !db.is_dead(c) && db.symbol(c).kind.is_record();
        let fresh_base_start = db.bases().partition_point(|e| e.derived.index() < new.start);
        for e in &db.bases()[fresh_base_start..] {
            if new.contains(&e.derived.index()) {
                let list = self.by_base_name.entry(e.base_name).or_default();
                if list.last() != Some(&e.derived) {
                    list.push(e.derived);
                }
            }
        }
        let old_rec_bases: Vec<Vec<SymbolId>> = old_recs.iter().map(|&r| self.bases(r).to_vec()).collect();
        let mut seeds: FxHashSet<SymbolId> = new_recs.iter().copied().collect();
        let mut down_seeds: FxHashSet<SymbolId> = new_recs.iter().copied().collect();
        let mut old_up_seeds: Vec<SymbolId> = Vec::new();
        let mut old_multi_base = false;
        for (idx, &r) in old_recs.iter().enumerate() {
            let ob = &old_rec_bases[idx];
            old_multi_base |= ob.len() > 1;
            for &b in ob {
                if !db.is_dead(b) {
                    self.derived_vec(b).retain(|&d| d != r);
                    old_up_seeds.push(b);
                    seeds.insert(b);
                }
            }
            for &d in self.derived(r) {
                down_seeds.insert(d);
                seeds.insert(d);
            }
            self.bases_ovr.insert(r, Vec::new());
            self.derived_ovr.insert(r, Vec::new());
            self.unresolved_base_records.remove(&r);
        }

        // Re-resolve only base specifiers that name a touched class or belong to a new class.
        let mut touched_names: FxHashSet<NameId> = FxHashSet::default();
        for &r in old_recs.iter().chain(new_recs) {
            touched_names.insert(db.symbol(r).name);
        }
        let mut cand_derived: Vec<SymbolId> = new_recs.to_vec();
        for &name in &touched_names {
            if let Some(list) = self.by_base_name.get_mut(&name) {
                list.retain(|&d| !db.is_dead(d));
                cand_derived.extend(list.iter().copied());
            }
        }
        cand_derived.sort_unstable();
        cand_derived.dedup();

        let mut chain = Vec::new();
        let mut updates: Vec<(usize, Option<SymbolId>)> = Vec::new();
        let mut changed: Vec<(SymbolId, usize, usize)> = Vec::new();
        let bases_slice = db.bases();
        for d in cand_derived {
            let lo = bases_slice.partition_point(|e| e.derived < d);
            let mut hi = lo;
            let fresh = new.contains(&d.index());
            let mut d_changed = fresh;
            while let Some(e) = bases_slice.get(hi).filter(|e| e.derived == d) {
                if fresh || e.base.is_some_and(|b| db.is_dead(b)) || touched_names.contains(&e.base_name) {
                    let r = resolve_base(db, e, &mut chain);
                    if fresh || r != e.base {
                        updates.push((hi, r));
                        d_changed = true;
                    }
                }
                hi += 1;
            }
            if d_changed {
                changed.push((d, lo, hi));
            }
        }
        for (i, r) in updates {
            db.bases_mut()[i].base = r;
        }
        let remap = |id: SymbolId| old_recs.binary_search(&id).map_or(id, |k| new_recs[k]);
        let mut external_edges_isomorphic = !old_recs.is_empty()
            && old_recs.len() == new_recs.len()
            && old_recs.iter().zip(new_recs).all(|(&o, &n)| db.symbol(o).name == db.symbol(n).name);
        for (d, lo, hi) in changed {
            let slice = &db.bases()[lo..hi];
            if slice.iter().any(|e| e.base.is_none()) {
                self.unresolved_base_records.insert(d);
            } else {
                self.unresolved_base_records.remove(&d);
            }
            let list: Vec<SymbolId> = slice.iter().filter_map(|e| e.base).collect();
            let ob = self.bases(d).to_vec();
            if !new.contains(&d.index()) && external_edges_isomorphic {
                external_edges_isomorphic &= ob.len() == list.len() && ob.iter().zip(&list).all(|(&o, &n)| remap(o) == n);
            }
            old_multi_base |= ob.len() > 1;
            for b in ob {
                if !db.is_dead(b) {
                    self.derived_vec(b).retain(|&x| x != d);
                    old_up_seeds.push(b);
                    seeds.insert(b);
                }
            }
            for &b in &list {
                self.derived_vec(b).push(d);
            }
            self.bases_ovr.insert(d, list);
            down_seeds.insert(d);
            seeds.insert(d);
        }

        if external_edges_isomorphic
            && (0..old_recs.len()).all(|k| {
                let nb = self.bases(new_recs[k]);
                old_rec_bases[k].len() == nb.len() && old_rec_bases[k].iter().zip(nb).all(|(&o, &n)| remap(o) == n)
            })
            && self.try_preserve_virtual_interface(db, new_recs, old_rec_eff)
        {
            return;
        }

        // Try downward-only recomputation first: if no ancestor family can split, only
        // `down` (classes derived from the edited ones) needs to be recomputed.
        let mut down: Vec<SymbolId> = Vec::new();
        let mut down_set: FxHashSet<SymbolId> = FxHashSet::default();
        let mut stack: Vec<SymbolId> = down_seeds.into_iter().filter(|&c| live_rec(db, c)).collect();
        while let Some(c) = stack.pop() {
            if !down_set.insert(c) {
                continue;
            }
            down.push(c);
            stack.extend(self.derived(c).iter().copied().filter(|&x| live_rec(db, x) && !down_set.contains(&x)));
        }
        down.sort_unstable();

        let mut up: Vec<SymbolId> = Vec::new();
        let mut up_set: FxHashSet<SymbolId> = FxHashSet::default();
        let mut up_stack: Vec<SymbolId> = down.iter().flat_map(|&c| self.bases(c).iter().copied()).filter(|&b| !down_set.contains(&b) && live_rec(db, b)).collect();
        while let Some(a) = up_stack.pop() {
            if !up_set.insert(a) {
                continue;
            }
            up.push(a);
            up_stack.extend(self.bases(a).iter().copied().filter(|&b| !down_set.contains(&b) && live_rec(db, b) && !up_set.contains(&b)));
        }

        let mut anc_all = up_set.clone();
        let mut old_stack: Vec<SymbolId> = old_up_seeds.into_iter().filter(|&b| !down_set.contains(&b) && live_rec(db, b)).collect();
        while let Some(a) = old_stack.pop() {
            if !anc_all.insert(a) {
                continue;
            }
            old_stack.extend(self.bases(a).iter().copied().filter(|&b| !down_set.contains(&b) && live_rec(db, b) && !anc_all.contains(&b)));
        }

        if self.can_patch_down(db, &down, &anc_all, old_fams, old_multi_base) && self.recompute_families_down(db, &down, &up) {
            return;
        }

        // Fallback: full undirected connected component.
        let mut comp: Vec<SymbolId> = Vec::new();
        let mut seen: FxHashSet<SymbolId> = FxHashSet::default();
        let mut stack: Vec<SymbolId> = seeds.into_iter().filter(|&c| live_rec(db, c)).collect();
        while let Some(c) = stack.pop() {
            if !seen.insert(c) {
                continue;
            }
            comp.push(c);
            stack.extend(self.bases(c).iter().chain(self.derived(c)).copied().filter(|&x| live_rec(db, x) && !seen.contains(&x)));
        }
        comp.sort_unstable();
        self.recompute_families(db, &comp);
    }

    /// When `new_recs` have the exact same effective virtual methods and bases as
    /// `old_recs`, transfers each `FamilyId` in place without visiting subclasses.
    fn try_preserve_virtual_interface(
        &mut self,
        db: &mut SymbolDb,
        new_recs: &[SymbolId],
        old_rec_eff: &[Vec<(NameId, SymbolKind, Option<(u16, u32)>, FamilyId)>],
    ) -> bool {
        let is_def = |h: &Self, m: SymbolId| h.canonical.get(m.index()).copied().flatten().is_some_and(|c| c != m);
        let live_rec = |db: &SymbolDb, c: SymbolId| !db.is_dead(c) && db.symbol(c).kind.is_record();
        let new_set: FxHashSet<SymbolId> = new_recs.iter().copied().collect();
        let mut up: Vec<SymbolId> = Vec::new();
        let mut up_set: FxHashSet<SymbolId> = FxHashSet::default();
        let mut up_stack: Vec<SymbolId> = new_recs.iter().flat_map(|&c| self.bases(c).iter().copied()).filter(|&b| !new_set.contains(&b) && live_rec(db, b)).collect();
        while let Some(a) = up_stack.pop() {
            if !up_set.insert(a) {
                continue;
            }
            up.push(a);
            up_stack.extend(self.bases(a).iter().copied().filter(|&b| !new_set.contains(&b) && live_rec(db, b) && !up_set.contains(&b)));
        }

        let mut indeg: FxHashMap<SymbolId, u32> = new_recs
            .iter()
            .map(|&c| (c, self.bases(c).iter().filter(|b| new_set.contains(b)).count() as u32))
            .collect();
        let mut order: Vec<SymbolId> = new_recs.iter().copied().filter(|c| indeg[c] == 0).collect();
        let mut head = 0;
        while head < order.len() {
            let c = order[head];
            head += 1;
            for &d in self.derived(c) {
                if let Some(x) = indeg.get_mut(&d)
                    && *x > 0
                {
                    *x -= 1;
                    if *x == 0 {
                        order.push(d);
                    }
                }
            }
        }
        if order.len() < new_recs.len() {
            return false;
        }

        let mut dtor_of: FxHashMap<SymbolId, SymbolId> = FxHashMap::default();
        let mut eff: FxHashSet<SymbolId> = FxHashSet::default();
        let mut eff_by_name: FxHashMap<NameId, Vec<SymbolId>> = FxHashMap::default();
        for &a in &up {
            for &m in db.children(a) {
                if is_def(self, m) {
                    continue;
                }
                let s = db.symbol(m);
                if s.kind == SymbolKind::Destructor {
                    dtor_of.entry(a).or_insert(m);
                }
                if s.family.is_some() {
                    eff.insert(m);
                    if s.kind == SymbolKind::Method {
                        eff_by_name.entry(s.name).or_default().push(m);
                    }
                }
            }
        }
        for &c in new_recs {
            if let Some(&d) = db.children(c).iter().find(|&&m| !is_def(self, m) && db.symbol(m).kind == SymbolKind::Destructor) {
                dtor_of.insert(c, d);
            }
        }

        let mut assignments: Vec<(SymbolId, FamilyId)> = Vec::new();
        let (mut anc, mut anc_set, mut stack) = (Vec::<SymbolId>::new(), FxHashSet::<SymbolId>::default(), Vec::<SymbolId>::new());
        for &c in &order {
            let idx = new_recs.binary_search(&c).unwrap();
            anc.clear();
            anc_set.clear();
            stack.clear();
            anc_set.insert(c);
            stack.push(c);
            while let Some(x) = stack.pop() {
                for &b in self.bases(x) {
                    if anc_set.insert(b) {
                        anc.push(b);
                        stack.push(b);
                    }
                }
            }
            let mut cur_eff = Vec::new();
            for &m in db.children(c) {
                let s = db.symbol(m);
                if is_def(self, m) || s.flags.contains(SymbolFlags::STATIC) {
                    continue;
                }
                let declared = s.flags.is_virtual_like();
                let mut found = false;
                let sig = db.signature(m).map(|sig| (sig.arity, sig.hash));
                match s.kind {
                    SymbolKind::Destructor => {
                        found = anc.iter().any(|a| dtor_of.get(a).is_some_and(|d| eff.contains(d)));
                    }
                    SymbolKind::Method if !anc.is_empty() => {
                        let mut arity_hit = false;
                        for &o in eff_by_name.get(&s.name).map_or(&[][..], |v| &v[..]) {
                            let os = db.symbol(o);
                            if os.kind == SymbolKind::Method
                                && let Some(p) = os.parent
                                && p != c
                                && anc_set.contains(&p)
                            {
                                match (sig, db.signature(o).map(|s| (s.arity, s.hash))) {
                                    (Some(a), Some(b)) if a != b => arity_hit |= a.0 == b.0,
                                    _ => found = true,
                                }
                            }
                        }
                        if !found && s.flags.contains(SymbolFlags::OVERRIDE) {
                            found = arity_hit;
                        }
                    }
                    SymbolKind::Method => {}
                    _ => continue,
                }
                if declared || found {
                    eff.insert(m);
                    eff_by_name.entry(s.name).or_default().push(m);
                    cur_eff.push((m, s.name, s.kind, sig));
                }
            }
            let want = &old_rec_eff[idx];
            if cur_eff.len() != want.len() || cur_eff.iter().zip(want).any(|(&(_, n, k, s), &(wn, wk, ws, _))| (n, k, s) != (wn, wk, ws)) {
                return false;
            }
            for (&(m, ..), &(.., f)) in cur_eff.iter().zip(want) {
                assignments.push((m, f));
            }
        }

        for (m, f) in assignments {
            db.symbol_mut(m).family = Some(f);
            self.families_vec(f).push(m);
        }
        true
    }

    /// True when no family in `anc_all` could have been bridged by `old` or `down`
    /// and then split when `old` or `down` changes.
    fn can_patch_down(&self, db: &SymbolDb, down: &[SymbolId], anc_all: &FxHashSet<SymbolId>, old_fams: &FxHashSet<FamilyId>, old_multi_base: bool) -> bool {
        if old_multi_base {
            return false;
        }
        if down.iter().any(|&c| self.bases(c).len() > 1) || anc_all.iter().any(|&a| self.bases(a).len() > 1) {
            return false;
        }
        let is_def = |m: SymbolId| self.canonical.get(m.index()).copied().flatten().is_some_and(|c| c != m);
        let mut touched: FxHashSet<FamilyId> = old_fams.clone();
        for &c in down {
            for &m in db.children(c) {
                if !is_def(m)
                    && let Some(f) = db.symbol(m).family
                {
                    touched.insert(f);
                }
            }
        }
        if touched.is_empty() {
            return true;
        }
        // Under single inheritance, a family in `anc_all` can only split if an ancestor had two
        // methods in the same family or two ancestor methods in the family had different signatures.
        let mut fam_sig: FxHashMap<FamilyId, (SymbolKind, Option<(u16, u32)>)> = FxHashMap::default();
        for &a in anc_all {
            let mut seen_in_class: FxHashSet<FamilyId> = FxHashSet::default();
            for &m in db.children(a) {
                if is_def(m) {
                    continue;
                }
                let Some(f) = db.symbol(m).family.filter(|f| touched.contains(f)) else { continue };
                if !seen_in_class.insert(f) {
                    return false;
                }
                let sig = (db.symbol(m).kind, db.signature(m).map(|s| (s.arity, s.hash)));
                if let Some(&prev) = fam_sig.get(&f)
                    && prev.0 == SymbolKind::Method
                    && prev != sig
                {
                    return false;
                }
                fam_sig.insert(f, sig);
            }
        }
        true
    }

    /// Recomputes virtual families for `down` (closed under `derived`), treating
    /// `up` (strict ancestors of `down`) as read-only roots.
    fn recompute_families_down(&mut self, db: &mut SymbolDb, down: &[SymbolId], up: &[SymbolId]) -> bool {
        if down.is_empty() {
            return true;
        }
        let is_def = |h: &Self, m: SymbolId| h.canonical.get(m.index()).copied().flatten().is_some_and(|c| c != m);
        let down_set: FxHashSet<SymbolId> = down.iter().copied().collect();
        let mut indeg: FxHashMap<SymbolId, u32> = down
            .iter()
            .map(|&c| (c, self.bases(c).iter().filter(|b| down_set.contains(b)).count() as u32))
            .collect();
        let mut order: Vec<SymbolId> = down.iter().copied().filter(|c| indeg[c] == 0).collect();
        let mut head = 0;
        while head < order.len() {
            let c = order[head];
            head += 1;
            for &d in self.derived(c) {
                if let Some(x) = indeg.get_mut(&d)
                    && *x > 0
                {
                    *x -= 1;
                    if *x == 0 {
                        order.push(d);
                    }
                }
            }
        }
        if order.len() < down.len() {
            let done: FxHashSet<SymbolId> = order.iter().copied().collect();
            order.extend(down.iter().copied().filter(|c| !done.contains(c)));
        }

        let mut dtor_of: FxHashMap<SymbolId, SymbolId> = FxHashMap::default();
        let mut dsu = MapDsu::default();
        let mut eff: FxHashSet<SymbolId> = FxHashSet::default();
        let mut eff_by_name: FxHashMap<NameId, Vec<SymbolId>> = FxHashMap::default();
        for &a in up {
            for &m in db.children(a) {
                if is_def(self, m) {
                    continue;
                }
                let s = db.symbol(m);
                if s.kind == SymbolKind::Destructor {
                    dtor_of.entry(a).or_insert(m);
                }
                if s.family.is_some() {
                    eff.insert(m);
                    if s.kind == SymbolKind::Method {
                        eff_by_name.entry(s.name).or_default().push(m);
                    }
                }
            }
        }
        for &c in down {
            if let Some(&d) = db.children(c).iter().find(|&&m| !is_def(self, m) && db.symbol(m).kind == SymbolKind::Destructor) {
                dtor_of.insert(c, d);
            }
        }

        let mut down_eff: Vec<SymbolId> = Vec::new();
        let (mut anc, mut anc_set, mut stack) = (Vec::<SymbolId>::new(), FxHashSet::<SymbolId>::default(), Vec::<SymbolId>::new());
        let mut arity_cands: Vec<SymbolId> = Vec::new();
        for &c in &order {
            anc.clear();
            anc_set.clear();
            stack.clear();
            anc_set.insert(c);
            stack.push(c);
            while let Some(x) = stack.pop() {
                for &b in self.bases(x) {
                    if anc_set.insert(b) {
                        anc.push(b);
                        stack.push(b);
                    }
                }
            }
            for &m in db.children(c) {
                let s = db.symbol(m);
                if is_def(self, m) || s.flags.contains(SymbolFlags::STATIC) {
                    continue;
                }
                let declared = s.flags.is_virtual_like();
                let mut found = false;
                match s.kind {
                    SymbolKind::Destructor => {
                        for a in &anc {
                            if let Some(&d) = dtor_of.get(a)
                                && eff.contains(&d)
                            {
                                dsu.union(m, d);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method if !anc.is_empty() => {
                        arity_cands.clear();
                        let mine = db.signature(m).map(|s| (s.arity, s.hash));
                        for &o in eff_by_name.get(&s.name).map_or(&[][..], |v| &v[..]) {
                            let os = db.symbol(o);
                            if os.kind == SymbolKind::Method
                                && let Some(p) = os.parent
                                && p != c
                                && anc_set.contains(&p)
                            {
                                match (mine, db.signature(o).map(|s| (s.arity, s.hash))) {
                                    (Some(a), Some(b)) if a != b => {
                                        if a.0 == b.0 {
                                            arity_cands.push(o);
                                        }
                                    }
                                    _ => {
                                        dsu.union(m, o);
                                        found = true;
                                    }
                                }
                            }
                        }
                        if !found && s.flags.contains(SymbolFlags::OVERRIDE) {
                            for &o in &arity_cands {
                                dsu.union(m, o);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method => {}
                    _ => continue,
                }
                if declared || found {
                    eff.insert(m);
                    down_eff.push(m);
                    eff_by_name.entry(s.name).or_default().push(m);
                }
            }
        }

        let mut root_up_fam: FxHashMap<SymbolId, FamilyId> = FxHashMap::default();
        for &a in up {
            for &m in db.children(a) {
                if !is_def(self, m)
                    && let Some(f) = db.symbol(m).family
                {
                    let r = dsu.find(m);
                    if let Some(&prev) = root_up_fam.get(&r)
                        && prev != f
                    {
                        return false;
                    }
                    root_up_fam.insert(r, f);
                }
            }
        }

        let members: Vec<SymbolId> = down.iter().flat_map(|&c| db.children(c).iter().copied()).collect();
        for m in members {
            if is_def(self, m) {
                continue;
            }
            if let Some(f) = db.symbol_mut(m).family.take() {
                self.families_vec(f).retain(|&x| x != m);
                for d in self.out_of_line_defs(m).to_vec() {
                    db.symbol_mut(d).family = None;
                    self.families_vec(f).retain(|&x| x != d);
                }
            }
        }

        down_eff.sort_unstable();
        let mut fam_of_root: FxHashMap<SymbolId, FamilyId> = root_up_fam;
        for m in down_eff {
            let root = dsu.find(m);
            let f = *fam_of_root.entry(root).or_insert_with(|| {
                self.next_family += 1;
                FamilyId::from_usize(self.next_family as usize - 1)
            });
            db.symbol_mut(m).family = Some(f);
            self.families_vec(f).push(m);
            for d in self.out_of_line_defs(m).to_vec() {
                db.symbol_mut(d).family = Some(f);
                self.families_vec(f).push(d);
            }
        }
        true
    }

    /// Redoes the virtual families of `comp`, a set of classes closed under
    /// bases and derived classes (the same algorithm as [`Self::build`]).
    fn recompute_families(&mut self, db: &mut SymbolDb, comp: &[SymbolId]) {
        let members: Vec<SymbolId> = comp.iter().flat_map(|&c| db.children(c).iter().copied()).collect();
        // Definitions attached to a declaration elsewhere take its family; they are not members here.
        let is_def = |h: &Self, m: SymbolId| h.canonical.get(m.index()).copied().flatten().is_some_and(|c| c != m);
        let members: Vec<SymbolId> = members.into_iter().filter(|&m| !is_def(self, m)).collect();
        for &m in &members {
            if let Some(f) = db.symbol(m).family {
                self.families_ovr.insert(f, Vec::new());
                db.symbol_mut(m).family = None;
                for d in self.out_of_line_defs(m).to_vec() {
                    db.symbol_mut(d).family = None;
                }
            }
        }

        let mut indeg: FxHashMap<SymbolId, u32> = comp.iter().map(|&c| (c, self.bases(c).len() as u32)).collect();
        let mut order: Vec<SymbolId> = comp.iter().copied().filter(|c| indeg[c] == 0).collect();
        let mut head = 0;
        while head < order.len() {
            let c = order[head];
            head += 1;
            for &d in self.derived(c) {
                if let Some(x) = indeg.get_mut(&d)
                    && *x > 0
                {
                    *x -= 1;
                    if *x == 0 {
                        order.push(d);
                    }
                }
            }
        }
        if order.len() < comp.len() {
            let done: FxHashSet<SymbolId> = order.iter().copied().collect();
            order.extend(comp.iter().copied().filter(|c| !done.contains(c)));
        }

        let mut dtor_of: FxHashMap<SymbolId, SymbolId> = FxHashMap::default();
        for &c in comp {
            if let Some(&d) = db.children(c).iter().find(|&&m| db.symbol(m).kind == SymbolKind::Destructor) {
                dtor_of.insert(c, d);
            }
        }
        let mut dsu = MapDsu::default();
        let mut eff: FxHashSet<SymbolId> = FxHashSet::default();
        let mut eff_by_name: FxHashMap<NameId, Vec<SymbolId>> = FxHashMap::default();
        let (mut anc, mut anc_set, mut stack) = (Vec::<SymbolId>::new(), FxHashSet::<SymbolId>::default(), Vec::<SymbolId>::new());
        let mut arity_cands: Vec<SymbolId> = Vec::new();
        for &c in &order {
            anc.clear();
            anc_set.clear();
            stack.clear();
            anc_set.insert(c);
            stack.push(c);
            while let Some(x) = stack.pop() {
                for &b in self.bases(x) {
                    if anc_set.insert(b) {
                        anc.push(b);
                        stack.push(b);
                    }
                }
            }
            for &m in db.children(c) {
                let s = db.symbol(m);
                if is_def(self, m) {
                    continue;
                }
                if s.flags.contains(SymbolFlags::STATIC) {
                    continue;
                }
                let declared = s.flags.is_virtual_like();
                let mut found = false;
                match s.kind {
                    SymbolKind::Destructor => {
                        for a in &anc {
                            if let Some(&d) = dtor_of.get(a)
                                && eff.contains(&d)
                            {
                                dsu.union(m, d);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method if !anc.is_empty() => {
                        arity_cands.clear();
                        let mine = db.signature(m).map(|s| (s.arity, s.hash));
                        for &o in eff_by_name.get(&s.name).map_or(&[][..], |v| &v[..]) {
                            let os = db.symbol(o);
                            if os.kind == SymbolKind::Method
                                && let Some(p) = os.parent
                                && p != c
                                && anc_set.contains(&p)
                            {
                                match (mine, db.signature(o).map(|s| (s.arity, s.hash))) {
                                    (Some(a), Some(b)) if a != b => {
                                        if a.0 == b.0 {
                                            arity_cands.push(o);
                                        }
                                    }
                                    _ => {
                                        dsu.union(m, o);
                                        found = true;
                                    }
                                }
                            }
                        }
                        if !found && s.flags.contains(SymbolFlags::OVERRIDE) {
                            for &o in &arity_cands {
                                dsu.union(m, o);
                                found = true;
                            }
                        }
                    }
                    SymbolKind::Method => {}
                    _ => continue,
                }
                if declared || found {
                    eff.insert(m);
                    eff_by_name.entry(s.name).or_default().push(m);
                }
            }
        }

        let mut eff: Vec<SymbolId> = eff.into_iter().collect();
        eff.sort_unstable();
        let mut fam_of_root: FxHashMap<SymbolId, FamilyId> = FxHashMap::default();
        for m in eff {
            let root = dsu.find(m);
            let f = *fam_of_root.entry(root).or_insert_with(|| {
                self.next_family += 1;
                FamilyId::from_usize(self.next_family as usize - 1)
            });
            db.symbol_mut(m).family = Some(f);
            self.families_ovr.entry(f).or_default().push(m);
            for d in self.out_of_line_defs(m).to_vec() {
                db.symbol_mut(d).family = Some(f);
                self.families_ovr.entry(f).or_default().push(d);
            }
        }
    }

    /// Out-of-line definitions of the in-class declaration `decl`.
    pub fn out_of_line_defs(&self, decl: SymbolId) -> &[SymbolId] {
        match self.defs_ovr.get(&decl) {
            Some(l) => l,
            None => self.defs.get(decl),
        }
    }

    /// Direct, resolved base classes.
    pub fn bases(&self, class: SymbolId) -> &[SymbolId] {
        match self.bases_ovr.get(&class) {
            Some(l) => l,
            None => self.bases.get(class),
        }
    }

    /// Direct derived classes.
    pub fn derived(&self, class: SymbolId) -> &[SymbolId] {
        match self.derived_ovr.get(&class) {
            Some(l) => l,
            None => self.derived.get(class),
        }
    }

    fn closure(&self, down: bool, start: SymbolId, out: &mut Vec<SymbolId>) {
        let step = |x| if down { self.derived(x) } else { self.bases(x) };
        let from = out.len();
        let mut seen: FxHashSet<SymbolId> = FxHashSet::default();
        seen.insert(start);
        let mut i = from;
        out.extend(step(start).iter().copied().filter(|&x| seen.insert(x)));
        while i < out.len() {
            let x = out[i];
            i += 1;
            for &y in step(x) {
                if seen.insert(y) {
                    out.push(y);
                }
            }
        }
    }

    /// Appends every transitive base of `class` (nearest first) to `out`.
    pub fn all_bases(&self, class: SymbolId, out: &mut Vec<SymbolId>) {
        self.closure(false, class, out);
    }

    /// Appends every transitive derived class of `class` to `out`.
    pub fn all_derived(&self, class: SymbolId, out: &mut Vec<SymbolId>) {
        self.closure(true, class, out);
    }

    /// True if `derived` is `base` or inherits from it.
    pub fn is_a(&self, derived: SymbolId, base: SymbolId) -> bool {
        if derived == base {
            return true;
        }
        let mut v = Vec::new();
        self.all_bases(derived, &mut v);
        v.contains(&base)
    }

    /// Every method in the same virtual family as `m` (including `m` and its
    /// out-of-line definitions). Empty if `m` is not virtual. O(1).
    pub fn family_members(&self, db: &SymbolDb, m: SymbolId) -> &[SymbolId] {
        db.symbol(m).family.map_or(&[], |f| self.family(f))
    }

    pub fn family(&self, family: FamilyId) -> &[SymbolId] {
        match self.families_ovr.get(&family) {
            Some(l) => l,
            None => self.families.get(family),
        }
    }

    /// For an out-of-line definition, the in-class declaration; otherwise `sym`.
    pub fn canonical(&self, sym: SymbolId) -> SymbolId {
        self.canonical.get(sym.index()).copied().flatten().unwrap_or(sym)
    }

    /// Methods of strict base classes that `m` overrides (same family).
    pub fn overridden(&self, db: &SymbolDb, m: SymbolId, out: &mut Vec<SymbolId>) {
        let Some(class) = db.symbol(self.canonical(m)).parent else { return };
        let mut anc = Vec::new();
        self.all_bases(class, &mut anc);
        out.extend(self.family_members(db, m).iter().copied().filter(|&x| {
            let p = db.symbol(self.canonical(x)).parent;
            x != m && p.is_some_and(|p| anc.contains(&p))
        }));
    }

    /// Methods of strict derived classes that override `m` (same family).
    pub fn overriders(&self, db: &SymbolDb, m: SymbolId, out: &mut Vec<SymbolId>) {
        let Some(class) = db.symbol(self.canonical(m)).parent else { return };
        let mut des = Vec::new();
        self.all_derived(class, &mut des);
        out.extend(self.family_members(db, m).iter().copied().filter(|&x| {
            let p = db.symbol(self.canonical(x)).parent;
            x != m && p.is_some_and(|p| des.contains(&p))
        }));
    }
}
