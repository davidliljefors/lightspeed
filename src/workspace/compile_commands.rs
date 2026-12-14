//! `compile_commands.json` ingestion.
//!
//! The file is memory-mapped and parsed zero-copy with serde (strings borrow
//! from the map unless they contain JSON escapes). Per-entry flag extraction
//! runs in parallel; entries with identical flags then share one [`FlagSet`]
//! (a typical engine has thousands of TUs but only a handful of distinct flag
//! sets), which keeps memory small and makes `flags_hash` a cheap cache key.
//!
//! Extracted: `-I`/`-isystem`/`-iquote`/`-idirafter`/`-imsvc`, `-D`/`-U`,
//! `-include`, `-std=`; plus `/I`, `/D`, `/U`, `/FI`, `/std:`,
//! `/external:I` when the compiler is `cl`/`clang-cl`. Everything else is
//! ignored. Paths are made absolute against `directory` (no filesystem
//! access, no symlink resolution) and use `/` separators on Windows.
//!
//! Command strings are split shell-style: whitespace separates, double or
//! single quotes group, and `\"` is a literal quote. Other backslashes are
//! literal so Windows paths survive.

use crate::base::hash::FieldHasher;
use crate::base::ids::IndexVec;
use crate::base::source::{LoadError, SourceFile};
use hashbrown::HashTable;
use rayon::prelude::*;
use rustc_hash::FxBuildHasher;
use serde::Deserialize;
use std::borrow::Cow;
use std::fmt;
use std::hash::BuildHasher;
use std::path::Path;

crate::define_id!(
    /// Index of a deduplicated [`FlagSet`] in [`CompileDb::flag_sets`].
    pub FlagsId
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IncludeKind {
    /// `-iquote`: only for `#include "..."`.
    Quote,
    /// `-I`
    Normal,
    /// `-isystem`, `-idirafter`, `-imsvc`, `/external:I`
    System,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludeDir {
    pub path: String,
    pub kind: IncludeKind,
}

/// A `-D`/`-U`. `-DFOO` yields value `"1"`; `-DFOO=` yields `""`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroOp {
    pub name: String,
    pub value: Option<String>,
    pub undef: bool,
}

/// A force-included file (`-include`, `/FI`, `-FI`).
///
/// Relative names are resolved in the preprocessor against `base` (the
/// compilation `directory`) first and then the include search dirs — matching
/// GCC/Clang `-include` and `clang-cl /FI`. Real `cl.exe /FI` searches the
/// source file's directory first, which cannot be modeled by a prologue shared
/// across a flag set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForceInclude {
    /// Normalized (`/`-separated) path as written on the command line.
    pub name: String,
    /// Normalized compilation `directory` when `name` is relative; empty when `name` is absolute.
    pub base: String,
}

impl ForceInclude {
    pub fn new(name: impl Into<String>, base: impl Into<String>) -> Self {
        Self { name: normalize(name.into()), base: normalize(base.into()) }
    }
}

/// Preprocessor-relevant flags, in command-line order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlagSet {
    pub include_dirs: Vec<IncludeDir>,
    pub macros: Vec<MacroOp>,
    pub force_includes: Vec<ForceInclude>,
    pub std: Option<String>,
    /// `args[0]`, used to discover the compiler's built-in include paths.
    pub compiler: Option<String>,
    /// True when system include discovery found built-in system include directories
    /// for this flag set.
    pub has_discovered_sysinc: bool,
    /// True when the command line uses `--sysroot`, `-isysroot`, `-iframework`, or `-F`
    /// (which built-in system include discovery does not model).
    pub has_sysroot_or_framework: bool,
}

impl FlagSet {
    /// True when angled `<...>` system include resolution is reliable enough to
    /// report missing angled headers without false positives.
    #[inline]
    pub fn has_reliable_system_includes(&self) -> bool {
        self.has_discovered_sysinc && !self.has_sysroot_or_framework
    }

    /// Stable XXH3 over all fields; order-sensitive (flag order is semantic).
    pub fn hash(&self) -> u64 {
        let mut h = FieldHasher::new();
        h.u64(self.include_dirs.len() as u64);
        for d in &self.include_dirs {
            h.str(&d.path).u64(d.kind as u64);
        }
        h.u64(self.macros.len() as u64);
        for m in &self.macros {
            h.str(&m.name).u64(m.undef as u64);
            match &m.value {
                Some(v) => h.u64(1).str(v),
                None => h.u64(0),
            };
        }
        h.u64(self.force_includes.len() as u64);
        for f in &self.force_includes {
            h.str(&f.name).str(&f.base);
        }
        match &self.std {
            Some(s) => h.u64(1).str(s),
            None => h.u64(0),
        };
        match &self.compiler {
            Some(s) => h.u64(1).str(s),
            None => h.u64(0),
        };
        h.u64(self.has_sysroot_or_framework as u64);
        h.finish()
    }
}

fn normalize(path: String) -> String {
    if cfg!(windows) && path.contains('\\') { path.replace('\\', "/") } else { path }
}

pub(crate) fn is_absolute_path(p: &str) -> bool {
    let b = p.as_bytes();
    b.first().is_some_and(|&c| c == b'/' || c == b'\\') || b.get(1) == Some(&b':')
}

pub(crate) fn absolutize(dir: &str, p: &str) -> String {
    if Path::new(p).is_absolute() || p.starts_with('/') {
        normalize(p.to_owned())
    } else {
        normalize(Path::new(dir).join(p).to_string_lossy().into_owned())
    }
}

fn force_include(dir: &str, p: &str) -> ForceInclude {
    if is_absolute_path(p) {
        ForceInclude::new(p, "")
    } else {
        ForceInclude::new(p, dir)
    }
}

