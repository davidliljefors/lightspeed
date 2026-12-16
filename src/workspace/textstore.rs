//! Every indexed file's text, lz4-compressed in memory.
//!
//! Type inference and references re-read the same declaring headers thousands of
//! times per request; this turns those disk reads into a memory copy.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use rayon::prelude::*;

use crate::base::source::SourceFile;
use crate::pp::vfs::path_key;
use crate::query::{Text, TextSource};

struct Packed {
    len: usize,
    data: Box<[u8]>,
    /// Where it came from and the disk timestamp it was read at, to notice changes the file watcher missed.
    path: Box<str>,
    mtime: Option<std::time::SystemTime>,
}

fn mtime_of(path: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn pack(path: &str, text: &str, mtime: Option<std::time::SystemTime>) -> Packed {
    Packed { len: text.len(), data: lz4_flex::block::compress(text.as_bytes()).into_boxed_slice(), path: path.into(), mtime }
}

thread_local! {
    /// Last few unpacked files of this thread: one request asks for the same header over and over.
    static RECENT: RefCell<Vec<(Arc<Packed>, Arc<str>)>> = const { RefCell::new(Vec::new()) };
}
const RECENT_MAX: usize = 8;

fn unpack(p: &Arc<Packed>) -> Option<Arc<str>> {
    if let Some(hit) = RECENT.with(|r| r.borrow().iter().find(|(k, _)| Arc::ptr_eq(k, p)).map(|(_, t)| t.clone())) {
        return Some(hit);
    }
    let bytes = lz4_flex::block::decompress(&p.data, p.len).ok()?;
    let text: Arc<str> = String::from_utf8(bytes).ok()?.into();
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        if r.len() >= RECENT_MAX {
            r.remove(0);
        }
        r.push((p.clone(), text.clone()));
    });
    Some(text)
}

#[derive(Default)]
pub struct TextStore {
    map: RwLock<HashMap<u64, Arc<Packed>>>,
    /// Bumped by every `put`/`remove`, so a slow disk read never overwrites a newer entry.
    epoch: AtomicU64,
    packed_bytes: AtomicUsize,
    raw_bytes: AtomicUsize,
    /// Files [Self::get_checked] found changed on disk behind the store's back; the owner re-indexes them.
    drift: std::sync::Mutex<Vec<String>>,
}

impl TextStore {
    /// The text of `path`, read from disk (and kept) when not stored yet.
    pub fn get(&self, path: &str) -> Option<Arc<str>> {
        let key = path_key(path);
        let hit = self.map.read().ok()?.get(&key).cloned();
        match hit {
            Some(p) => unpack(&p),
            None => unpack(&self.load(path, key)?),
        }
    }

    /// The stored text of path without ever touching the disk.
    pub fn peek(&self, path: &str) -> Option<Arc<str>> {
        let hit = self.map.read().ok()?.get(&path_key(path)).cloned()?;
        unpack(&hit)
    }

    /// Like [Self::get], but a file whose disk timestamp moved since it was stored is reloaded
    /// and reported through [Self::take_drift]: a missed watcher event must not serve stale text.
    pub fn get_checked(&self, path: &str) -> Option<Arc<str>> {
        let hit = self.map.read().ok()?.get(&path_key(path)).cloned();
        if let Some(p) = &hit
            && let Some(seen) = p.mtime
        {
            let now = mtime_of(path);
            if now != Some(seen) {
                if let Ok(mut d) = self.drift.lock()
                    && d.len() < 65536
                {
                    d.push(path.to_owned());
                }
                if now.is_some()
                    && let Ok(src) = SourceFile::load(path)
                {
                    self.put(path, src.text());
                }
            }
        }
        self.get(path)
    }

    /// Paths found changed by [Self::get_checked] since the last call.
    pub fn take_drift(&self) -> Vec<String> {
        self.drift.lock().map(|mut d| std::mem::take(&mut *d)).unwrap_or_default()
    }

    fn load(&self, path: &str, key: u64) -> Option<Arc<Packed>> {
        let epoch = self.epoch.load(Ordering::Acquire);
        let mtime = mtime_of(path);
        let packed = Arc::new(pack(path, SourceFile::load(path).ok()?.text(), mtime));
        let mut map = self.map.write().ok()?;
        if self.epoch.load(Ordering::Acquire) != epoch {
            return Some(packed);
        }
        Some(self.insert(&mut map, key, packed, false))
    }

    fn insert(&self, map: &mut HashMap<u64, Arc<Packed>>, key: u64, packed: Arc<Packed>, replace: bool) -> Arc<Packed> {
        if let Some(old) = map.get(&key) {
            if !replace {
                return old.clone();
            }
            self.packed_bytes.fetch_sub(old.data.len(), Ordering::Relaxed);
            self.raw_bytes.fetch_sub(old.len, Ordering::Relaxed);
        }
        self.packed_bytes.fetch_add(packed.data.len(), Ordering::Relaxed);
        self.raw_bytes.fetch_add(packed.len, Ordering::Relaxed);
        map.insert(key, packed.clone());
        packed
    }

