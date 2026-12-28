//! Disk cache in front of a slow provider, typically the ADT one: the
//! sources, the objects the system does not have (`.missing` files), and
//! the answers of lookups like the enhancements of a program or the
//! implementations of an interface, under `lookups/`.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::{Badi, Hook, ObjectKind, Result, Source, SourceError, SourceProvider, SourceRef};

/// The lookups of data definitions. Up to 0.8 they were in
/// `data_definitions` and did not know SQL views, so what is there may be a
/// wrong "none".
const DATA_DEFINITIONS: &str = "cds_definitions";

thread_local! {
    /// answers given in this thread that are not all there is
    static INCOMPLETE: Cell<usize> = const { Cell::new(0) };
}

/// Tells that the lookup running in this thread gets an answer that may
/// not be all there is: the system cannot do it, answers with an error or
/// cuts the answer. Such an answer is not kept in the cache. A note is not
/// enough to tell, it is in the result only once.
pub(crate) fn mark_incomplete() {
    INCOMPLETE.with(|n| n.set(n.get() + 1));
}

/// Runs a lookup and tells whether its answer is complete.
pub(crate) fn completeness<T>(ask: impl FnOnce() -> T) -> (T, bool) {
    let before = INCOMPLETE.with(Cell::get);
    let answer = ask();
    (answer, INCOMPLETE.with(Cell::get) == before)
}

pub struct CachedProvider<P> {
    dir: PathBuf,
    inner: P,
}

impl<P: SourceProvider> CachedProvider<P> {
    /// `dir` should identify the system, e.g. `~/.cache/abap/DEV-100`, since
    /// objects differ between systems and clients.
    pub fn new(dir: impl Into<PathBuf>, inner: P) -> Self {
        CachedProvider {
            dir: dir.into(),
            inner,
        }
    }