/// Shell-style split; see the module docs for the (deliberately small) rules.
pub fn split_command(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', _) if chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
                in_arg = true;
            }
            ('"' | '\'', None) => {
                quote = Some(c);
                in_arg = true;
            }
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            (c, _) => {
                cur.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(cur);
    }
    args
}

fn is_msvc_driver(compiler: &str) -> bool {
    let name = compiler.rsplit(['/', '\\']).next().unwrap_or(compiler).to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    stem == "cl" || stem == "clang-cl"
}

/// `(value, args consumed)` if `arg` is `flag` (value in the next arg) or
/// `flagVALUE` (joined).
fn flag_value<'a>(arg: &'a str, flag: &str, next: Option<&'a String>) -> Option<(&'a str, usize)> {
    let rest = arg.strip_prefix(flag)?;
    if rest.is_empty() { next.map(|n| (n.as_str(), 2)) } else { Some((rest, 1)) }
}

fn macro_op(spec: &str, undef: bool) -> MacroOp {
    if undef {
        return MacroOp { name: spec.to_owned(), value: None, undef };
    }
    match spec.split_once('=') {
        Some((n, v)) => MacroOp { name: n.to_owned(), value: Some(v.to_owned()), undef },
        None => MacroOp { name: spec.to_owned(), value: Some("1".to_owned()), undef },
    }
}

const GCC_INCLUDES: &[(&str, IncludeKind)] = &[
    ("isystem", IncludeKind::System),
    ("iquote", IncludeKind::Quote),
    ("idirafter", IncludeKind::System),
    ("imsvc", IncludeKind::System),
];
const MSVC_INCLUDES: &[(&str, IncludeKind)] = &[("external:I", IncludeKind::System), ("imsvc", IncludeKind::System)];

type RspCache = std::sync::Mutex<hashbrown::HashMap<String, std::sync::Arc<Vec<String>>, FxBuildHasher>>;

fn load_rsp_args(path: &str, cache: Option<&RspCache>) -> Option<std::sync::Arc<Vec<String>>> {
    if let Some(c) = cache {
        if let Some(hit) = c.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
            return Some(hit.clone());
        }
    }
    let text = std::fs::read_to_string(path).ok()?;
    let parsed = std::sync::Arc::new(split_command(&text));
    if let Some(c) = cache {
        c.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_owned(), parsed.clone());
    }
    Some(parsed)
}

fn parse_arg_slice(
    args: &[String],
    directory: &str,
    msvc: bool,
    depth: u32,
    out: &mut FlagSet,
    rsp_cache: Option<&RspCache>,
) {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = args.get(i + 1);
        let mut consumed = 1;
        if let Some(rsp) = a.strip_prefix('@')
            && !rsp.is_empty()
            && depth < 8
        {
            let rsp_path = absolutize(directory, rsp);
            if let Some(rsp_args) = load_rsp_args(&rsp_path, rsp_cache) {
                parse_arg_slice(&rsp_args, directory, msvc, depth + 1, out, rsp_cache);
            }
            i += 1;
            continue;
        }
        let slash = msvc && a.starts_with('/');
        if a.starts_with('-') || slash {
            let body = &a[1..];
            let special = if slash { MSVC_INCLUDES } else { GCC_INCLUDES };
            let special_hit = special
                .iter()
                .find_map(|&(flag, kind)| flag_value(body, flag, next).map(|(v, n)| (kind, v, n)));
            if let Some((kind, v, n)) = special_hit {
                out.include_dirs.push(IncludeDir { path: absolutize(directory, v), kind });
                consumed = n;
            } else if let Some((v, n)) = flag_value(body, "I", next) {
                out.include_dirs.push(IncludeDir { path: absolutize(directory, v), kind: IncludeKind::Normal });
                consumed = n;
            } else if let Some((v, n)) = flag_value(body, "D", next) {
                out.macros.push(macro_op(v, false));
                consumed = n;
            } else if let Some((v, n)) = flag_value(body, "U", next) {
                out.macros.push(macro_op(v, true));
                consumed = n;
            } else if !slash && body == "include" {
                if let Some(n) = next {
                    out.force_includes.push(force_include(directory, n));
                    consumed = 2;
                }
            } else if msvc && let Some((v, n)) = flag_value(body, "FI", next) {
                out.force_includes.push(force_include(directory, v));
                consumed = n;
            } else if a == "--sysroot" {
                out.has_sysroot_or_framework = true;
                consumed = if next.is_some() { 2 } else { 1 };
            } else if a.starts_with("--sysroot=") {
                out.has_sysroot_or_framework = true;
            } else if !slash && let Some((_, n)) = flag_value(body, "isysroot", next).or_else(|| flag_value(body, "iframework", next)) {
                out.has_sysroot_or_framework = true;
                consumed = n;
            } else if !slash && !msvc && let Some((_, n)) = flag_value(body, "F", next) {
                out.has_sysroot_or_framework = true;
                consumed = n;
            } else if let Some(v) = a.strip_prefix("-std=").or_else(|| a.strip_prefix("/std:")) {
                out.std = Some(v.to_owned());
            } else if body == "o" || (!slash && matches!(body, "MF" | "MT" | "MQ" | "Xclang" | "x")) {
                consumed = 2; // flags whose value must not be mistaken for anything else
            }
        }
        i += consumed;
    }
}

fn parse_args_with_rsp(args: &[String], directory: &str, rsp_cache: Option<&RspCache>) -> FlagSet {
    let mut out = FlagSet { compiler: args.first().map(|c| normalize(c.clone())), ..FlagSet::default() };
    let msvc = args.first().is_some_and(|c| is_msvc_driver(c));
    if args.len() > 1 {
        parse_arg_slice(&args[1..], directory, msvc, 0, &mut out, rsp_cache);
    }
    out
}

