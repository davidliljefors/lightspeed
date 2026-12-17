//! Flat symbol database: contiguous vectors, typed IDs, CSR side indexes.
//!
//! Symbols are 32-byte `Copy` records in one `IndexVec`; relations (parent,
//! bases, virtual family) are IDs rather than pointers. Side indexes
//! ([`SymbolDb::rebuild_indexes`]) are O(n) rebuilds and are stale after any
//! insertion until rebuilt (the workspace index patches them per file on edits).

use crate::base::csr::Csr;
use crate::base::ids::{Idx, IndexVec};
use crate::base::interner::Interner;
use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt;
use std::ops::{BitOr, BitOrAssign};

crate::define_id!(
    /// Index into [`SymbolDb`]'s symbol array.
    pub SymbolId
);
crate::define_id!(
    /// Interned identifier text.
    pub NameId
);
crate::define_id!(
    /// Interned file path.
    pub FileId
);
crate::define_id!(
    /// A group of virtual methods that override one another.
    pub FamilyId
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SymbolKind {
    Namespace,
    Class,
    Struct,
    Union,
    Enum,
    EnumConstant,
    Function,
    Method,
    Constructor,
    Destructor,
    Field,
    Variable,
    TypeAlias,
    Macro,
}

impl SymbolKind {
    pub const ALL: [Self; 14] = [
        Self::Namespace,
        Self::Class,
        Self::Struct,
        Self::Union,
        Self::Enum,
        Self::EnumConstant,
        Self::Function,
        Self::Method,
        Self::Constructor,
        Self::Destructor,
        Self::Field,
        Self::Variable,
        Self::TypeAlias,
        Self::Macro,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.get(v as usize).copied()
    }

    /// Class-like types that can have bases and members.
    pub fn is_record(self) -> bool {
        matches!(self, Self::Class | Self::Struct | Self::Union)
    }

    pub fn is_type(self) -> bool {
        self.is_record() || matches!(self, Self::Enum | Self::TypeAlias)
    }

    /// Kinds that contain child symbols.
    pub fn is_scope(self) -> bool {
        self.is_record() || matches!(self, Self::Namespace | Self::Enum)
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Method | Self::Constructor | Self::Destructor)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Access {
    #[default]
    Public,
    Protected,
    Private,
}

impl Access {
    pub fn from_u8(v: u8) -> Option<Self> {
        [Self::Public, Self::Protected, Self::Private].get(v as usize).copied()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SymbolFlags(u16);

impl SymbolFlags {
    pub const EMPTY: Self = Self(0);
    pub const VIRTUAL: Self = Self(1 << 0);
    pub const OVERRIDE: Self = Self(1 << 1);
    pub const FINAL: Self = Self(1 << 2);
    pub const PURE: Self = Self(1 << 3);
    pub const STATIC: Self = Self(1 << 4);
    pub const CONST: Self = Self(1 << 5);
    /// Has a body / full definition (as opposed to a forward declaration).
    pub const DEFINITION: Self = Self(1 << 6);
    pub const INLINE: Self = Self(1 << 7);
    pub const EXPLICIT: Self = Self(1 << 8);
    pub const TEMPLATE: Self = Self(1 << 9);
    pub const DELETED: Self = Self(1 << 10);
    pub const DEFAULTED: Self = Self(1 << 11);
    /// Tombstone: the symbol's file was re-indexed. Never persisted.
    pub const SCOPED: Self = Self(1 << 12);
    /// Tombstone: the symbol's file was re-indexed. Never persisted.
    pub const DEAD: Self = Self(1 << 13);
    /// Explicit or partial specialization (`struct X<int>`, `struct X<T*>`) of a template.
    pub const SPECIALIZATION: Self = Self(1 << 14);
    /// Declared inside an unnamed namespace: internal linkage, visible to one translation unit only.
    pub const INTERNAL: Self = Self(1 << 15);

    const NAMES: [(Self, &'static str); 16] = [
        (Self::VIRTUAL, "VIRTUAL"),
        (Self::OVERRIDE, "OVERRIDE"),
        (Self::FINAL, "FINAL"),
        (Self::PURE, "PURE"),
        (Self::STATIC, "STATIC"),
        (Self::CONST, "CONST"),
        (Self::DEFINITION, "DEFINITION"),
        (Self::INLINE, "INLINE"),
        (Self::EXPLICIT, "EXPLICIT"),
        (Self::TEMPLATE, "TEMPLATE"),
        (Self::DELETED, "DELETED"),
        (Self::DEFAULTED, "DEFAULTED"),
        (Self::SCOPED, "SCOPED"),
        (Self::DEAD, "DEAD"),
        (Self::SPECIALIZATION, "SPECIALIZATION"),
        (Self::INTERNAL, "INTERNAL"),
    ];

    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Unknown bits are dropped.
    pub const fn from_bits_truncate(bits: u16) -> Self {
        Self(bits & (((1 << 13) - 1) | (1 << 14) | (1 << 15)))
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Takes part in virtual dispatch (declared `virtual` or `override`).
    #[inline]
    pub const fn is_virtual_like(self) -> bool {
        self.intersects(Self(Self::VIRTUAL.0 | Self::OVERRIDE.0))
    }
}

impl BitOr for SymbolFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for SymbolFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl fmt::Debug for SymbolFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (flag, name) in Self::NAMES {
            if self.contains(flag) {
                if !first {
                    f.write_str(" | ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if first {
            f.write_str("EMPTY")?;
        }
        Ok(())
    }
}

/// One declaration. `name_offset` is where the identifier starts in `file`; its
/// length is the interned name's length. `extent_*` covers the whole declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: NameId,
    /// Enclosing scope. Invariant: always an earlier symbol (`parent < self`),
    /// so parent chains are acyclic; the cache decoder enforces this.
    pub parent: Option<SymbolId>,
    pub family: Option<FamilyId>,
    pub file: FileId,
    pub name_offset: u32,
    pub extent_start: u32,
    pub extent_end: u32,
    pub kind: SymbolKind,
    pub access: Access,
    pub flags: SymbolFlags,
}

const _: () = assert!(size_of::<Symbol>() == 32);

impl Symbol {
    /// A symbol whose extent is just its name; refine with the `with_*` methods.
    pub fn new(name: NameId, kind: SymbolKind, file: FileId, name_offset: u32) -> Self {
        Self {
            name,
            parent: None,
            family: None,
            file,
            name_offset,
            extent_start: name_offset,
            extent_end: name_offset,
            kind,
            access: Access::Public,
            flags: SymbolFlags::EMPTY,
        }
    }

    pub fn with_parent(mut self, parent: Option<SymbolId>) -> Self {
        self.parent = parent;
        self
    }

    pub fn with_extent(mut self, start: u32, end: u32) -> Self {
        self.extent_start = start;
        self.extent_end = end;
        self
    }

    pub fn with_flags(mut self, flags: SymbolFlags) -> Self {
        self.flags = flags;
        self
    }

    pub fn with_access(mut self, access: Access) -> Self {
        self.access = access;
        self
    }
}

/// Cheap overload discriminator for a callable: parameter count plus a hash of
/// the parameter types (names and default values ignored, `const` on the
/// method included). Equal hashes are treated as the same overload; equal
/// arity with different hashes is a weaker match (typedef spellings differ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature {
    pub symbol: SymbolId,
    pub arity: u16,
    pub hash: u32,
}

/// `derived : [virtual] access base`. `base` is filled in by name resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseEdge {
    pub derived: SymbolId,
    pub base_name: NameId,
    /// Written qualifier: `A::B` for `A::B::Base`, empty for `::Base`.
    pub qual: Option<NameId>,
    pub base: Option<SymbolId>,
    pub access: Access,
    pub is_virtual: bool,
}

/// Interned file paths plus per-file content hashes (for shard-cache validation).
#[derive(Default)]
pub struct FileTable {
    paths: Interner<FileId>,
    hashes: IndexVec<FileId, u64>,
}

impl FileTable {
    pub fn intern(&mut self, path: &str) -> FileId {
        let (id, new) = self.paths.intern_new(path);
        if new {
            self.hashes.push(0);
        }
        id
    }

    pub fn lookup(&self, path: &str) -> Option<FileId> {
        self.paths.lookup(path)
    }

    pub fn path(&self, id: FileId) -> &str {
        self.paths.get(id)
    }

    pub fn content_hash(&self, id: FileId) -> u64 {
        self.hashes[id]
    }

    pub fn set_content_hash(&mut self, id: FileId, hash: u64) {
        self.hashes[id] = hash;
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn ids(&self) -> impl ExactSizeIterator<Item = FileId> + Clone {
        self.hashes.ids()
    }
}

#[derive(Default)]
pub struct SymbolDb {
    pub names: Interner<NameId>,
    pub files: FileTable,
    symbols: IndexVec<SymbolId, Symbol>,
    bases: Vec<BaseEdge>,
    /// `(definition, qualifier)` for `void A::B::f() {}`-style definitions;
    /// the qualifier is the interned text `A::B`.
    out_of_line: Vec<(SymbolId, NameId)>,
    /// Sorted by symbol (callables only).
    sigs: Vec<Signature>,
    /// Sorted list of symbols whose identifier came from macro expansion.
    macro_names: Vec<SymbolId>,
    /// Sorted `(symbol, args_text)` for macro-generated template specializations (`X<Args>`).
    macro_spec_args: Vec<(SymbolId, NameId)>,
    /// Sorted `(symbol, type_text)` for macro-generated functions/methods/fields/variables.
    macro_return_types: Vec<(SymbolId, NameId)>,
    /// Sorted list of `Class`/`Struct`/`Union` definitions whose member list may be incomplete.
    incomplete_records: Vec<SymbolId>,
    by_name: Csr<NameId, SymbolId>,
    children: Csr<SymbolId, SymbolId>,
    /// Lists that replace the CSR bucket of a name / parent touched by
    /// [`Self::patch_indexes`] since the last full rebuild.
    by_name_ovr: FxHashMap<NameId, Vec<SymbolId>>,
    children_ovr: FxHashMap<SymbolId, Vec<SymbolId>>,
    indexed_symbols: usize,
}

impl fmt::Debug for SymbolDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SymbolDb")
            .field("symbols", &self.symbols.len())
            .field("names", &self.names.len())
            .field("files", &self.files.len())
            .field("bases", &self.bases.len())
            .finish()
    }
}

impl SymbolDb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Approximate heap bytes per table: `(label, bytes)`.
    pub fn heap_breakdown(&self) -> Vec<(&'static str, usize)> {
        let cap = |n: usize, sz: usize| n * sz;
        vec![
            ("names", self.names.heap_bytes()),
            ("file paths", self.files.paths.heap_bytes() + self.files.hashes.heap_bytes()),
            ("symbols", self.symbols.heap_bytes()),
            ("bases/out-of-line/sigs", cap(self.bases.capacity(), std::mem::size_of::<BaseEdge>()) + cap(self.out_of_line.capacity(), 8) + cap(self.sigs.capacity(), std::mem::size_of::<Signature>()) + cap(self.macro_names.capacity(), 4) + cap(self.macro_spec_args.capacity(), 8) + cap(self.macro_return_types.capacity(), 8) + cap(self.incomplete_records.capacity(), 4)),
            ("by_name+children", self.by_name.heap_bytes() + self.children.heap_bytes()),
        ]
    }

    pub fn heap_bytes(&self) -> usize {
        self.heap_breakdown().iter().map(|e| e.1).sum()
    }

    pub fn intern(&mut self, name: &str) -> NameId {
        self.names.intern(name)
    }

    #[inline]
    pub fn add_symbol(&mut self, symbol: Symbol) -> SymbolId {
        self.symbols.push(symbol)
    }

    pub fn add_base(&mut self, edge: BaseEdge) {
        self.bases.push(edge);
    }

    pub fn add_out_of_line(&mut self, symbol: SymbolId, qualifier: NameId) {
        self.out_of_line.push((symbol, qualifier));
    }

    pub fn out_of_line(&self) -> &[(SymbolId, NameId)] {
        &self.out_of_line
    }

    /// Signatures must be added in increasing symbol order.
    pub fn add_signature(&mut self, sig: Signature) {
        debug_assert!(self.sigs.last().is_none_or(|l| l.symbol < sig.symbol));
        self.sigs.push(sig);
    }

    pub fn signatures(&self) -> &[Signature] {
        &self.sigs
    }

    /// Marks `symbol` as having a macro-originated identifier (added in increasing symbol order).
    pub fn mark_macro_name(&mut self, symbol: SymbolId) {
        debug_assert!(self.macro_names.last().is_none_or(|&l| l < symbol));
        self.macro_names.push(symbol);
    }

    pub fn is_macro_name(&self, symbol: SymbolId) -> bool {
        self.macro_names.binary_search(&symbol).is_ok()
    }

    pub fn macro_names(&self) -> &[SymbolId] {
        &self.macro_names
    }

    pub fn add_macro_spec_args(&mut self, symbol: SymbolId, args: NameId) {
        match self.macro_spec_args.last() {
            None => self.macro_spec_args.push((symbol, args)),
            Some(&(last, _)) if last < symbol => self.macro_spec_args.push((symbol, args)),
            Some(&(last, _)) if last == symbol => {}
            _ => {
                if let Err(pos) = self.macro_spec_args.binary_search_by_key(&symbol, |&(s, _)| s) {
                    self.macro_spec_args.insert(pos, (symbol, args));
                }
            }
        }
    }

    pub fn macro_spec_args(&self, symbol: SymbolId) -> Option<&str> {
        let idx = self.macro_spec_args.binary_search_by_key(&symbol, |&(s, _)| s).ok()?;
        Some(self.names.get(self.macro_spec_args[idx].1))
    }

    pub fn macro_spec_args_list(&self) -> &[(SymbolId, NameId)] {
        &self.macro_spec_args
    }

    pub fn add_macro_return_type(&mut self, symbol: SymbolId, ty: NameId) {
        match self.macro_return_types.last() {
            None => self.macro_return_types.push((symbol, ty)),
            Some(&(last, _)) if last < symbol => self.macro_return_types.push((symbol, ty)),
            Some(&(last, _)) if last == symbol => {}
            _ => {
                if let Err(pos) = self.macro_return_types.binary_search_by_key(&symbol, |&(s, _)| s) {
                    self.macro_return_types.insert(pos, (symbol, ty));
                }
            }
        }
    }

    pub fn macro_return_type(&self, symbol: SymbolId) -> Option<&str> {
        let idx = self.macro_return_types.binary_search_by_key(&symbol, |&(s, _)| s).ok()?;
        Some(self.names.get(self.macro_return_types[idx].1))
    }

    pub fn macro_return_types_list(&self) -> &[(SymbolId, NameId)] {
        &self.macro_return_types
    }

    /// Marks `symbol` as a record whose member list may be incomplete (maintains sorted deduplicated order).
    pub fn mark_incomplete_record(&mut self, symbol: SymbolId) {
        match self.incomplete_records.last() {
            None => self.incomplete_records.push(symbol),
            Some(&last) if last < symbol => self.incomplete_records.push(symbol),
            Some(&last) if last == symbol => {}
            _ => {
                if let Err(pos) = self.incomplete_records.binary_search(&symbol) {
                    self.incomplete_records.insert(pos, symbol);
                }
            }
        }
    }

    pub fn is_incomplete_record(&self, symbol: SymbolId) -> bool {
        self.incomplete_records.binary_search(&symbol).is_ok()
    }

    pub fn incomplete_records(&self) -> &[SymbolId] {
        &self.incomplete_records
    }

    pub fn signature(&self, id: SymbolId) -> Option<Signature> {
        let i = self.sigs.partition_point(|s| s.symbol < id);
        self.sigs.get(i).filter(|s| s.symbol == id).copied()
    }

    pub fn bases_mut(&mut self) -> &mut [BaseEdge] {
        &mut self.bases
    }

    #[inline]
    pub fn symbol(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id]
    }

    #[inline]
    pub fn symbol_mut(&mut self, id: SymbolId) -> &mut Symbol {
        &mut self.symbols[id]
    }

    pub fn symbols(&self) -> &IndexVec<SymbolId, Symbol> {
        &self.symbols
    }

    pub fn bases(&self) -> &[BaseEdge] {
        &self.bases
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    #[inline]
    pub fn name(&self, id: SymbolId) -> &str {
        self.names.get(self.symbols[id].name)
    }

    pub fn file_path(&self, id: SymbolId) -> &str {
        self.files.path(self.symbols[id].file)
    }

    /// Byte range of the symbol's identifier within its file.
    pub fn name_range(&self, id: SymbolId) -> (u32, u32) {
        let s = &self.symbols[id];
        (s.name_offset, s.name_offset + self.names.get(s.name).len() as u32)
    }

    pub fn out_of_line_qualifier(&self, id: SymbolId) -> Option<&str> {
        let i = self.out_of_line.binary_search_by_key(&id, |&(s, _)| s).ok()?;
        Some(self.names.get(self.out_of_line[i].1))
    }

    /// Appends `Outer::Inner::name` to `out` (no allocation if `out` has capacity).
    pub fn write_qualified_name(&self, id: SymbolId, out: &mut String) {
        let s = &self.symbols[id];
        let qual = if s.kind.is_record() { self.out_of_line_qualifier(id) } else { None };
        if let Some(q) = qual {
            let start = out.len();
            if let Some(parent) = s.parent {
                self.write_qualified_name(parent, out);
            }
            let parent_q = &out[start..];
            if parent_q.is_empty() {
                out.push_str(q);
                out.push_str("::");
            } else if parent_q == q || (parent_q.len() > q.len() + 2 && parent_q.ends_with(q) && parent_q[..parent_q.len() - q.len()].ends_with("::")) {
                out.push_str("::");
            } else if q.len() > parent_q.len() + 2 && q.starts_with(parent_q) && q[parent_q.len()..].starts_with("::") {
                out.truncate(start);
                out.push_str(q);
                out.push_str("::");
            } else {
                out.push_str("::");
                out.push_str(q);
                out.push_str("::");
            }
        } else if let Some(parent) = s.parent {
            self.write_qualified_name(parent, out);
            out.push_str("::");
        }
        out.push_str(self.names.get(s.name));
    }

    /// The innermost enclosing callable ancestor of `id`, if `id` is declared inside a function/method body.
    pub fn enclosing_callable(&self, id: SymbolId) -> Option<SymbolId> {
        let mut p = self.symbols[id].parent;
        while let Some(x) = p {
            let s = &self.symbols[x];
            if s.kind.is_callable() {
                return Some(x);
            }
            p = s.parent;
        }
        None
    }

    /// True when `id` is declared inside a callable's body.
    pub fn is_function_local(&self, id: SymbolId) -> bool {
        self.enclosing_callable(id).is_some()
    }

    pub fn qualified_name(&self, id: SymbolId) -> String {
        let mut out = String::new();
        self.write_qualified_name(id, &mut out);
        out
    }

    /// Appends everything from `shard` (typically built privately by one worker
    /// thread, so no locks are needed while parsing). Names and files are
    /// re-interned once per unique string; symbols are remapped by a constant
    /// offset. Virtual families are shard-local and are dropped; the hierarchy
    /// computes them globally. Returns the ID offset applied to the shard's
    /// symbols. Indexes become stale.
    pub fn merge(&mut self, shard: &SymbolDb) -> usize {
        let name_map: Vec<NameId> = shard.names.iter().map(|(_, s)| self.names.intern(s)).collect();
        let file_map: Vec<FileId> = shard
            .files
            .ids()
            .map(|f| {
                let id = self.files.intern(shard.files.path(f));
                self.files.set_content_hash(id, shard.files.content_hash(f));
                id
            })
            .collect();
        let base = self.symbols.len();
        let shift = |id: SymbolId| SymbolId::from_usize(id.index() + base);
        self.symbols.reserve(shard.symbols.len());
        for s in shard.symbols.iter() {
            self.symbols.push(Symbol {
                name: name_map[s.name.index()],
                parent: s.parent.map(shift),
                family: None,
                file: file_map[s.file.index()],
                ..*s
            });
        }
        self.bases.extend(shard.bases.iter().map(|e| BaseEdge {
            derived: shift(e.derived),
            base_name: name_map[e.base_name.index()],
            qual: e.qual.map(|q| name_map[q.index()]),
            base: e.base.map(shift),
            ..*e
        }));
        self.out_of_line.extend(shard.out_of_line.iter().map(|&(s, q)| (shift(s), name_map[q.index()])));
        self.sigs.extend(shard.sigs.iter().map(|s| Signature { symbol: shift(s.symbol), ..*s }));
        self.macro_names.extend(shard.macro_names.iter().map(|&s| shift(s)));
        self.macro_spec_args.extend(shard.macro_spec_args.iter().map(|&(s, a)| (shift(s), name_map[a.index()])));
        self.macro_return_types.extend(shard.macro_return_types.iter().map(|&(s, t)| (shift(s), name_map[t.index()])));
        self.incomplete_records.extend(shard.incomplete_records.iter().map(|&s| shift(s)));
        base
    }

    /// Merges `shard` into `self`, deduplicating symbols that share the same
    /// `(parent, name, kind, name_offset)` (used when merging multiple macro
    /// context runs of the same unguarded `.inl` file into one shard).
    pub fn merge_dedup(&mut self, shard: &SymbolDb) {
        let name_map: Vec<NameId> = shard.names.iter().map(|(_, s)| self.names.intern(s)).collect();
        let file_map: Vec<FileId> = shard
            .files
            .ids()
            .map(|f| {
                let id = self.files.intern(shard.files.path(f));
                self.files.set_content_hash(id, shard.files.content_hash(f));
                id
            })
            .collect();
        let mut existing: FxHashMap<(Option<SymbolId>, NameId, SymbolKind, u32), SymbolId> = FxHashMap::default();
        for (id, s) in self.symbols.iter_enumerated() {
            existing.entry((s.parent, s.name, s.kind, s.name_offset)).or_insert(id);
        }
        let mut id_map: Vec<SymbolId> = Vec::with_capacity(shard.symbols.len());
        let mut is_new: Vec<bool> = Vec::with_capacity(shard.symbols.len());
        for s in shard.symbols.iter() {
            let name = name_map[s.name.index()];
            let parent = s.parent.map(|p| id_map[p.index()]);
            let key = (parent, name, s.kind, s.name_offset);
            if let Some(&eid) = existing.get(&key) {
                id_map.push(eid);
                is_new.push(false);
            } else {
                let new_id = self.symbols.push(Symbol {
                    name,
                    parent,
                    family: None,
                    file: file_map[s.file.index()],
                    ..*s
                });
                existing.insert(key, new_id);
                id_map.push(new_id);
                is_new.push(true);
            }
        }
        for e in &shard.bases {
            if is_new[e.derived.index()] {
                self.bases.push(BaseEdge {
                    derived: id_map[e.derived.index()],
                    base_name: name_map[e.base_name.index()],
                    qual: e.qual.map(|q| name_map[q.index()]),
                    base: e.base.map(|b| id_map[b.index()]),
                    ..*e
                });
            }
        }
        for &(s, q) in &shard.out_of_line {
            if is_new[s.index()] {
                self.out_of_line.push((id_map[s.index()], name_map[q.index()]));
            }
        }
        for s in &shard.sigs {
            if is_new[s.symbol.index()] {
                self.sigs.push(Signature { symbol: id_map[s.symbol.index()], ..*s });
            }
        }
        for &s in &shard.macro_names {
            if is_new[s.index()] {
                self.macro_names.push(id_map[s.index()]);
            }
        }
        for &(s, a) in &shard.macro_spec_args {
            if is_new[s.index()] {
                self.add_macro_spec_args(id_map[s.index()], name_map[a.index()]);
            }
        }
        for &(s, t) in &shard.macro_return_types {
            if is_new[s.index()] {
                self.add_macro_return_type(id_map[s.index()], name_map[t.index()]);
            }
        }
        for &s in &shard.incomplete_records {
            self.mark_incomplete_record(id_map[s.index()]);
        }
    }

    /// Fast path for edits that only move things: when `shard` declares exactly
    /// the symbols now at `start..end` (same names, kinds, nesting, access,
    /// flags, bases, out-of-line qualifiers and signatures), only source
    /// offsets are updated, in place, and the indexes stay valid. Returns
    /// `false`, changing nothing, when anything else differs.
    pub fn patch_same_shape(&mut self, start: usize, end: usize, shard: &SymbolDb) -> bool {
        if shard.symbols.len() != end - start || end > self.symbols.len() {
            return false;
        }
        let rel = |s: SymbolId| s.index().checked_sub(start).filter(|&r| r < end - start);
        for (i, new) in shard.symbols.iter().enumerate() {
            let id = SymbolId::from_usize(start + i);
            let old = &self.symbols[id];
            if old.kind != new.kind
                || old.access != new.access
                || old.flags != new.flags
                || old.parent.map(|p| p.index().wrapping_sub(start)) != new.parent.map(SymbolId::index)
                || self.name(id) != shard.name(SymbolId::from_usize(i))
            {
                return false;
            }
        }
        let same_sigs = {
            let lo = self.sigs.partition_point(|s| s.symbol.index() < start);
            let hi = self.sigs.partition_point(|s| s.symbol.index() < end);
            self.sigs[lo..hi].len() == shard.sigs.len()
                && self.sigs[lo..hi].iter().zip(&shard.sigs).all(|(o, n)| rel(o.symbol) == Some(n.symbol.index()) && o.arity == n.arity && o.hash == n.hash)
        };
        if !same_sigs {
            return false;
        }
        let same_bases = {
            let lo = self.bases.partition_point(|e| e.derived.index() < start);
            let hi = self.bases.partition_point(|e| e.derived.index() < end);
            self.bases[lo..hi].len() == shard.bases.len()
                && self.bases[lo..hi].iter().zip(&shard.bases).all(|(o, n)| {
                    rel(o.derived) == Some(n.derived.index())
                        && o.access == n.access
                        && o.is_virtual == n.is_virtual
                        && self.names.get(o.base_name) == shard.names.get(n.base_name)
                        && o.qual.map(|q| self.names.get(q)) == n.qual.map(|q| shard.names.get(q))
                })
        };
        if !same_bases {
            return false;
        }
        let same_ool = {
            let lo = self.out_of_line.partition_point(|&(s, _)| s.index() < start);
            let hi = self.out_of_line.partition_point(|&(s, _)| s.index() < end);
            self.out_of_line[lo..hi].len() == shard.out_of_line.len()
                && self.out_of_line[lo..hi].iter().zip(&shard.out_of_line).all(|(&(os, oq), &(s, q))| {
                    rel(os) == Some(s.index()) && self.names.get(oq) == shard.names.get(q)
                })
        };
        if !same_ool {
            return false;
        }
        let same_macro_names = {
            let lo = self.macro_names.partition_point(|s| s.index() < start);
            let hi = self.macro_names.partition_point(|s| s.index() < end);
            self.macro_names[lo..hi].len() == shard.macro_names.len()
                && self.macro_names[lo..hi].iter().zip(&shard.macro_names).all(|(&os, &ns)| rel(os) == Some(ns.index()))
        };
        if !same_macro_names {
            return false;
        }
        let same_macro_spec_args = {
            let lo = self.macro_spec_args.partition_point(|&(s, _)| s.index() < start);
            let hi = self.macro_spec_args.partition_point(|&(s, _)| s.index() < end);
            self.macro_spec_args[lo..hi].len() == shard.macro_spec_args.len()
                && self.macro_spec_args[lo..hi].iter().zip(&shard.macro_spec_args).all(|(&(os, oa), &(ns, na))| {
                    rel(os) == Some(ns.index()) && self.names.get(oa) == shard.names.get(na)
                })
        };
        if !same_macro_spec_args {
            return false;
        }
        let same_macro_return_types = {
            let lo = self.macro_return_types.partition_point(|&(s, _)| s.index() < start);
            let hi = self.macro_return_types.partition_point(|&(s, _)| s.index() < end);
            self.macro_return_types[lo..hi].len() == shard.macro_return_types.len()
                && self.macro_return_types[lo..hi].iter().zip(&shard.macro_return_types).all(|(&(os, ot), &(ns, nt))| {
                    rel(os) == Some(ns.index()) && self.names.get(ot) == shard.names.get(nt)
                })
        };
        if !same_macro_return_types {
            return false;
        }
        let same_incomplete = {
            let lo = self.incomplete_records.partition_point(|s| s.index() < start);
            let hi = self.incomplete_records.partition_point(|s| s.index() < end);
            self.incomplete_records[lo..hi].len() == shard.incomplete_records.len()
                && self.incomplete_records[lo..hi].iter().zip(&shard.incomplete_records).all(|(&os, &ns)| rel(os) == Some(ns.index()))
        };
        if !same_incomplete {
            return false;
        }
        for (i, new) in shard.symbols.iter().enumerate() {
            let s = &mut self.symbols[SymbolId::from_usize(start + i)];
            s.name_offset = new.name_offset;
            s.extent_start = new.extent_start;
            s.extent_end = new.extent_end;
        }
        true
    }

    /// Tombstones `start..end` and drops their bases and out-of-line records.
    /// Indexes become stale (the caller rebuilds or patches them).
    pub fn kill_range(&mut self, start: usize, end: usize) {
        for i in start..end {
            self.symbols[SymbolId::from_usize(i)].flags.insert(SymbolFlags::DEAD);
        }
        let lo = self.bases.partition_point(|e| e.derived.index() < start);
        let hi = self.bases[lo..].partition_point(|e| e.derived.index() < end) + lo;
        self.bases.drain(lo..hi);
        let lo = self.out_of_line.partition_point(|&(s, _)| s.index() < start);
        let hi = self.out_of_line[lo..].partition_point(|&(s, _)| s.index() < end) + lo;
        self.out_of_line.drain(lo..hi);
        let lo = self.macro_names.partition_point(|s| s.index() < start);
        let hi = self.macro_names[lo..].partition_point(|s| s.index() < end) + lo;
        self.macro_names.drain(lo..hi);
        let lo = self.macro_spec_args.partition_point(|&(s, _)| s.index() < start);
        let hi = self.macro_spec_args[lo..].partition_point(|&(s, _)| s.index() < end) + lo;
        self.macro_spec_args.drain(lo..hi);
        let lo = self.macro_return_types.partition_point(|&(s, _)| s.index() < start);
        let hi = self.macro_return_types[lo..].partition_point(|&(s, _)| s.index() < end) + lo;
        self.macro_return_types.drain(lo..hi);
        let lo = self.incomplete_records.partition_point(|s| s.index() < start);
        let hi = self.incomplete_records[lo..].partition_point(|s| s.index() < end) + lo;
        self.incomplete_records.drain(lo..hi);
        self.indexed_symbols = usize::MAX;
    }

    pub fn is_dead(&self, id: SymbolId) -> bool {
        self.symbols[id].flags.contains(SymbolFlags::DEAD)
    }

    /// Number of tombstoned symbols.
    pub fn dead_count(&self) -> usize {
        self.symbols.iter().filter(|s| s.flags.contains(SymbolFlags::DEAD)).count()
    }

    /// Drops tombstoned symbols and renumbers the rest. Returns a prefix map
    /// of length `old_len + 1`: for any old index `i`, `map[i]` is the new
    /// index of the first live symbol at or after `i` (exact for live ones).
    /// Families are cleared and indexes become stale.
    pub fn compact(&mut self) -> Vec<u32> {
        let live = |s: &Symbol| !s.flags.contains(SymbolFlags::DEAD);
        let mut prefix = Vec::with_capacity(self.symbols.len() + 1);
        let mut n = 0u32;
        for s in self.symbols.iter() {
            prefix.push(n);
            n += live(s) as u32;
        }
        prefix.push(n);
        let map = |id: SymbolId| SymbolId::from_usize(prefix[id.index()] as usize);
        let mut out = IndexVec::default();
        for s in self.symbols.iter().filter(|s| live(s)) {
            out.push(Symbol { parent: s.parent.map(map), family: None, ..*s });
        }
        self.sigs.retain(|s| live(&self.symbols[s.symbol]));
        self.macro_names.retain(|&s| live(&self.symbols[s]));
        self.macro_spec_args.retain(|&(s, _)| live(&self.symbols[s]));
        self.macro_return_types.retain(|&(s, _)| live(&self.symbols[s]));
        self.incomplete_records.retain(|&s| live(&self.symbols[s]));
        self.symbols = out;
        for e in &mut self.bases {
            e.derived = map(e.derived);
            e.base = None;
        }
        for (s, _) in &mut self.out_of_line {
            *s = map(*s);
        }
        for s in &mut self.sigs {
            s.symbol = map(s.symbol);
        }
        for s in &mut self.macro_names {
            *s = map(*s);
        }
        for (s, _) in &mut self.macro_spec_args {
            *s = map(*s);
        }
        for (s, _) in &mut self.macro_return_types {
            *s = map(*s);
        }
        for s in &mut self.incomplete_records {
            *s = map(*s);
        }
        self.indexed_symbols = usize::MAX;
        prefix
    }

    /// Rebuilds the name and children indexes in O(symbols).
    pub fn rebuild_indexes(&mut self) {
        let syms = &self.symbols;
        let live = |s: &Symbol| !s.flags.contains(SymbolFlags::DEAD);
        self.by_name = Csr::build(
            self.names.len(),
            syms.iter_enumerated().filter(|(_, s)| live(s)).map(|(id, s)| (s.name, id)),
        );
        self.children = Csr::build(
            syms.len(),
            syms.iter_enumerated().filter(|(_, s)| live(s)).filter_map(|(id, s)| s.parent.map(|p| (p, id))),
        );
        self.by_name_ovr.clear();
        self.children_ovr.clear();
        self.indexed_symbols = syms.len();
    }

    /// Brings fresh indexes up to date after the file whose symbols were
    /// `old` was tombstoned ([`Self::kill_range`]) and re-merged as `new`.
    /// Only the buckets of touched names and parents are rewritten, so the
    /// cost is the size of those buckets rather than the database. The caller
    /// guarantees the indexes were fresh before the kill.
    pub fn patch_indexes(&mut self, old: std::ops::Range<usize>, new: std::ops::Range<usize>) {
        let dead = |syms: &IndexVec<SymbolId, Symbol>, id: SymbolId| syms[id].flags.contains(SymbolFlags::DEAD);
        let mut names: FxHashSet<NameId> = FxHashSet::default();
        let mut parents: FxHashSet<SymbolId> = FxHashSet::default();
        for i in old {
            let s = &self.symbols[SymbolId::from_usize(i)];
            names.insert(s.name);
            if let Some(p) = s.parent {
                parents.insert(p);
            }
        }
        for n in names {
            let list = self.by_name_ovr.entry(n).or_insert_with(|| self.by_name.get(n).to_vec());
            list.retain(|&id| !dead(&self.symbols, id));
        }
        for p in parents {
            if dead(&self.symbols, p) {
                continue;
            }
            let list = self.children_ovr.entry(p).or_insert_with(|| self.children.get(p).to_vec());
            list.retain(|&id| !dead(&self.symbols, id));
        }
        for i in new.clone() {
            let id = SymbolId::from_usize(i);
            let s = &self.symbols[id];
            let (n, parent) = (s.name, s.parent);
            self.by_name_ovr.entry(n).or_insert_with(|| self.by_name.get(n).to_vec()).push(id);
            if let Some(p) = parent {
                self.children_ovr.entry(p).or_insert_with(|| self.children.get(p).to_vec()).push(id);
            }
        }
        self.indexed_symbols = self.symbols.len();
    }

    /// False if symbols were added since the last [`Self::rebuild_indexes`].
    pub fn indexes_fresh(&self) -> bool {
        self.indexed_symbols == self.symbols.len()
    }

    /// All symbols named `name`, in insertion order. Needs fresh indexes.
    pub fn lookup(&self, name: &str) -> &[SymbolId] {
        debug_assert!(self.indexes_fresh(), "stale indexes");
        match self.names.lookup(name) {
            Some(n) => self.lookup_id(n),
            None => &[],
        }
    }

    pub fn lookup_id(&self, name: NameId) -> &[SymbolId] {
        debug_assert!(self.indexes_fresh(), "stale indexes");
        match self.by_name_ovr.get(&name) {
            Some(l) => l,
            None => self.by_name.get(name),
        }
    }

    /// Direct children of a scope, in insertion order. Needs fresh indexes.
    pub fn children(&self, id: SymbolId) -> &[SymbolId] {
        debug_assert!(self.indexes_fresh(), "stale indexes");
        match self.children_ovr.get(&id) {
            Some(l) => l,
            None => self.children.get(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        db: SymbolDb,
        file: FileId,
    }

    impl Fixture {
        fn new() -> Self {
            let mut db = SymbolDb::new();
            let file = db.files.intern("src/a.h");
            Self { db, file }
        }

        fn add(&mut self, name: &str, kind: SymbolKind, parent: Option<SymbolId>) -> SymbolId {
            let n = self.db.intern(name);
            let off = self.db.len() as u32 * 10;
            self.db.add_symbol(Symbol::new(n, kind, self.file, off).with_parent(parent))
        }
    }

    #[test]
    fn symbol_layout() {
        assert_eq!(size_of::<Symbol>(), 32);
        assert_eq!(size_of::<Option<SymbolId>>(), 4);
        assert_eq!(size_of::<Option<FamilyId>>(), 4);
    }

    #[test]
    fn flags() {
        let mut f = SymbolFlags::VIRTUAL | SymbolFlags::CONST;
        assert!(f.contains(SymbolFlags::VIRTUAL) && !f.contains(SymbolFlags::OVERRIDE));
        assert!(f.is_virtual_like());
        f.remove(SymbolFlags::VIRTUAL);
        assert!(!f.is_virtual_like());
        f.insert(SymbolFlags::OVERRIDE);
        assert!(f.is_virtual_like());
        assert_eq!(format!("{f:?}"), "OVERRIDE | CONST");
        assert_eq!(format!("{:?}", SymbolFlags::EMPTY), "EMPTY");
    }

    #[test]
    fn kinds() {
        assert!(SymbolKind::Struct.is_record() && SymbolKind::Struct.is_scope());
        assert!(SymbolKind::Enum.is_type() && !SymbolKind::Enum.is_record());
        assert!(SymbolKind::Namespace.is_scope() && !SymbolKind::Namespace.is_type());
        assert!(SymbolKind::Destructor.is_callable() && !SymbolKind::Field.is_callable());
    }

    #[test]
    fn qualified_names_and_children() {
        let mut fx = Fixture::new();
        let ns = fx.add("engine", SymbolKind::Namespace, None);
        let cls = fx.add("Actor", SymbolKind::Class, Some(ns));
        let m1 = fx.add("Tick", SymbolKind::Method, Some(cls));
        let m2 = fx.add("Update", SymbolKind::Method, Some(cls));
        let other = fx.add("Tick", SymbolKind::Function, Some(ns));
        fx.db.rebuild_indexes();

        assert_eq!(fx.db.qualified_name(m1), "engine::Actor::Tick");
        assert_eq!(fx.db.qualified_name(ns), "engine");
        assert_eq!(fx.db.children(cls), [m1, m2]);
        assert_eq!(fx.db.children(ns), [cls, other]);
        assert!(fx.db.children(m1).is_empty());
        assert_eq!(fx.db.lookup("Tick"), [m1, other]);
        assert!(fx.db.lookup("Missing").is_empty());
        assert_eq!(fx.db.name(m2), "Update");
        assert_eq!(fx.db.file_path(m2), "src/a.h");
    }

    #[test]
    fn write_qualified_name_appends_without_realloc() {
        let mut fx = Fixture::new();
        let ns = fx.add("a", SymbolKind::Namespace, None);
        let c = fx.add("B", SymbolKind::Class, Some(ns));
        let mut buf = String::with_capacity(64);
        let ptr = buf.as_ptr();
        fx.db.write_qualified_name(c, &mut buf);
        assert_eq!(buf, "a::B");
        assert_eq!(buf.as_ptr(), ptr);
    }

    #[test]
    fn name_range_uses_interned_length() {
        let mut fx = Fixture::new();
        let a = fx.add("x", SymbolKind::Variable, None);
        let b = fx.add("longer", SymbolKind::Variable, None);
        assert_eq!(fx.db.name_range(a), (0, 1));
        assert_eq!(fx.db.name_range(b), (10, 16));
    }

    #[test]
    fn merge_remaps_ids_names_and_files() {
        let build = |file: &str, cls: &str, hash: u64| {
            let mut fx = Fixture::new();
            fx.file = fx.db.files.intern(file);
            fx.db.files.set_content_hash(fx.file, hash);
            let c = fx.add(cls, SymbolKind::Class, None);
            let m = fx.add("Tick", SymbolKind::Method, Some(c));
            let bn = fx.db.intern("Base");
            fx.db.add_base(BaseEdge { derived: c, base_name: bn, qual: None, base: None, access: Access::Private, is_virtual: true });
            (fx.db, m)
        };
        let (a, _) = build("a.h", "A", 11);
        let (b, bm) = build("b.h", "B", 22);

        let mut global = SymbolDb::new();
        assert_eq!(global.merge(&a), 0);
        let base = global.merge(&b);
        assert_eq!(base, 2);
        global.rebuild_indexes();

        let m = SymbolId::from_usize(bm.index() + base);
        assert_eq!(global.qualified_name(m), "B::Tick");
        assert_eq!(global.file_path(m), "b.h");
        assert_eq!(global.files.content_hash(global.symbol(m).file), 22);
        assert_eq!(global.lookup("Tick").len(), 2);
        // Shared names are interned once.
        assert_eq!(global.names.len(), 4); // Fixture "src/a.h" is a file, not a name
        let edge = global.bases()[1];
        assert_eq!(edge.derived.index(), 2);
        assert_eq!(global.names.get(edge.base_name), "Base");
        assert!(edge.is_virtual && edge.access == Access::Private);
        // Shard is untouched and reusable (e.g. kept for the disk cache).
        assert_eq!(b.len(), 2);
    }

    #[test]
    fn staleness_tracking() {
        let mut fx = Fixture::new();
        fx.add("A", SymbolKind::Class, None);
        assert!(!fx.db.indexes_fresh());
        fx.db.rebuild_indexes();
        assert!(fx.db.indexes_fresh());
        fx.add("B", SymbolKind::Class, None);
        assert!(!fx.db.indexes_fresh());
    }

    #[test]
    fn file_table_hashes_and_dedup() {
        let mut t = FileTable::default();
        let a = t.intern("a.cpp");
        let b = t.intern("b.cpp");
        assert_eq!(t.intern("a.cpp"), a);
        assert_eq!(t.len(), 2);
        assert_eq!(t.content_hash(a), 0);
        t.set_content_hash(b, 0xdead_beef);
        assert_eq!(t.content_hash(b), 0xdead_beef);
        assert_eq!(t.lookup("b.cpp"), Some(b));
        assert_eq!(t.path(a), "a.cpp");
    }

    #[test]
    fn base_edges() {
        let mut fx = Fixture::new();
        let base = fx.add("Base", SymbolKind::Class, None);
        let derived = fx.add("Derived", SymbolKind::Class, None);
        let bn = fx.db.intern("Base");
        fx.db.add_base(BaseEdge {
            derived,
            base_name: bn,
            qual: None,
            base: Some(base),
            access: Access::Public,
            is_virtual: false,
        });
        assert_eq!(fx.db.bases().len(), 1);
        assert_eq!(fx.db.bases()[0].base, Some(base));
    }
}