    /// Replaces the stored text of `path` (it changed on disk).
    pub fn put(&self, path: &str, text: &str) {
        let packed = Arc::new(pack(path, text, mtime_of(path)));
        if let Ok(mut map) = self.map.write() {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            self.insert(&mut map, path_key(path), packed, true);
        }
    }

    /// Forgets `path`; the next read goes to disk.
    pub fn remove(&self, path: &str) {
        if let Ok(mut map) = self.map.write() {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            if let Some(old) = map.remove(&path_key(path)) {
                self.packed_bytes.fetch_sub(old.data.len(), Ordering::Relaxed);
                self.raw_bytes.fetch_sub(old.len, Ordering::Relaxed);
            }
        }
    }

    /// Pre-allocates capacity for at least `additional` more entries to avoid rehashing under the write lock.
    pub fn reserve(&self, additional: usize) {
        if let Ok(mut map) = self.map.write() {
            map.reserve(additional);
        }
    }

    /// Loads every file in `paths` that is not stored yet, in parallel.
    pub fn warm(&self, paths: &[String]) {
        paths.par_iter().for_each(|p| {
            let key = path_key(p);
            if !self.map.read().is_ok_and(|m| m.contains_key(&key)) {
                self.load(p, key);
            }
        });
    }

    /// Stored files whose disk timestamp differs from the one they were read at (or that are gone).
    /// Used after the file watcher reports it lost events.
    pub fn stale_paths(&self) -> Vec<String> {
        let snapshot: Vec<(Box<str>, Option<std::time::SystemTime>)> = match self.map.read() {
            Ok(m) => m.values().map(|p| (p.path.clone(), p.mtime)).collect(),
            Err(_) => return Vec::new(),
        };
        snapshot.into_par_iter().filter(|(path, seen)| mtime_of(path) != *seen).map(|(path, _)| path.into_string()).collect()
    }

    /// [Self::stale_paths] on the calling thread, for background sweeps that must not compete with requests.
    pub fn stale_paths_serial(&self) -> Vec<String> {
        let snapshot: Vec<(Box<str>, Option<std::time::SystemTime>)> = match self.map.read() {
            Ok(m) => m.values().map(|p| (p.path.clone(), p.mtime)).collect(),
            Err(_) => return Vec::new(),
        };
        snapshot.into_iter().filter(|(path, seen)| mtime_of(path) != *seen).map(|(path, _)| path.into_string()).collect()
    }

    /// (files, raw bytes, compressed bytes).
    pub fn stats(&self) -> (usize, usize, usize) {
        (self.map.read().map_or(0, |m| m.len()), self.raw_bytes.load(Ordering::Relaxed), self.packed_bytes.load(Ordering::Relaxed))
    }
}

impl TextSource for TextStore {
    fn text(&self, path: &str) -> Option<Text> {
        self.get(path).map(Text::Shared)
    }

    fn text_checked(&self, path: &str) -> Option<Text> {
        self.get_checked(path).map(Text::Shared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_replace_and_remove() {
        let dir = std::env::temp_dir().join(format!("ls_textstore_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.h");
        let path = f.to_string_lossy().replace('\\', "/");
        std::fs::write(&f, "struct A { int x; };\n".repeat(50)).unwrap();
        let s = TextStore::default();
        let first = s.get(&path).unwrap();
        assert_eq!(&*first, "struct A { int x; };\n".repeat(50));
        let (files, raw, packed) = s.stats();
        assert_eq!(files, 1);
        assert!(packed < raw);

        // Served from memory: the file on disk changing does not show until `put`.
        std::fs::write(&f, "changed").unwrap();
        assert_eq!(&*s.get(&path).unwrap(), &*first);
        s.put(&path, "changed");
        assert_eq!(&*s.get(&path).unwrap(), "changed");
        assert_eq!(s.stats().1, "changed".len());

        assert!(s.stale_paths().is_empty());
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(later).unwrap();
        assert_eq!(s.stale_paths(), vec![path.clone()]);
        // Using the file notices the change, serves the new text and reports it.
        assert_eq!(&*s.get_checked(&path).unwrap(), "changed");
        assert_eq!(s.take_drift(), vec![path.clone()]);
        assert!(s.stale_paths().is_empty());

        s.remove(&path);
        assert_eq!(s.stats().0, 0);
        std::fs::write(&f, "again").unwrap();
        assert_eq!(&*s.get(&path).unwrap(), "again");
        assert!(s.get("definitely/not/here.h").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