/// Extracts flags from a full argv (`args[0]` is the compiler).
pub fn parse_args(args: &[String], directory: &str) -> FlagSet {
    parse_args_with_rsp(args, directory, None)
}

#[derive(Deserialize)]
struct RawEntry<'a> {
    #[serde(borrow)]
    directory: Cow<'a, str>,
    #[serde(borrow)]
    file: Cow<'a, str>,
    #[serde(borrow, default)]
    command: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    arguments: Option<Vec<Cow<'a, str>>>,
}

#[derive(Debug)]
pub enum CompileDbError {
    Load(LoadError),
    Json(serde_json::Error),
    Bin(String),
}

impl fmt::Display for CompileDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(e) => write!(f, "{e}"),
            Self::Json(e) => write!(f, "invalid compile_commands.json: {e}"),
            Self::Bin(e) => write!(f, "invalid compile_commands.bin: {e}"),
        }
    }
}

impl std::error::Error for CompileDbError {}

#[derive(Debug, Clone)]
pub struct CompileEntry {
    /// Absolute, `/`-separated.
    pub file: String,
    pub flags: FlagsId,
    pub flags_hash: u64,
}

#[derive(Default)]
pub struct CompileDb {
    pub entries: Vec<CompileEntry>,
    pub flag_sets: IndexVec<FlagsId, FlagSet>,
    flag_hashes: IndexVec<FlagsId, u64>,
    /// File-path hash -> entry index (first entry wins for duplicates).
    by_file: HashTable<u32>,
}

fn hash_path(p: &str) -> u64 {
    FxBuildHasher.hash_one(p)
}

pub const BIN_MAGIC: &[u8; 8] = b"SKCDB001";
pub const BIN_VERSION: u32 = 1;

/// On-disk header for `compile_commands.bin` (little-endian, shared with Sudoku `compdb_bin.cpp`).
/// Followed directly by naturally 4-byte-aligned tables, with `string_blob` last:
/// `string_offsets[string_count + 1]` -> `arg_list_offsets[arg_list_count + 1]`
/// -> `arg_string_ids[total_args]` -> `entries[entry_count]` -> `string_blob[string_blob_size]`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BinHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub flags: u32,
    pub content_hash: u64,
    pub string_count: u32,
    pub arg_list_count: u32,
    pub entry_count: u32,
    pub string_blob_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BinEntry {
    pub file_id: u32,
    pub dir_id: u32,
    pub arg_list_id: u32,
}

const BIN_HEADER_LEN: usize = std::mem::size_of::<BinHeader>();
const _: () = assert!(BIN_HEADER_LEN == 40);
const _: () = assert!(std::mem::align_of::<BinHeader>() == 8);
const _: () = assert!(std::mem::size_of::<BinEntry>() == 12);
const _: () = assert!(std::mem::align_of::<BinEntry>() == 4);

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

/// Zero-copy view when `bytes[off..]` is aligned for `T`, falling back to an owned copy otherwise.
fn take_pod_slice<'a, T: Copy>(bytes: &'a [u8], off: &mut usize, count: usize) -> Result<Cow<'a, [T]>, CompileDbError> {
    let byte_len = count.checked_mul(std::mem::size_of::<T>()).ok_or_else(|| CompileDbError::Bin("table size overflow".into()))?;
    let end = off.checked_add(byte_len).ok_or_else(|| CompileDbError::Bin("offset overflow".into()))?;
    let slice = bytes.get(*off..end).ok_or_else(|| CompileDbError::Bin("unexpected EOF in table".into()))?;
    *off = end;
    if slice.is_empty() {
        return Ok(Cow::Borrowed(&[]));
    }
    if (slice.as_ptr() as usize).is_multiple_of(std::mem::align_of::<T>()) {
        // SAFETY: `T` is plain-old-data (`u32` or `#[repr(C)] BinEntry`), little-endian host, length and alignment verified.
        let typed = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<T>(), count) };
        Ok(Cow::Borrowed(typed))
    } else {
        let mut out = Vec::with_capacity(count);
        for chunk in slice.chunks_exact(std::mem::size_of::<T>()) {
            // SAFETY: `chunk` has exact size `size_of::<T>()` and `T: Copy`.
            out.push(unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast::<T>()) });
        }
        Ok(Cow::Owned(out))
    }
}

fn push_pod_slice<T: Copy>(out: &mut Vec<u8>, slice: &[T]) {
    let byte_len = std::mem::size_of_val(slice);
    // SAFETY: `T` has no padding bytes (`BinHeader`, `BinEntry`, `u32`).
    let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) };
    out.extend_from_slice(bytes);
}

fn looks_like_bin_file(path: &Path) -> bool {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin")) {
        return true;
    }
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).is_ok() && &magic == BIN_MAGIC
}

impl CompileDb {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CompileDbError> {
        let path = path.as_ref();
        if looks_like_bin_file(path) {
            let bytes = std::fs::read(path).map_err(|e| CompileDbError::Load(LoadError::Io(e)))?;
            return Self::from_bin(&bytes);
        }
        let src = SourceFile::load(path).map_err(CompileDbError::Load)?;
        Self::from_json(src.text())
    }