    fn path(&self, r: &SourceRef) -> PathBuf {
        // SAP names like `<ICON>`: characters Windows has no file names with
        let mut name = String::new();
        for c in r.name.chars() {
            match c {
                '/' => name.push('#'),
                '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\' => {
                    name.push_str(&format!("%{:02X}", u32::from(c)));
                }
                c => name.push(c),
            }
        }
        if let Some(p) = r.part {
            name.push('.');
            name.push_str(p.as_str());
        }
        let extension = match r.kind {
            ObjectKind::Dtel | ObjectKind::Doma | ObjectKind::Ttyp => "xml",
            ObjectKind::Tabl => "ddl",
            ObjectKind::Ddls => "asddls",
            _ => "abap",
        };
        self.dir
            .join(r.kind.as_str())
            .join(format!("{name}.{extension}"))
    }

    /// Asks the inner provider, and tells whether the answer is one to
    /// keep: it is complete, and came without a new note, by which other
    /// providers than those of this crate tell that it is not.
    fn ask<T>(&self, ask: impl FnOnce() -> Result<T>) -> Result<(T, bool)> {
        let notes = self.inner.notes().len();
        let (answer, complete) = completeness(ask);
        Ok((answer?, complete && self.inner.notes().len() == notes))
    }

    /// The answer to a lookup from the cache, else from `ask`, then kept.
    fn lookup<T: Serialize + DeserializeOwned>(
        &self,
        kind: &str,
        key: &str,
        ask: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if let Some(answer) = self.cached(kind, key) {
            return Ok(answer);
        }
        let (answer, keep) = self.ask(ask)?;
        if keep {
            self.keep(kind, key, &answer)?;
        }
        Ok(answer)
    }

    /// The answers for many names: those cached, the others asked at once
    /// and kept one by one, also that there is none.
    fn lookups<T: Serialize + DeserializeOwned>(
        &self,
        kind: &str,
        names: &[String],
        ask: impl FnOnce(&[String]) -> Result<Option<HashMap<String, T>>>,
    ) -> Result<Option<HashMap<String, T>>> {
        let mut out = HashMap::new();
        let mut unknown = Vec::new();
        for name in names {
            let key = name.to_ascii_uppercase();
            match self.cached::<Option<T>>(kind, &key) {
                Some(Some(answer)) => {
                    out.insert(key, answer);
                }
                Some(None) => {}
                None => unknown.push(key),
            }
        }
        if unknown.is_empty() {
            return Ok(Some(out));
        }
        let (found, keep) = self.ask(|| ask(&unknown))?;
        let Some(found) = found else {
            return Ok(None);
        };
        if keep {
            for key in &unknown {
                self.keep(kind, key, &found.get(key))?;
            }
        }
        out.extend(found);
        Ok(Some(out))
    }

    fn lookup_path(&self, kind: &str, key: &str) -> PathBuf {
        self.dir
            .join("lookups")
            .join(kind)
            .join(format!("{}.json", file_key(key)))
    }

    fn cached<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Option<T> {
        std::fs::read_to_string(self.lookup_path(kind, key))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
    }

    fn keep<T: Serialize>(&self, kind: &str, key: &str, answer: &T) -> Result<()> {
        let text = serde_json::to_string(answer).map_err(|e| SourceError::Other(e.to_string()))?;
        Ok(write_atomic(&self.lookup_path(kind, key), &text)?)
    }

    /// Removes a cached object, or that it is missing, so the next fetch
    /// asks the inner provider.
    pub fn invalidate(&self, r: &SourceRef) -> Result<()> {
        let path = self.path(r);
        for p in [path.with_extension("missing"), path] {
            match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
}

/// A file name for a lookup: the name itself when it is short and plain,
/// else a hash of it.
fn file_key(key: &str) -> String {
    let plain = key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '='));
    if plain && key.len() <= 60 {
        return key.replace('/', "#");
    }
    // FNV-1a, stable across runs and versions
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub(crate) fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // objects load in parallel: a temp file of its own, or two loads of the
    // same object rename each other's file away
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{n}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl<P: SourceProvider> SourceProvider for CachedProvider<P> {
    fn fetch(&self, r: &SourceRef) -> Result<Option<Source>> {
        let path = self.path(r);
        if let Ok(text) = std::fs::read_to_string(&path) {
            return Ok(Some(Source {
                reference: r.clone(),
                text,
                origin: path.display().to_string(),
                cached: true,
            }));
        }
        // the system does not have it: asked once too
        let missing = path.with_extension("missing");
        if missing.exists() {
            return Ok(None);
        }
        let (fetched, complete) = self.ask(|| self.inner.fetch(r))?;
        match &fetched {
            Some(s) => write_atomic(&path, &s.text)?,
            // not when the system could not tell
            None if complete => write_atomic(&missing, "")?,
            None => {}
        }
        Ok(fetched)
    }

    fn function_modules(&self, group: &str) -> Result<Vec<String>> {
        self.inner.function_modules(group)
    }

    fn function_interface(&self, function: &str) -> Result<Option<String>> {
        self.inner.function_interface(function)
    }

    fn function_group(&self, function: &str) -> Result<Option<String>> {
        let key = function.to_ascii_uppercase();
        self.lookup("function_group", &key, || self.inner.function_group(&key))
    }

    fn screens(&self, program: &str) -> Result<Vec<crate::Screen>> {
        self.inner.screens(program)
    }

    fn implementations(&self, interface: &str) -> Result<Vec<String>> {
        let key = interface.to_ascii_uppercase();
        self.lookup("implementations", &key, || self.inner.implementations(&key))
    }

    fn enhancements(&self, programs: &[String], function_modules: &[String]) -> Result<Vec<Hook>> {
        // one question per object: its programs and function modules
        let key = format!(
            "{}|{}",
            programs.join(",").to_ascii_uppercase(),
            function_modules.join(",").to_ascii_uppercase()
        );
        self.lookup("enhancements", &key, || {
            self.inner.enhancements(programs, function_modules)
        })
    }

    fn badi(&self, name: &str) -> Result<Option<Badi>> {
        let key = name.to_ascii_uppercase();
        self.lookup("badis", &key, || self.inner.badi(&key))
    }

    fn classic_badi(&self, interface: &str) -> Result<Option<Badi>> {
        let key = interface.to_ascii_uppercase();
        self.lookup("classic_badis", &key, || self.inner.classic_badi(&key))
    }

    fn exit_interface(&self, exit: &str) -> Result<Option<String>> {
        let key = exit.to_ascii_uppercase();
        self.lookup("exit_interfaces", &key, || self.inner.exit_interface(&key))
    }

    fn infotype_tables(&self) -> Result<Option<HashMap<String, crate::InfotypeTables>>> {
        self.lookup("infotype_tables", "T777D", || self.inner.infotype_tables())
    }

    fn subclasses(&self, class: &str) -> Result<Vec<String>> {
        let key = class.to_ascii_uppercase();
        self.lookup("subclasses", &key, || self.inner.subclasses(&key))
    }

    fn data_definition(&self, entity: &str) -> Result<Option<String>> {
        let key = entity.to_ascii_uppercase();
        self.lookup(DATA_DEFINITIONS, &key, || self.inner.data_definition(&key))
    }

    /// The names cached, the others asked at once; each answer is kept as
    /// that of `data_definition`.
    fn data_definitions(&self, entities: &[String]) -> Result<Option<HashMap<String, String>>> {
        self.lookups(DATA_DEFINITIONS, entities, |ask| {
            self.inner.data_definitions(ask)
        })
    }

    fn view_tables(&self, names: &[String]) -> Result<Option<HashMap<String, Vec<String>>>> {
        self.lookups("dictionary_views", names, |ask| self.inner.view_tables(ask))
    }

    fn notes(&self) -> Vec<String> {
        self.inner.notes()
    }

    fn describe(&self) -> String {
        format!("cache {} -> {}", self.dir.display(), self.inner.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryProvider;

    #[test]
    fn caches_on_disk() {
        let dir = std::env::temp_dir().join(format!("abap-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut mem = MemoryProvider::new();
        mem.insert(SourceRef::class("/ABC/CL_X"), "CLASS /abc/cl_x DEFINITION.");
        let cached = CachedProvider::new(&dir, mem);
        let first = cached
            .fetch(&SourceRef::class("/ABC/CL_X"))
            .unwrap()
            .unwrap();
        assert!(first.origin.starts_with("memory:"));
        let second = cached
            .fetch(&SourceRef::class("/ABC/CL_X"))
            .unwrap()
            .unwrap();
        assert!(second.origin.ends_with("#ABC#CL_X.abap"));
        assert_eq!(second.text, first.text);
        assert!(cached
            .fetch(&SourceRef::class("ZCL_NONE"))
            .unwrap()
            .is_none());
        cached.invalidate(&SourceRef::class("/ABC/CL_X")).unwrap();
        let third = cached
            .fetch(&SourceRef::class("/ABC/CL_X"))
            .unwrap()
            .unwrap();
        assert!(third.origin.starts_with("memory:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `INCLUDE <icon>.`: Windows has no file names with these characters.
    #[test]
    fn names_windows_has_no_files_for() {
        let dir = std::env::temp_dir().join(format!("abap-cache-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut mem = MemoryProvider::new();
        let icon = SourceRef::new(ObjectKind::Prog, "<ICON>");
        mem.insert(icon.clone(), "TYPE-POOLS icon.");
        let cached = CachedProvider::new(&dir, mem);
        let symbol = SourceRef::new(ObjectKind::Prog, "<SYMBOL>");
        for kept in [false, true] {
            assert_eq!(cached.fetch(&icon).unwrap().unwrap().cached, kept);
            assert!(cached.fetch(&symbol).unwrap().is_none());
        }
        assert!(dir.join("PROG/%3CICON%3E.abap").exists());
        assert!(dir.join("PROG/%3CSYMBOL%3E.missing").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembers_what_the_system_does_not_have() {
        let dir = std::env::temp_dir().join(format!("abap-cache-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let counting = Counting {
            inner: MemoryProvider::new(),
            asked: Default::default(),
            fetched: Default::default(),
        };
        let cached = CachedProvider::new(&dir, counting);
        let none = SourceRef::class("ZST_ORDER");
        for _ in 0..2 {
            assert!(cached.fetch(&none).unwrap().is_none());
        }
        let fetched = || {
            cached
                .inner
                .fetched
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!(fetched(), 1);
        assert!(dir.join("CLAS").join("ZST_ORDER.missing").exists());
        // asked again once invalidated
        cached.invalidate(&none).unwrap();
        assert!(cached.fetch(&none).unwrap().is_none());
        assert_eq!(fetched(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Counts the lookups that reach the provider.
    struct Counting {
        inner: MemoryProvider,
        asked: std::sync::atomic::AtomicUsize,
        fetched: std::sync::atomic::AtomicUsize,
    }

    impl SourceProvider for Counting {
        fn fetch(&self, r: &SourceRef) -> Result<Option<Source>> {
            self.fetched
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.fetch(r)
        }

        fn enhancements(
            &self,
            programs: &[String],
            function_modules: &[String],
        ) -> Result<Vec<Hook>> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.enhancements(programs, function_modules)
        }

        fn badi(&self, name: &str) -> Result<Option<Badi>> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.badi(name)
        }

        fn describe(&self) -> String {
            "counting".into()
        }
    }

    #[test]
    fn caches_lookups_on_disk() {
        let dir = std::env::temp_dir().join(format!("abap-cache-lookups-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut mem = MemoryProvider::new();
        mem.insert_hook(Hook {
            enhancement: "ZENH".into(),
            position: r"\PR:ZORDERS\FO:SAVE\SE:END\EI".into(),
            code: "ENHANCEMENT 1 ZENH.\nENDENHANCEMENT.".into(),
            origin: "memory:ZENH".into(),
        });
        let counting = Counting {
            inner: mem,
            asked: Default::default(),
            fetched: Default::default(),
        };
        let cached = CachedProvider::new(&dir, counting);
        let programs = ["ZORDERS".to_string(), "ZORDERS_F01".to_string()];
        for _ in 0..2 {
            let hooks = cached.enhancements(&programs, &[]).unwrap();
            assert_eq!(hooks.len(), 1);
            assert_eq!(hooks[0].enhancement, "ZENH");
            // nothing found is an answer too
            assert!(cached
                .enhancements(&["ZOTHER".into()], &[])
                .unwrap()
                .is_empty());
            assert!(cached.badi("zbadi_none").unwrap().is_none());
        }
        // asked once per question, then from the disk, also by a new cache
        let again = CachedProvider::new(&dir, MemoryProvider::new());
        assert_eq!(again.enhancements(&programs, &[]).unwrap().len(), 1);
        assert_eq!(
            cached.inner.asked.load(std::sync::atomic::Ordering::SeqCst),
            3
        );
        assert_eq!(file_key("ZCL_X"), "ZCL_X");
        assert_eq!(file_key("/ABC/IF_X"), "#ABC#IF_X");
        assert_eq!(file_key("ZORDERS|").len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