    /// Parses a `SKCDB001` v1 binary compile database (interned strings + interned arg lists).
    pub fn from_bin(bytes: &[u8]) -> Result<Self, CompileDbError> {
        if bytes.len() < BIN_HEADER_LEN {
            return Err(CompileDbError::Bin("file too small".into()));
        }
        // SAFETY: `bytes.len() >= size_of::<BinHeader>()` and `BinHeader` is `#[repr(C)]` POD.
        let hdr: BinHeader = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<BinHeader>()) };
        if &hdr.magic != BIN_MAGIC {
            return Err(CompileDbError::Bin("bad magic".into()));
        }
        if hdr.version != BIN_VERSION {
            return Err(CompileDbError::Bin(format!("unsupported version {}", hdr.version)));
        }
        if fnv1a_64(&bytes[BIN_HEADER_LEN..]) != hdr.content_hash {
            return Err(CompileDbError::Bin("content hash mismatch".into()));
        }

        let string_count = hdr.string_count as usize;
        let arg_list_count = hdr.arg_list_count as usize;
        let entry_count = hdr.entry_count as usize;
        let string_blob_size = hdr.string_blob_size as usize;

        let mut off = BIN_HEADER_LEN;
        let string_offsets = take_pod_slice::<u32>(bytes, &mut off, string_count + 1)?;
        if string_offsets.first().copied() != Some(0) || string_offsets.last().copied() != Some(string_blob_size as u32) {
            return Err(CompileDbError::Bin("invalid string offset bounds".into()));
        }

        let arg_list_offsets = take_pod_slice::<u32>(bytes, &mut off, arg_list_count + 1)?;
        if arg_list_offsets.first().copied() != Some(0) {
            return Err(CompileDbError::Bin("invalid arg list offset start".into()));
        }
        let total_args = *arg_list_offsets.last().unwrap() as usize;
        let arg_string_ids = take_pod_slice::<u32>(bytes, &mut off, total_args)?;
        for &sid in arg_string_ids.iter() {
            if (sid as usize) >= string_count {
                return Err(CompileDbError::Bin("arg string id out of bounds".into()));
            }
        }
        for w in arg_list_offsets.windows(2) {
            if w[0] > w[1] || (w[1] as usize) > total_args {
                return Err(CompileDbError::Bin("invalid arg list offset range".into()));
            }
        }

        let raw_entries = take_pod_slice::<BinEntry>(bytes, &mut off, entry_count)?;

        let blob_end = off.checked_add(string_blob_size).ok_or_else(|| CompileDbError::Bin("blob overflow".into()))?;
        let string_blob = bytes.get(off..blob_end).ok_or_else(|| CompileDbError::Bin("truncated string blob".into()))?;
        if blob_end != bytes.len() {
            return Err(CompileDbError::Bin("trailing bytes".into()));
        }

        let mut strings: Vec<&str> = Vec::with_capacity(string_count);
        for w in string_offsets.windows(2) {
            let (s, e) = (w[0] as usize, w[1] as usize);
            if s > e || e > string_blob_size {
                return Err(CompileDbError::Bin("invalid string offset range".into()));
            }
            let str_slice = std::str::from_utf8(&string_blob[s..e]).map_err(|_| CompileDbError::Bin("invalid UTF-8 in string table".into()))?;
            strings.push(str_slice);
        }

        // Deduplicate (dir_id, arg_list_id) so parse_args only runs once per unique project config.
        let mut pair_to_idx: hashbrown::HashMap<(u32, u32), usize, FxBuildHasher> = Default::default();
        let mut unique_pairs: Vec<(u32, u32)> = Vec::new();
        let mut entry_pairs: Vec<(u32, u32, usize)> = Vec::with_capacity(entry_count);
        for &e in raw_entries.iter() {
            if (e.file_id as usize) >= string_count || (e.dir_id as usize) >= string_count || (e.arg_list_id as usize) >= arg_list_count {
                return Err(CompileDbError::Bin("entry id out of bounds".into()));
            }
            let pair_idx = *pair_to_idx.entry((e.dir_id, e.arg_list_id)).or_insert_with(|| {
                let idx = unique_pairs.len();
                unique_pairs.push((e.dir_id, e.arg_list_id));
                idx
            });
            entry_pairs.push((e.file_id, e.dir_id, pair_idx));
        }

        let rsp_cache = RspCache::default();
        let parsed_pairs: Vec<(FlagSet, u64)> = unique_pairs
            .par_iter()
            .map(|&(dir_id, arg_list_id)| {
                let a0 = arg_list_offsets[arg_list_id as usize] as usize;
                let a1 = arg_list_offsets[arg_list_id as usize + 1] as usize;
                let args: Vec<String> = arg_string_ids[a0..a1].iter().map(|&sid| strings[sid as usize].to_owned()).collect();
                let flags = parse_args_with_rsp(&args, strings[dir_id as usize], Some(&rsp_cache));
                let hash = flags.hash();
                (flags, hash)
            })
            .collect();

        let mut db = Self::default();
        let mut ids: hashbrown::HashMap<u64, FlagsId, FxBuildHasher> = Default::default();
        let mut pair_to_flag_id: Vec<(FlagsId, u64)> = Vec::with_capacity(parsed_pairs.len());
        for (flags, hash) in parsed_pairs {
            let id = match ids.get(&hash) {
                Some(&id) if db.flag_sets[id] == flags => id,
                _ => {
                    let id = db.flag_sets.push(flags);
                    db.flag_hashes.push(hash);
                    ids.insert(hash, id);
                    id
                }
            };
            pair_to_flag_id.push((id, hash));
        }

        db.entries.reserve(entry_count);
        for (file_id, dir_id, pair_idx) in entry_pairs {
            let (flags, flags_hash) = pair_to_flag_id[pair_idx];
            let file = absolutize(strings[dir_id as usize], strings[file_id as usize]);
            db.entries.push(CompileEntry { file, flags, flags_hash });
        }
        db.build_file_index();
        Ok(db)
    }

    /// Encodes `(file, directory, arguments)` entries into `SKCDB001` v1 binary format.
    pub fn encode_bin<'a>(entries: &[(&'a str, &'a str, &'a [&'a str])]) -> Vec<u8> {
        let mut str_map: hashbrown::HashMap<&'a str, u32, FxBuildHasher> = Default::default();
        let mut str_offsets: Vec<u32> = vec![0];
        let mut str_blob: Vec<u8> = Vec::new();
        let mut intern_str = |s: &'a str| -> u32 {
            if let Some(&id) = str_map.get(s) {
                return id;
            }
            let id = (str_offsets.len() - 1) as u32;
            str_blob.extend_from_slice(s.as_bytes());
            str_offsets.push(str_blob.len() as u32);
            str_map.insert(s, id);
            id
        };

        let mut arg_list_map: hashbrown::HashMap<Vec<u32>, u32, FxBuildHasher> = Default::default();
        let mut arg_list_offsets: Vec<u32> = vec![0];
        let mut arg_string_ids: Vec<u32> = Vec::new();
        let mut encoded_entries: Vec<BinEntry> = Vec::with_capacity(entries.len());

        for &(file, dir, args) in entries {
            let file_id = intern_str(file);
            let dir_id = intern_str(dir);
            let trimmed = if args.len() > 1 && args.last().copied() == Some(file) { &args[..args.len() - 1] } else { args };
            let arg_ids: Vec<u32> = trimmed.iter().map(|&a| intern_str(a)).collect();
            let list_id = match arg_list_map.get(&arg_ids) {
                Some(&id) => id,
                None => {
                    let id = (arg_list_offsets.len() - 1) as u32;
                    arg_string_ids.extend_from_slice(&arg_ids);
                    arg_list_offsets.push(arg_string_ids.len() as u32);
                    arg_list_map.insert(arg_ids, id);
                    id
                }
            };
            encoded_entries.push(BinEntry { file_id, dir_id, arg_list_id: list_id });
        }

        let mut payload = Vec::new();
        push_pod_slice(&mut payload, &str_offsets);
        push_pod_slice(&mut payload, &arg_list_offsets);
        push_pod_slice(&mut payload, &arg_string_ids);
        push_pod_slice(&mut payload, &encoded_entries);
        payload.extend_from_slice(&str_blob);

        let hdr = BinHeader {
            magic: *BIN_MAGIC,
            version: BIN_VERSION,
            flags: 0,
            content_hash: fnv1a_64(&payload),
            string_count: (str_offsets.len() - 1) as u32,
            arg_list_count: (arg_list_offsets.len() - 1) as u32,
            entry_count: encoded_entries.len() as u32,
            string_blob_size: str_blob.len() as u32,
        };
        let mut out = Vec::with_capacity(BIN_HEADER_LEN + payload.len());
        push_pod_slice(&mut out, std::slice::from_ref(&hdr));
        out.extend_from_slice(&payload);
        out
    }

    /// Loads a generated `.ninja` build file (see [`crate::workspace::ninja`]).
    pub fn load_ninja(path: impl AsRef<Path>) -> Result<Self, CompileDbError> {
        let path = path.as_ref();
        let src = SourceFile::load(path).map_err(CompileDbError::Load)?;
        let abs = std::path::absolute(path).map_err(|e| CompileDbError::Load(LoadError::Io(e)))?;
        let dir = abs.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Self::from_parsed(crate::workspace::ninja::parse(src.text(), &dir)))
    }

    pub fn from_json(json: &str) -> Result<Self, CompileDbError> {
        let raw: Vec<RawEntry> = serde_json::from_str(json).map_err(CompileDbError::Json)?;

        // Identical flag sets (a thousand distinct ones across tens of thousands of entries) share one
        // Arc, decided here in parallel so the sequential pass below never compares them.
        type Shard = std::sync::Mutex<hashbrown::HashMap<u64, Vec<std::sync::Arc<FlagSet>>, FxBuildHasher>>;
        let interned: Vec<Shard> = (0..64).map(|_| Default::default()).collect();
        let rsp_cache = RspCache::default();
        let parsed: Vec<(String, std::sync::Arc<FlagSet>, u64)> = raw
            .par_iter()
            .map(|e| {
                let args = match (&e.arguments, &e.command) {
                    (Some(a), _) => a.iter().map(|s| s.to_string()).collect(),
                    (None, Some(c)) => split_command(c),
                    (None, None) => Vec::new(),
                };
                let flags = parse_args_with_rsp(&args, &e.directory, Some(&rsp_cache));
                let hash = flags.hash();
                let mut shard = interned[hash as usize % interned.len()].lock().unwrap_or_else(|e| e.into_inner());
                let same = shard.entry(hash).or_default();
                let flags = match same.iter().find(|f| ***f == flags) {
                    Some(f) => f.clone(),
                    None => {
                        let f = std::sync::Arc::new(flags);
                        same.push(f.clone());
                        f
                    }
                };
                drop(shard);
                (absolutize(&e.directory, &e.file), flags, hash)
            })
            .collect();
        Ok(Self::from_parsed(parsed))
    }

    /// Builds the database from `(absolute file, flags, flags hash)` triples.
    pub(crate) fn from_parsed(parsed: Vec<(String, std::sync::Arc<FlagSet>, u64)>) -> Self {
        // Sequential dedupe: one hash probe per entry. Entries sharing an Arc skip the deep compare.
        let mut db = Self::default();
        let mut ids: hashbrown::HashMap<u64, FlagsId, FxBuildHasher> = Default::default();
        // Keeping the Arc alive keeps its address unique.
        let mut by_ptr: hashbrown::HashMap<usize, (FlagsId, std::sync::Arc<FlagSet>), FxBuildHasher> = Default::default();
        db.entries.reserve(parsed.len());
        for (file, flags, hash) in parsed {
            let key = std::sync::Arc::as_ptr(&flags) as usize;
            let id = match by_ptr.get(&key) {
                Some(&(id, _)) => id,
                None => {
                    let id = match ids.get(&hash) {
                        Some(&id) if db.flag_sets[id] == *flags => id,
                        _ => {
                            let id = db.flag_sets.push((*flags).clone());
                            db.flag_hashes.push(hash);
                            ids.insert(hash, id);
                            id
                        }
                    };
                    by_ptr.insert(key, (id, flags));
                    id
                }
            };
            db.entries.push(CompileEntry { file, flags: id, flags_hash: hash });
        }
        db.build_file_index();
        db
    }

    fn build_file_index(&mut self) {
        let Self { entries, by_file, .. } = self;
        *by_file = HashTable::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            let h = hash_path(&e.file);
            if by_file.find(h, |&j| entries[j as usize].file == e.file).is_none() {
                by_file.insert_unique(h, i as u32, |&j| hash_path(&entries[j as usize].file));
            }
        }
    }

    /// Entry for an absolute, `/`-separated path.
    pub fn get(&self, file: &str) -> Option<&CompileEntry> {
        self.index_of(file).map(|i| &self.entries[i])
    }

    pub fn index_of(&self, file: &str) -> Option<usize> {
        self.by_file.find(hash_path(file), |&j| self.entries[j as usize].file == file).map(|&j| j as usize)
    }

    pub fn flags(&self, entry: &CompileEntry) -> &FlagSet {
        &self.flag_sets[entry.flags]
    }

    /// Appends each compiler's built-in include directories (as system dirs)
    /// to the flag sets that use it, so `<windows.h>`, `<vector>` etc. resolve.
    /// Runs the compiler once per distinct (compiler, std) pair, in parallel.
    /// Returns the number of directories discovered.
    pub fn add_system_includes(&mut self) -> usize {
        let mut keys: Vec<(String, Option<String>)> = self
            .flag_sets
            .iter()
            .filter_map(|f| f.compiler.clone().map(|c| (c, f.std.clone())))
            .collect();
        keys.sort();
        keys.dedup();
        let found: Vec<Vec<String>> = keys.par_iter().map(|(c, s)| crate::workspace::sysinc::discover(c, s.as_deref())).collect();
        let total = found.iter().map(Vec::len).sum();
        for f in self.flag_sets.iter_mut() {
            let Some(c) = &f.compiler else { continue };
            let Ok(i) = keys.binary_search(&(c.clone(), f.std.clone())) else { continue };
            if !found[i].is_empty() {
                f.has_discovered_sysinc = true;
            }
            for d in &found[i] {
                if !f.include_dirs.iter().any(|x| &x.path == d) {
                    f.include_dirs.push(IncludeDir { path: d.clone(), kind: IncludeKind::System });
                }
            }
        }
        total
    }

    /// Returns a subset `CompileDb` containing only entries for `paths`.
    /// Paths not directly listed (e.g. headers) inherit the flag set of the
    /// nearest entry by longest common path prefix.
    pub fn subset_for(&self, paths: &[String]) -> Self {
        let mut out = Self::default();
        if self.entries.is_empty() || paths.is_empty() {
            return out;
        }
        let mut flag_map: hashbrown::HashMap<FlagsId, FlagsId, FxBuildHasher> = hashbrown::HashMap::default();
        for raw in paths {
            let mut p = raw.clone();
            crate::pp::vfs::normalize_path(&mut p);
            let h = hash_path(&p);
            if out.by_file.find(h, |&j| out.entries[j as usize].file == p).is_some() {
                continue;
            }
            let src_idx = self
                .index_of(&p)
                .or_else(|| self.entries.iter().position(|e| e.file.eq_ignore_ascii_case(&p)))
                .or_else(|| {
                    let common = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x.eq_ignore_ascii_case(y)).count();
                    self.entries.iter().enumerate().max_by_key(|(_, e)| common(&e.file, &p)).map(|(i, _)| i)
                });
            let Some(src_idx) = src_idx else { continue };
            let src = &self.entries[src_idx];
            let new_fid = *flag_map.entry(src.flags).or_insert_with(|| {
                let fid = out.flag_sets.push(self.flag_sets[src.flags].clone());
                out.flag_hashes.push(self.flag_hashes[src.flags]);
                fid
            });
            let idx = out.entries.len() as u32;
            out.entries.push(CompileEntry { file: p, flags: new_fid, flags_hash: src.flags_hash });
            out.by_file.insert_unique(h, idx, |&j| hash_path(&out.entries[j as usize].file));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::ids::Idx;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn splits_commands() {
        assert_eq!(split_command("clang++ -c a.cpp"), ["clang++", "-c", "a.cpp"]);
        assert_eq!(split_command("  a   b  "), ["a", "b"]);
        assert_eq!(split_command(r#"cc -DNAME=\"x y\" -I"C:\My Dir\inc""#), ["cc", "-DNAME=\"x", "y\"", r"-IC:\My Dir\inc"]);
        assert_eq!(split_command(r#"cc "-DMSG=hello world" ''"#), ["cc", "-DMSG=hello world", ""]);
        assert_eq!(split_command(r"cc C:\src\a.cpp"), ["cc", r"C:\src\a.cpp"]);
        assert!(split_command("").is_empty());
    }

    #[test]
    fn gcc_style_flags() {
        let f = parse_args(
            &v(&[
                "g++", "-I", "inc", "-Iabs/x", "-isystem", "/sys", "-iquote", "q", "-DFOO", "-D", "BAR=2", "-DEMPTY=",
                "-UFOO", "-include", "pch.h", "-std=c++20", "-o", "-DNOT_A_DEFINE", "-c", "a.cpp",
            ]),
            "/proj",
        );
        let dirs: Vec<_> = f.include_dirs.iter().map(|d| (d.path.as_str(), d.kind)).collect();
        assert_eq!(
            dirs,
            [
                ("/proj/inc", IncludeKind::Normal),
                ("/proj/abs/x", IncludeKind::Normal),
                ("/sys", IncludeKind::System),
                ("/proj/q", IncludeKind::Quote)
            ]
        );
        let m: Vec<_> = f.macros.iter().map(|m| (m.name.as_str(), m.value.as_deref(), m.undef)).collect();
        assert_eq!(
            m,
            [("FOO", Some("1"), false), ("BAR", Some("2"), false), ("EMPTY", Some(""), false), ("FOO", None, true)]
        );
        assert_eq!(f.force_includes, [ForceInclude::new("pch.h", "/proj")]);
        assert_eq!(f.std.as_deref(), Some("c++20"));
    }

    #[test]
    fn msvc_style_flags() {
        let f = parse_args(
            &v(&["C:/VS/cl.exe", "/I", "inc", "/DX=1", "/UY", "/FI", "pch.h", "/FIjoined.h", "-FI", "/abs/defs.h", "/std:c++17", "/external:I", "ext", "/c", "a.cpp"]),
            "/p",
        );
        assert_eq!(f.include_dirs.len(), 2);
        assert_eq!(f.include_dirs[1].kind, IncludeKind::System);
        assert_eq!(f.macros.len(), 2);
        assert_eq!(
            f.force_includes,
            [ForceInclude::new("pch.h", "/p"), ForceInclude::new("joined.h", "/p"), ForceInclude::new("/abs/defs.h", "")]
        );
        assert_eq!(f.std.as_deref(), Some("c++17"));
        // Drive-prefixed paths are treated as absolute (no `base`).
        let d = parse_args(&v(&["clang-cl", "/FI", "C:/inc/pre.h"]), "/p");
        assert_eq!(d.force_includes, [ForceInclude::new("C:/inc/pre.h", "")]);
        if cfg!(windows) {
            assert_eq!(ForceInclude::new(r"sub\pch.h", r"C:\proj\build"), ForceInclude { name: "sub/pch.h".into(), base: "C:/proj/build".into() });
        }
    }

    #[test]
    fn slash_args_ignored_for_gcc_drivers() {
        // A source path like /Dev/a.cpp must not parse as `/D ev/a.cpp`,
        // and MSVC `-FI` must not be parsed as a force-include for non-MSVC drivers.
        let f = parse_args(&v(&["clang++", "-c", "/Dev/a.cpp", "/Ifoo", "-FI", "pch.h"]), "/p");
        assert!(f.macros.is_empty() && f.include_dirs.is_empty() && f.force_includes.is_empty());
    }

    #[test]
    fn missing_value_is_tolerated() {
        let f = parse_args(&v(&["cc", "-I"]), "/p");
        assert!(f.include_dirs.is_empty());
        let f = parse_args(&v(&["cc", "-include"]), "/p");
        assert!(f.force_includes.is_empty());
        assert_eq!(parse_args(&[], "/p"), FlagSet::default());
    }

    #[test]
    fn hash_is_order_and_content_sensitive() {
        let a = parse_args(&v(&["cc", "-Ia", "-Ib"]), "/p");
        let b = parse_args(&v(&["cc", "-Ib", "-Ia"]), "/p");
        let c = parse_args(&v(&["cc", "-Ia", "-Ib"]), "/p");
        assert_ne!(a.hash(), b.hash());
        assert_eq!(a.hash(), c.hash());
        let d1 = parse_args(&v(&["cc", "-DA=1"]), "/p");
        let d2 = parse_args(&v(&["cc", "-UA"]), "/p");
        assert_ne!(d1.hash(), d2.hash());
        // Relative force-includes from different directories must not share a hash,
        // while absolute force-includes ignore directory.
        let r1 = parse_args(&v(&["clang-cl", "/FI", "pch.h"]), "/dir1");
        let r2 = parse_args(&v(&["clang-cl", "/FI", "pch.h"]), "/dir2");
        assert_ne!(r1.hash(), r2.hash());
        let a1 = parse_args(&v(&["clang-cl", "/FI", "/abs/pch.h"]), "/dir1");
        let a2 = parse_args(&v(&["clang-cl", "/FI", "/abs/pch.h"]), "/dir2");
        assert_eq!(a1.hash(), a2.hash());
    }

    #[test]
    fn loads_json_and_dedupes_flag_sets() {
        let json = r#"[
          {"directory":"/p","file":"a.cpp","command":"clang++ -Iinc -DX -c a.cpp"},
          {"directory":"/p","file":"/p/sub/b.cpp","arguments":["clang++","-Iinc","-DX","-c","sub/b.cpp"]},
          {"directory":"/p","file":"c.cpp","command":"clang++ -Iother -c c.cpp"},
          {"directory":"/p","file":"a.cpp","command":"clang++ -DDUP -c a.cpp"},
          {"directory":"/p","file":"nocmd.cpp"}
        ]"#;
        let db = CompileDb::from_json(json).unwrap();
        assert_eq!(db.entries.len(), 5);
        assert_eq!(db.flag_sets.len(), 4, "a/b share; c, dup-a, nocmd differ");
        assert_eq!(db.entries[0].flags, db.entries[1].flags);
        let a = db.get("/p/a.cpp").unwrap();
        assert_eq!(db.flags(a).macros[0].name, "X", "first duplicate wins");
        assert_eq!(db.get("/p/sub/b.cpp").unwrap().flags_hash, a.flags_hash);
        assert!(db.get("/p/missing.cpp").is_none());
        assert!(db.flags(db.get("/p/nocmd.cpp").unwrap()).include_dirs.is_empty());
    }

    #[test]
    fn json_errors_and_empty() {
        assert!(matches!(CompileDb::from_json("not json"), Err(CompileDbError::Json(_))));
        assert!(matches!(CompileDb::from_json(r#"[{"file":"x"}]"#), Err(CompileDbError::Json(_))));
        assert_eq!(CompileDb::from_json("[]").unwrap().entries.len(), 0);
        assert!(matches!(CompileDb::load("no/such/compile_commands.json"), Err(CompileDbError::Load(_))));
    }

    #[test]
    fn json_escapes_in_command() {
        let json = r#"[{"directory":"/p","file":"a.cpp","command":"cc -DMSG=\\\"hi\\\" -c a.cpp"}]"#;
        let db = CompileDb::from_json(json).unwrap();
        assert_eq!(db.flag_sets[FlagsId::from_usize(0)].macros[0].value.as_deref(), Some("\"hi\""));
    }

    #[test]
    fn loads_from_disk_via_mmap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compile_commands.json");
        let json = crate::testgen::compile_commands_json(3000, 12);
        std::fs::write(&path, &json).unwrap();
        let db = CompileDb::load(&path).unwrap();
        assert_eq!(db.entries.len(), 3000);
        assert_eq!(db.flag_sets.len(), 12);
        assert!(db.get("/work/engine/src/file1234.cpp").is_some());
    }

    #[test]
    fn subset_for_picks_exact_tu_and_nearest_header_flags() {
        let json = r#"[
          {"directory":"/p","file":"/p/mod_a/a.cpp","command":"clang++ -DMOD_A -Iinc_a -c mod_a/a.cpp"},
          {"directory":"/p","file":"/p/mod_b/b.cpp","command":"clang++ -DMOD_B -Iinc_b -c mod_b/b.cpp"}
        ]"#;
        let db = CompileDb::from_json(json).unwrap();
        assert!(db.subset_for(&[]).entries.is_empty());

        let sub = db.subset_for(&[
            "/p/mod_a/a.cpp".into(),
            "/p/mod_a/a.cpp".into(), // duplicate
            "/p/mod_b/sub/header.h".into(),
        ]);
        assert_eq!(sub.entries.len(), 2);
        let a = sub.get("/p/mod_a/a.cpp").unwrap();
        assert_eq!(sub.flags(a).macros[0].name, "MOD_A");
        let h = sub.get("/p/mod_b/sub/header.h").unwrap();
        assert_eq!(sub.flags(h).macros[0].name, "MOD_B");
    }

    #[test]
    fn bin_roundtrip_dedupes_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("compile_commands.bin");
        let args_a = ["cl.exe", "/I", "inc_a", "/DMOD_A=1", "/std:c++20"];
        let args_b = ["cl.exe", "/I", "inc_b", "/DMOD_B=2", "/std:c++20"];
        let bytes = CompileDb::encode_bin(&[
            ("a1.cpp", "/p", &args_a),
            ("a2.cpp", "/p", &args_a),
            ("b1.cpp", "/p", &args_b),
        ]);
        std::fs::write(&bin_path, &bytes).unwrap();

        let db = CompileDb::load(&bin_path).unwrap();
        assert_eq!(db.entries.len(), 3);
        assert_eq!(db.flag_sets.len(), 2, "a1 and a2 share deduplicated flag set");
        assert_eq!(db.entries[0].flags, db.entries[1].flags);
        assert_ne!(db.entries[0].flags, db.entries[2].flags);
        let a1 = db.get("/p/a1.cpp").unwrap();
        assert_eq!(db.flags(a1).macros[0].name, "MOD_A");
        assert_eq!(db.flags(a1).macros[0].value.as_deref(), Some("1"));
        let b1 = db.get("/p/b1.cpp").unwrap();
        assert_eq!(db.flags(b1).macros[0].name, "MOD_B");

        // Corrupted payload byte must fail content hash validation.
        let mut bad = bytes.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(matches!(CompileDb::from_bin(&bad), Err(CompileDbError::Bin(_))));
        // Bad magic must fail.
        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert!(matches!(CompileDb::from_bin(&bad_magic), Err(CompileDbError::Bin(_))));
    }

    #[test]
    fn expands_response_files_in_args_and_bin() {
        let dir = tempfile::tempdir().unwrap();
        let rsp_path = dir.path().join("UE5_includes.rsp");
        std::fs::write(&rsp_path, "-I\"D:/UE/Engine/Source/Runtime/Core/Public\"\n-I\"D:/UE/With Spaces/Inc\"\n").unwrap();
        let rsp_arg = format!("@{}", rsp_path.to_string_lossy().replace('\\', "/"));

        // Self-referencing cycle must terminate cleanly without overflowing.
        let cycle_path = dir.path().join("cycle.rsp");
        let cycle_arg = format!("@{}", cycle_path.to_string_lossy().replace('\\', "/"));
        std::fs::write(&cycle_path, format!("-IC:/BeforeCycle\n{cycle_arg}\n")).unwrap();

        let args = ["clang-cl", "/c", "-ID:/UE/Module/Private", rsp_arg.as_str(), cycle_arg.as_str(), "a.cpp"];
        let bin_bytes = CompileDb::encode_bin(&[("a.cpp", "/p", &args)]);
        let db = CompileDb::from_bin(&bin_bytes).unwrap();
        let entry = db.get("/p/a.cpp").unwrap();
        let incs: Vec<&str> = db.flags(entry).include_dirs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(incs[0], "D:/UE/Module/Private");
        assert!(incs.contains(&"D:/UE/Engine/Source/Runtime/Core/Public"));
        assert!(incs.contains(&"D:/UE/With Spaces/Inc"));
        assert!(incs.contains(&"C:/BeforeCycle"));
    }
}
