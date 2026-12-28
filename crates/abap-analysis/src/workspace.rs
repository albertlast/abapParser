//! Objects loaded through a source provider: include expansion, symbols
//! across the parts of an object, type resolution across objects and the
//! call graph.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use abap_model as m;
use abap_source::{
    Badi, ClassPart, InfotypeTables, ObjectKind, SourceError, SourceProvider, SourceRef,
};
use abap_syntax::{File, StatementKind as K};
use serde::Deserialize;

use crate::calls::{
    includes_interface, method_defined, type_info, CallExtractor, SymbolsResolver, TypeResolver,
    ValueType,
};
use crate::ddic;

/// One parsed source.
pub struct Unit {
    pub reference: SourceRef,
    pub origin: String,
    pub file: File,
    pub symbols: m::FileSymbols,
}

/// All sources of one object with their combined symbols.
pub struct Object {
    pub reference: SourceRef,
    pub units: Vec<Arc<Unit>>,
    pub symbols: m::FileSymbols,
    /// INCLUDEs no provider had
    pub missing_includes: Vec<SourceRef>,
    /// enhancement implementations whose code was put into the sources, with
    /// where the code came from
    pub enhancements: Vec<(String, String)>,
}

/// Which objects calls are followed into, and how many are loaded. Roots
/// are always loaded.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Follow {
    /// name patterns of the objects to load, like `Z*`, or `/ABC/*` for a
    /// custom namespace; `*` for any characters, in any case; all objects
    /// when empty
    pub include: Vec<String>,
    /// name patterns of objects not to load, also when `include` matches
    pub exclude: Vec<String>,
    /// at most this many objects are loaded or looked for, the roots
    /// included
    pub limit: Option<usize>,
    /// at most this many dictionary lookups while typing (data elements,
    /// domains, structures and tables, table types), each name asked once;
    /// 0 for none, then the types stay names; no limit when absent
    pub dictionary: Option<usize>,
    /// load the test classes of classes too (`testclasses`, `CCAU`); test
    /// code does not run in production, so they are left out by default
    pub tests: bool,
}

impl Follow {
    /// Whether an object of this name is loaded.
    pub fn allows(&self, name: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|p| matches(p, name)))
            && !self.exclude.iter().any(|p| matches(p, name))
    }
}

/// Whether `name` matches `pattern`, `*` standing for any characters; case
/// does not matter.
fn matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim().to_ascii_uppercase();
    let name = name.to_ascii_uppercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// How far loading is: objects loaded or looked for so far, and the last.
#[derive(Debug, Clone)]
pub struct Progress {
    pub loaded: usize,
    /// work known to come: the objects of the current level, or the calls
    /// whose targets are looked for, not started yet, and the objects
    /// loading in other threads; what is found may add more
    pub queued: usize,
    /// like `CLAS:ZCL_X`
    pub object: String,
    /// its kind, like `CLAS`
    pub kind: &'static str,
    pub outcome: Outcome,
}

/// What became of an object loaded or looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// fetched from a folder, the host or the system
    Loaded,
    /// read from the disk cache
    Cached,
    /// no source has it
    Missing,
    /// fetching failed, `errors` says why
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Loaded => "loaded",
            Outcome::Cached => "cached",
            Outcome::Missing => "missing",
            Outcome::Error => "error",
        }
    }
}

/// Called after each object loaded, from the loading threads.
pub type ProgressFn = Box<dyn Fn(&Progress) + Send + Sync>;

pub struct Workspace {
    provider: Box<dyn SourceProvider>,
    follow: Follow,
    progress: Option<ProgressFn>,
    cancel: Option<Arc<AtomicBool>>,
    /// objects always loaded: those an analysis starts from
    roots: Mutex<HashSet<SourceRef>>,
    /// objects not loaded, and why: not followed, limit, cancelled
    skipped: Mutex<BTreeMap<SourceRef, m::Unresolved>>,
    /// objects loaded or looked for
    loads: AtomicUsize,
    /// items of the loading step not started yet (see
    /// [`Workspace::queued_map`]), and objects loading
    waiting: AtomicUsize,
    loading: AtomicUsize,
    /// sources whose loading failed
    failed: Mutex<HashSet<SourceRef>>,
    /// sources read from a disk cache
    cached: Mutex<HashSet<SourceRef>>,
    units: Mutex<HashMap<SourceRef, Slot<Unit>>>,
    objects: Mutex<HashMap<SourceRef, Slot<Object>>>,
    /// calls of each object, worked out once
    calls: Mutex<HashMap<SourceRef, Slot<Vec<m::Call>>>>,
    implementations: Mutex<HashMap<String, Vec<String>>>,
    subclasses: Mutex<HashMap<String, Vec<String>>>,
    structures: Mutex<HashMap<String, Option<Arc<ddic::Structure>>>>,
    /// CDS data definitions by entity name, upper case
    cds: Mutex<HashMap<String, Option<Arc<m::CdsDefinition>>>>,
    /// the data definition of each name asked at once with others, `None`
    /// for a name that has none
    data_definitions: Mutex<HashMap<String, Option<String>>>,
    /// the entities the associations of CDS entities lead to
    associations: Mutex<Associations>,
    data_elements: Mutex<HashMap<String, Option<String>>>,
    /// the database tables of HR infotypes, asked once
    infotype_tables: OnceLock<HashMap<String, InfotypeTables>>,
    table_types: Mutex<HashMap<String, Option<m::DataType>>>,
    /// function group -> the work areas of TABLES in its TOP include
    group_work_areas: Mutex<HashMap<String, Vec<String>>>,
    dictionary_types: Mutex<HashMap<String, Option<m::DataType>>>,
    /// failed lookups that only add types, per kind: how many, the first by
    /// name
    lookups_failed: Mutex<BTreeMap<ObjectKind, (usize, String)>>,
    /// dictionary texts that could not be read, per kind: how many, the
    /// first by name with its origin
    unreadable: Mutex<BTreeMap<ObjectKind, (usize, String)>>,
    /// dictionary lookups made, and those not made because of
    /// `follow.dictionary`
    dictionary_asked: AtomicUsize,
    dictionary_skipped: AtomicUsize,
    errors: Mutex<Vec<m::LoadError>>,
}

/// Requests to an SAP system mostly wait on the network: this many loads
/// run at once.
const PARALLEL_LOADS: usize = 8;

/// Loads once: threads asking for the same source wait for one load.
type Slot<T> = Arc<OnceLock<Option<Arc<T>>>>;

fn slot<T>(cache: &Mutex<HashMap<SourceRef, Slot<T>>>, r: &SourceRef) -> Slot<T> {
    cache.lock().unwrap().entry(r.clone()).or_default().clone()
}

thread_local! {
    /// Set in the threads of [`parallel_map`]: work started there runs in
    /// that thread, so no more than [`PARALLEL_LOADS`] requests are open.
    static IN_PARALLEL: Cell<bool> = const { Cell::new(false) };
}

/// `f` of each item in up to [`PARALLEL_LOADS`] threads, results in order.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() < 2 || IN_PARALLEL.with(Cell::get) {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL_LOADS.min(items.len()) {
            scope.spawn(|| {
                IN_PARALLEL.with(|p| p.set(true));
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else {
                        break;
                    };
                    let r = f(item);
                    results.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every item is done"))
        .collect()
}

/// The plain type names declarations and parameters of `symbols` are typed
/// with (`TYPE t`, `TYPE TABLE OF t`, `LINE OF`, `RANGE OF`), lower case;
/// and the names of the types it declares itself.
fn declared_type_names(symbols: &m::FileSymbols) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut named = BTreeSet::new();
    let mut local = BTreeSet::new();
    let mut typing = |t: Option<&m::Typing>, named: &mut BTreeSet<String>| {
        let Some(t) = t else { return };
        if !matches!(
            t.kind,
            m::TypingKind::Type
                | m::TypingKind::Table
                | m::TypingKind::LineOf
                | m::TypingKind::Range
                | m::TypingKind::Structure
        ) {
            return;
        }
        if let Some(name) = t.name.as_deref() {
            let name = name.to_ascii_lowercase();
            if !name.contains(['-', '=', '~', '(', ' '])
                && !is_builtin_type(&name.to_ascii_uppercase())
            {
                named.insert(name);
            }
        }
    };
    fn walk(
        decls: &[m::Declaration],
        named: &mut BTreeSet<String>,
        local: &mut BTreeSet<String>,
        typing: &mut dyn FnMut(Option<&m::Typing>, &mut BTreeSet<String>),
    ) {
        for d in decls {
            if d.kind == m::DeclarationKind::Type {
                local.insert(d.name.to_ascii_lowercase());
            }
            typing(d.typing.as_ref(), named);
            walk(&d.components, named, local, typing);
        }
    }
    walk(&symbols.declarations, &mut named, &mut local, &mut typing);
    for c in &symbols.classes {
        walk(&c.attributes, &mut named, &mut local, &mut typing);
        for mt in &c.methods {
            for p in &mt.parameters {
                typing(p.typing.as_ref(), &mut named);
            }
        }
        for mi in c.implementation.iter().flat_map(|i| &i.methods) {
            walk(&mi.locals, &mut named, &mut local, &mut typing);
        }
    }
    for i in &symbols.interfaces {
        walk(&i.attributes, &mut named, &mut local, &mut typing);
        for mt in &i.methods {
            for p in &mt.parameters {
                typing(p.typing.as_ref(), &mut named);
            }
        }
    }
    for r in symbols.forms.iter().chain(&symbols.function_modules) {
        for p in &r.parameters {
            typing(p.typing.as_ref(), &mut named);
        }
        walk(&r.locals, &mut named, &mut local, &mut typing);
    }
    for o in &symbols.orphan_implementations {
        for mi in &o.implementation.methods {
            walk(&mi.locals, &mut named, &mut local, &mut typing);
        }
    }
    (named, local)
}

/// Classes and interfaces the code of an object names, upper case: after
/// `REF TO`, `INTERFACES`, `INHERITING FROM`, `NEW`, `CAST`, and before `=>`;
/// without its own classes.
fn named_types(object: &Object) -> Vec<String> {
    use abap_syntax::TokenKind as T;
    let own = |n: &str| {
        object
            .symbols
            .classes
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(n))
            || object
                .symbols
                .interfaces
                .iter()
                .any(|i| i.name.eq_ignore_ascii_case(n))
    };
    let mut out = Vec::new();
    for u in &object.units {
        // not native SQL: in AMDP bodies `clnt => :clnt` names an argument
        let t: Vec<&abap_syntax::Token> = u
            .file
            .statements
            .iter()
            .filter(|s| s.kind != abap_syntax::StatementKind::NativeSQL)
            .flat_map(|s| u.file.statement_tokens(s))
            .filter(|t| t.kind != T::Comment)
            .collect();
        for i in 0..t.len() {
            let after = |k: usize, words: &[&str]| {
                k >= words.len()
                    && words
                        .iter()
                        .enumerate()
                        .all(|(n, w)| t[k - words.len() + n].is(w))
            };
            let named = (after(i, &["REF", "TO"])
                || after(i, &["INTERFACES"])
                || after(i, &["INHERITING", "FROM"])
                || after(i, &["NEW"])
                || after(i, &["CAST"]))
                || t.get(i + 1).is_some_and(|n| n.kind == T::StaticArrow);
            let x = t[i];
            let name = x
                .text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/');
            if named && x.kind == T::Identifier && name && !own(&x.text) {
                out.push(x.text.to_ascii_uppercase());
            }
        }
    }
    out
}

/// The program name SAP gives a source: the main program `SAPL<group>` of a
/// function group, the class pool and its includes for a class.
fn program_name(r: &SourceRef) -> String {
    match (r.kind, r.part) {
        (ObjectKind::Fugr, _) => main_program_of_group(&r.name),
        (ObjectKind::Clas, None) => abap_source::class_pool(&r.name),
        (ObjectKind::Clas, Some(part)) => {
            let pool = abap_source::class_pool(&r.name);
            let suffix = match part {
                ClassPart::Definitions => "CCDEF",
                ClassPart::Implementations => "CCIMP",
                ClassPart::Macros => "CCMAC",
                ClassPart::TestClasses => "CCAU",
            };
            format!("{}{suffix}", &pool[..pool.len() - 2])
        }
        _ => r.name.clone(),
    }
}

/// The numbers of the selection screens of an object, four digits: those of
/// `SELECTION-SCREEN BEGIN OF SCREEN n`, and 1000 where PARAMETERS or
/// SELECT-OPTIONS are outside of them.
fn selection_screens(object: &Object) -> Vec<String> {
    let mut out = Vec::new();
    let mut nested = 0;
    for u in &object.units {
        for s in &u.file.statements {
            match s.kind {
                K::SelectionScreen => {
                    let text = u.file.statement_text(s).to_ascii_uppercase();
                    let words: Vec<&str> = text
                        .split(|c: char| c.is_whitespace() || c == '.' || c == ',')
                        .filter(|w| !w.is_empty())
                        .collect();
                    if let Some(at) = words
                        .windows(3)
                        .position(|w| w == ["BEGIN", "OF", "SCREEN"])
                    {
                        if let Some(n) = words.get(at + 3).and_then(|n| n.parse::<u32>().ok()) {
                            out.push(format!("{n:04}"));
                        }
                        nested += 1;
                    } else if words.windows(3).any(|w| w == ["END", "OF", "SCREEN"]) {
                        nested -= 1;
                    }
                }
                K::Parameter | K::SelectOption if nested == 0 => out.push("1000".to_string()),
                _ => {}
            }
        }
    }
    out
}

/// The dialog modules the flow logic of a screen calls, `MODULE x` alone or
/// after `FIELD`, with the event they run at, like `AFTER INPUT`.
fn flow_logic_calls(screen: &abap_source::Screen) -> Vec<m::Call> {
    let file = abap_syntax::parse(&screen.flow_logic);
    let mut event = String::new();
    let mut out = Vec::new();
    for s in &file.statements {
        let tokens: Vec<&abap_syntax::Token> = file.statement_tokens(s).collect();
        let words: Vec<String> = tokens.iter().map(|t| t.text.to_ascii_uppercase()).collect();
        if words.first().is_some_and(|w| w == "PROCESS") {
            event = words[1..]
                .iter()
                .take_while(|w| *w != ".")
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            continue;
        }
        let Some(at) = words.iter().position(|w| w == "MODULE") else {
            continue;
        };
        let Some(name) = tokens.get(at + 1).filter(|t| t.text != ".") else {
            continue;
        };
        let mut options = vec![event.clone()];
        // the additions after the name, words with dashes as written
        let text = file.statement_text(s).to_ascii_uppercase();
        let rest: Vec<&str> = text.split_whitespace().skip(2).collect();
        let rest = format!(" {} ", rest.join(" ").trim_end_matches('.'));
        for o in [
            "AT EXIT-COMMAND",
            "AT CURSOR-SELECTION",
            "ON INPUT",
            "ON REQUEST",
            "ON CHAIN-INPUT",
            "ON CHAIN-REQUEST",
        ] {
            if rest.contains(&format!(" {o} ")) {
                options.push(o.to_string());
            }
        }
        let mut c = crate::calls::new_call(
            m::CallKind::Module,
            name.text.to_ascii_lowercase(),
            false,
            options,
        );
        c.from = Some(m::BlockRef {
            kind: "screen".to_string(),
            name: screen.number.clone(),
            class: None,
        });
        c.text = file.statement_text(s);
        c.span = crate::calls::span_of(&file, s);
        out.push(c);
    }
    out
}

/// `SAPL<group>`, after the namespace of the group: `/ABC/SAPLGRP`.
pub(crate) fn main_program_of_group(group: &str) -> String {
    match group.strip_prefix('/').and_then(|g| g.split_once('/')) {
        Some((ns, name)) => format!("/{ns}/SAPL{name}"),
        None => format!("SAPL{group}"),
    }
}

/// The entity a data source of a CDS view starts from: `ZI_A` for the path
/// `ZI_A._ITEM`.
fn cds_entity(source: &str) -> &str {
    source.split('.').next().unwrap_or(source)
}

/// The entity an association of an entity leads to, by both names in upper
/// case; `None` when it is not known.
type Associations = HashMap<(String, String), Option<String>>;

/// A CDS entity that is a query on other entities and tables; table
/// functions, custom and abstract entities are not.
fn is_cds_view(d: &m::CdsDefinition) -> bool {
    (d.kind.contains("view") || d.kind.contains("hierarchy")) && !d.sources.is_empty()
}

/// The entity of `redirected to [parent|composition child] ZC_X`.
fn redirected_to(text: &str) -> Option<String> {
    let mut words = text.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("redirected") {
        return None;
    }
    let target = words.find(|w| {
        !["to", "parent", "composition", "child"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    })?;
    let name = target.split('(').next().unwrap_or(target);
    Some(name.to_ascii_uppercase())
}

/// Classes a BAdI runs: those of its active implementations, else its
/// fallback class.
pub(crate) fn badi_classes(b: &Badi) -> Vec<String> {
    if b.implementations.is_empty() {
        b.fallback.iter().cloned().collect()
    } else {
        b.implementations.clone()
    }
}

/// Implementations of an interface named by a provider are checked against
/// their sources up to this many.
const MAX_CHECKED_IMPLEMENTATIONS: usize = 50;

/// Includes may include each other in cycles; expansion stops here.
const MAX_INCLUDES: usize = 500;

/// The implicit superclass of all classes, `TYPE REF TO object`; it has no
/// source, and an SAP system answers a request for it with an error.
const ROOT_CLASS: &str = "OBJECT";

/// Built-in and generic types, never looked up in the dictionary.
fn is_builtin_type(name: &str) -> bool {
    const BUILTIN: &[&str] = &[
        "ANY",
        "B",
        "C",
        "CLIKE",
        "CSEQUENCE",
        "D",
        "DATA",
        "DECFLOAT",
        "DECFLOAT16",
        "DECFLOAT34",
        "F",
        "I",
        "INT8",
        "N",
        "NUMERIC",
        "OBJECT",
        "P",
        "S",
        "SIMPLE",
        "STRING",
        "T",
        "UTCLONG",
        "X",
        "XSEQUENCE",
        "XSTRING",
        "ABAP_BOOL",
        "TABLE",
        "INDEX",
        "STANDARD",
    ];
    BUILTIN.contains(&name) || name.contains("=>") || name.contains('~')
}

fn is_root_class(r: &SourceRef) -> bool {
    r.kind == ObjectKind::Clas && r.name.eq_ignore_ascii_case(ROOT_CLASS)
}

impl Workspace {
    pub fn new(provider: Box<dyn SourceProvider>) -> Self {
        Workspace {
            provider,
            follow: Follow::default(),
            progress: None,
            cancel: None,
            roots: Mutex::new(HashSet::new()),
            skipped: Mutex::new(BTreeMap::new()),
            loads: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            loading: AtomicUsize::new(0),
            failed: Mutex::new(HashSet::new()),
            cached: Mutex::new(HashSet::new()),
            units: Mutex::new(HashMap::new()),
            objects: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
            implementations: Mutex::new(HashMap::new()),
            subclasses: Mutex::new(HashMap::new()),
            structures: Mutex::new(HashMap::new()),
            cds: Mutex::new(HashMap::new()),
            data_definitions: Mutex::new(HashMap::new()),
            infotype_tables: OnceLock::new(),
            associations: Mutex::new(HashMap::new()),
            data_elements: Mutex::new(HashMap::new()),
            table_types: Mutex::new(HashMap::new()),
            group_work_areas: Mutex::new(HashMap::new()),
            dictionary_types: Mutex::new(HashMap::new()),
            lookups_failed: Mutex::new(BTreeMap::new()),
            unreadable: Mutex::new(BTreeMap::new()),
            dictionary_asked: AtomicUsize::new(0),
            dictionary_skipped: AtomicUsize::new(0),
            errors: Mutex::new(Vec::new()),
        }
    }

    /// Loads only the objects `follow` allows, the roots always.
    pub fn with_follow(mut self, follow: Follow) -> Self {
        self.follow = follow;
        self
    }

    /// Calls `progress` after each object loaded or looked for.
    pub fn with_progress(mut self, progress: ProgressFn) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Loads nothing more once `cancel` is set; analyses then finish with
    /// what they have, and logic analyzes no more procedures.
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Objects an analysis starts from: loaded whatever `follow` says.
    pub fn add_roots(&self, roots: &[SourceRef]) {
        let mut set = self.roots.lock().unwrap();
        set.extend(roots.iter().map(SourceRef::object));
    }

    /// An object asked for by name, loaded whatever `follow` says.
    pub fn root(&self, r: &SourceRef) -> Option<Arc<Object>> {
        self.add_roots(std::slice::from_ref(r));
        self.object(r)
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }

    fn skip(&self, r: &SourceRef, why: m::Unresolved) {
        self.skipped.lock().unwrap().entry(r.clone()).or_insert(why);
    }

    /// Why an object was not loaded, when `follow`, the limit or
    /// cancelling kept it out.
    pub fn skip_reason(&self, r: &SourceRef) -> Option<m::Unresolved> {
        self.skipped.lock().unwrap().get(&r.object()).copied()
    }

    /// Objects not loaded because of `follow`, the limit or cancelling.
    pub fn skipped(&self) -> Vec<m::Skipped> {
        self.skipped
            .lock()
            .unwrap()
            .iter()
            .map(|(r, reason)| m::Skipped {
                object: r.to_string(),
                reason: *reason,
            })
            .collect()
    }

    /// Whether loading this source failed with an error.
    pub(crate) fn failed(&self, r: &SourceRef) -> bool {
        self.failed.lock().unwrap().contains(r)
    }

    /// Provider errors so far, e.g. failed authorization.
    pub fn errors(&self) -> Vec<m::LoadError> {
        self.errors.lock().unwrap().clone()
    }

    /// An error of a source; of a table type or type group, which only add
    /// types, a note instead.
    fn record_of(&self, r: &SourceRef, e: &SourceError) {
        if matches!(
            r.kind,
            ObjectKind::Ttyp | ObjectKind::Type | ObjectKind::Dtel | ObjectKind::Doma
        ) {
            let mut failed = self.lookups_failed.lock().unwrap();
            count_first(&mut failed, r.kind, format!("{r}: {e}"));
            return;
        }
        self.record(r.to_string(), e);
    }

    fn record(&self, object: String, e: &SourceError) {
        let (code, status) = match e {
            SourceError::Io(_) => (m::ErrorCode::Io, None),
            SourceError::Http { status, .. } => (m::ErrorCode::Http, Some(*status)),
            SourceError::Auth { .. } => (m::ErrorCode::Auth, None),
            SourceError::Network(_) => (m::ErrorCode::Network, None),
            SourceError::Other(_) => (m::ErrorCode::Other, None),
        };
        self.errors.lock().unwrap().push(m::LoadError {
            code,
            object,
            cause: e.to_string(),
            retryable: e.retryable(),
            status,
        });
    }

    /// Lookups the system could not do, once each, like
    /// `enhancements: not available (...)`, and whether the limit or
    /// cancelling stopped loading. Not errors.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = self.provider.notes();
        let skipped = self.skipped.lock().unwrap();
        let beyond = skipped
            .values()
            .filter(|w| **w == m::Unresolved::Limit)
            .count();
        if let (Some(limit), true) = (self.follow.limit, beyond > 0) {
            // objects looked for count, also those no provider has
            let found = self
                .objects
                .lock()
                .unwrap()
                .values()
                .filter(|s| s.get().is_some_and(Option::is_some))
                .count();
            notes.push(format!(
                "limit: {limit} objects looked for ({found} found), {beyond} more were not loaded"
            ));
        }
        let not_asked = self.dictionary_skipped.load(Ordering::SeqCst);
        if let (Some(limit), true) = (self.follow.dictionary, not_asked > 0) {
            notes.push(format!(
                "dictionary: limit of {limit} lookups, {not_asked} more were not made, their types stay names"
            ));
        }
        if skipped.values().any(|w| *w == m::Unresolved::Cancelled) {
            notes.push("cancelled: objects after it were not loaded".to_string());
        }
        let what = |kind: &ObjectKind| match kind {
            ObjectKind::Ttyp => "table types",
            ObjectKind::Dtel => "data elements",
            ObjectKind::Doma => "domains",
            ObjectKind::Tabl => "structures",
            _ => "type groups",
        };
        for (kind, (count, first)) in self.lookups_failed.lock().unwrap().iter() {
            notes.push(format!(
                "{}: {count} lookups failed, their types stay names (first: {first})",
                what(kind)
            ));
        }
        for (kind, (count, first)) in self.unreadable.lock().unwrap().iter() {
            notes.push(format!(
                "{}: {count} texts could not be read, their types stay names (first: {first})",
                what(kind)
            ));
        }
        notes.sort();
        notes.dedup();
        notes
    }

    /// One source, parsed; `None` if no provider has it or fetching failed.
    pub fn unit(&self, r: &SourceRef) -> Option<Arc<Unit>> {
        let slot = slot(&self.units, r);
        slot.get_or_init(|| self.load_unit(r)).clone()
    }

    fn load_unit(&self, r: &SourceRef) -> Option<Arc<Unit>> {
        match self.provider.fetch(r) {
            Ok(Some(source)) => {
                if source.cached {
                    self.cached.lock().unwrap().insert(r.clone());
                }
                let file = abap_syntax::parse(&source.text);
                let mut symbols = crate::symbols_of(&file);
                if r.kind == ObjectKind::Func {
                    self.complete_signature(&r.name, &mut symbols);
                }
                Some(Arc::new(Unit {
                    reference: r.clone(),
                    origin: source.origin,
                    file,
                    symbols,
                }))
            }
            Ok(None) => None,
            Err(e) => {
                self.record_of(r, &e);
                self.failed.lock().unwrap().insert(r.clone());
                None
            }
        }
    }

    /// The signature of a function module whose source has none, from the
    /// XML of its function group.
    fn complete_signature(&self, function: &str, symbols: &mut m::FileSymbols) {
        let Some(f) = symbols
            .function_modules
            .iter_mut()
            .find(|f| f.name.eq_ignore_ascii_case(function))
        else {
            return;
        };
        if !f.parameters.is_empty() || !f.exceptions.is_empty() {
            return;
        }
        let Ok(Some(xml)) = self.provider.function_interface(function) else {
            return;
        };
        let Some(source) = crate::fugr::interface_source(&xml, function) else {
            return;
        };
        let parsed = crate::symbols_of(&abap_syntax::parse(&source));
        if let Some(g) = parsed.function_modules.into_iter().next() {
            f.parameters = g.parameters;
            f.exceptions = g.exceptions;
        }
    }

    /// The text of a dictionary type, `None` if no provider has it.
    fn fetch_text(&self, r: &SourceRef) -> Option<String> {
        self.fetch_dictionary(r).map(|s| s.text)
    }

    /// The source of a dictionary type, `None` if no provider has it or
    /// `follow.dictionary` allows no more lookups.
    fn fetch_dictionary(&self, r: &SourceRef) -> Option<abap_source::Source> {
        if let Some(limit) = self.follow.dictionary {
            if self.dictionary_asked.fetch_add(1, Ordering::SeqCst) >= limit {
                self.dictionary_skipped.fetch_add(1, Ordering::SeqCst);
                return None;
            }
        }
        match self.provider.fetch(r) {
            Ok(s) => s,
            Err(e) => {
                self.record_of(r, &e);
                None
            }
        }
    }

    /// A dictionary type fetched and parsed; `None` if no provider has it
    /// or its text could not be read, which a note counts.
    fn read<T>(&self, r: &SourceRef, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
        let source = self.fetch_dictionary(r)?;
        self.parsed(&source, parse)
    }

    /// The text of a dictionary type parsed; one that gives nothing is
    /// counted for the note.
    fn parsed<T>(
        &self,
        source: &abap_source::Source,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> Option<T> {
        let out = parse(&source.text);
        if out.is_none() {
            let r = &source.reference;
            let mut unreadable = self.unreadable.lock().unwrap();
            count_first(
                &mut unreadable,
                r.kind,
                format!("{r} from {}", source.origin),
            );
        }
        out
    }

    /// The CDS data definition of an entity, `None` when no provider has a
    /// data definition of that name or the follow patterns do not allow it;
    /// each name is asked once, counted as a dictionary lookup.
    pub fn cds(&self, name: &str) -> Option<Arc<m::CdsDefinition>> {
        let key = name.to_ascii_uppercase();
        if let Some(d) = self.cds.lock().unwrap().get(&key) {
            return d.clone();
        }
        let known = self.data_definitions.lock().unwrap().get(&key).cloned();
        let d = if !self.follow.allows(&key) {
            None
        } else if let Some(known) = known {
            // asked with others: no request for a name without one
            known
                .and_then(|ddls| self.fetch_dictionary(&SourceRef::data_definition(&ddls)))
                .map(|s| Arc::new(abap_sql::cds::parse(&s.text)))
        } else {
            // DDIC-based views and table functions may be named otherwise
            // than their data definition
            let r = SourceRef::data_definition(&key);
            self.fetch_dictionary(&r)
                .or_else(|| match self.provider.data_definition(&key) {
                    Ok(Some(ddls)) if ddls != key => {
                        self.fetch_dictionary(&SourceRef::data_definition(&ddls))
                    }
                    Ok(_) => None,
                    Err(e) => {
                        self.record_of(&r, &e);
                        None
                    }
                })
                .map(|s| Arc::new(abap_sql::cds::parse(&s.text)))
        };
        self.cds.lock().unwrap().insert(key, d.clone());
        d
    }

    /// Asks the provider at once which of the names are CDS entities, so
    /// that [`Workspace::cds`] needs no request for the others: on SAP
    /// systems one query of DDLDEPENDENCY instead of a GET of a data
    /// definition and a query for each table. Providers that cannot tell
    /// leave each name to be asked by itself.
    fn ask_data_definitions<'n>(&self, names: impl IntoIterator<Item = &'n str>) {
        if self.follow.dictionary == Some(0) {
            return;
        }
        let names: Vec<String> = {
            let cds = self.cds.lock().unwrap();
            let known = self.data_definitions.lock().unwrap();
            let mut names: Vec<String> = names
                .into_iter()
                .map(|n| n.to_ascii_uppercase())
                .filter(|n| !cds.contains_key(n) && !known.contains_key(n))
                .collect();
            names.sort();
            names.dedup();
            names
        };
        if names.is_empty() {
            return;
        }
        if let Ok(Some(found)) = self.provider.data_definitions(&names) {
            let mut known = self.data_definitions.lock().unwrap();
            for n in names {
                let ddls = found.get(&n).cloned();
                known.insert(n, ddls);
            }
        }
    }

    /// The views among the names, with the database tables behind them.
    /// The data definitions are read level by level, so that one query
    /// tells for all names of a level which are CDS entities.
    pub fn views(&self, names: impl IntoIterator<Item = String>) -> Vec<m::ViewTables> {
        /// what a name in a FROM clause is
        enum Source {
            Table,
            /// with what it reads
            View(Option<Arc<m::CdsDefinition>>, BTreeSet<String>),
            /// a CDS entity whose tables are not known
            Unknown,
        }
        if self.follow.dictionary == Some(0) {
            return Vec::new();
        }
        let roots: BTreeSet<String> = names.into_iter().map(|n| n.to_ascii_uppercase()).collect();
        let mut sources: BTreeMap<String, Source> = BTreeMap::new();
        let mut level: BTreeSet<String> = roots.clone();
        // views whose associations are looked at: their targets are found
        // in the definitions of what they read, so after those are there
        let mut looked_at: HashSet<String> = HashSet::new();
        while !level.is_empty() && !self.cancelled() {
            self.ask_data_definitions(level.iter().map(String::as_str));
            let mut next = BTreeSet::new();
            for name in std::mem::take(&mut level) {
                let source = match self.cds(&name) {
                    Some(d) if is_cds_view(&d) => {
                        let reads: BTreeSet<String> = d
                            .sources
                            .iter()
                            .map(|s| cds_entity(&s.name).to_string())
                            .collect();
                        next.extend(reads.iter().cloned());
                        Source::View(Some(d), reads)
                    }
                    Some(d) if d.kind.contains("table entity") => Source::Table,
                    Some(_) => Source::Unknown,
                    None if self.is_cds_entity(&name) => Source::Unknown,
                    None => Source::Table,
                };
                sources.insert(name, source);
            }
            next.retain(|n| !sources.contains_key(n));
            if next.is_empty() {
                for (name, source) in &mut sources {
                    let Source::View(Some(d), reads) = source else {
                        continue;
                    };
                    if !looked_at.insert(name.clone()) {
                        continue;
                    }
                    for path in abap_sql::cds::association_paths(d) {
                        reads.extend(self.association_targets(d, &path, &mut HashMap::new()));
                    }
                    next.extend(reads.iter().cloned());
                }
                next.retain(|n| !sources.contains_key(n));
            }
            level = next;
        }
        // the others may be views of the ABAP Dictionary
        let tables: Vec<String> = sources
            .iter()
            .filter(|(_, s)| matches!(s, Source::Table))
            .map(|(n, _)| n.clone())
            .collect();
        if !tables.is_empty() {
            match self.provider.view_tables(&tables) {
                Ok(found) => {
                    for (view, reads) in found.into_iter().flatten() {
                        let reads = reads.into_iter().filter(|t| *t != view).collect();
                        sources.insert(view, Source::View(None, reads));
                    }
                }
                Err(e) => self.record("dictionary views".to_string(), &e),
            }
        }
        let mut out = Vec::new();
        for root in roots {
            let definition = match sources.get(&root) {
                Some(Source::View(definition, _)) => definition.as_ref(),
                // not loaded: by the follow patterns, or a limit
                Some(Source::Unknown) if self.cds(&root).is_none() => None,
                _ => continue,
            };
            let (mut tables, mut unknown) = (BTreeSet::new(), BTreeSet::new());
            let mut seen = HashSet::new();
            let mut todo = vec![root.clone()];
            while let Some(name) = todo.pop() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                match sources.get(&name) {
                    Some(Source::View(_, reads)) => todo.extend(reads.iter().cloned()),
                    Some(Source::Unknown) => {
                        unknown.insert(name);
                    }
                    Some(Source::Table) | None => {
                        tables.insert(name);
                    }
                }
            }
            let entity = definition.map(|d| d.name.to_ascii_uppercase());
            out.push(m::ViewTables {
                entity: entity.filter(|e| *e != root),
                name: root,
                tables: tables.into_iter().collect(),
                unknown: unknown.into_iter().collect(),
            });
        }
        out
    }

    /// A data definition defines the entity, whether it was loaded or not.
    fn is_cds_entity(&self, name: &str) -> bool {
        let known = self.data_definitions.lock().unwrap();
        known.get(name).is_some_and(Option::is_some)
    }

    /// The entities the associations of a path in a CDS view lead to, as
    /// far as they are known.
    fn association_targets(
        &self,
        d: &m::CdsDefinition,
        path: &abap_sql::cds::Path,
        seen: &mut Associations,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut entity = path.source.as_deref().map(|s| match s.split_once('.') {
            // a source that is a path itself: FROM entity._association
            Some((first, rest)) => {
                let path = abap_sql::cds::Path {
                    source: Some(first.to_string()),
                    parts: rest.split('.').map(str::to_string).collect(),
                };
                let targets = self.association_targets(d, &path, seen);
                targets.last().cloned().unwrap_or_default()
            }
            None => s.to_string(),
        });
        for association in &path.parts {
            let target = match &entity {
                Some(e) => self.association_target(e, association, seen),
                None => {
                    // each select of a UNION may define one of the name
                    let own = d
                        .associations
                        .iter()
                        .filter(|a| a.name.eq_ignore_ascii_case(association));
                    let mut own: Vec<String> = own.map(|a| a.target.clone()).collect();
                    let last = own.pop();
                    out.extend(own);
                    last.or_else(|| {
                        d.sources.iter().find_map(|s| {
                            self.association_target(cds_entity(&s.name), association, seen)
                        })
                    })
                }
            };
            let Some(target) = target else { break };
            out.push(target.clone());
            entity = Some(target);
        }
        out
    }

    /// The entity an association of a CDS entity leads to: its own, one it
    /// exposes under this name, or one of its data sources.
    /// `seen` has those looked for on the way, so a cycle ends.
    fn association_target(
        &self,
        entity: &str,
        name: &str,
        seen: &mut Associations,
    ) -> Option<String> {
        let key = (entity.to_ascii_uppercase(), name.to_ascii_uppercase());
        if let Some(target) = seen.get(&key) {
            return target.clone();
        }
        if let Some(target) = self.associations.lock().unwrap().get(&key) {
            return target.clone();
        }
        let first = seen.is_empty();
        seen.insert(key.clone(), None);
        let target = self.find_association_target(entity, name, seen);
        seen.insert(key.clone(), target.clone());
        // "not known" on the way may only be the end of a cycle
        if first || target.is_some() {
            self.associations
                .lock()
                .unwrap()
                .insert(key, target.clone());
        }
        target
    }

    fn find_association_target(
        &self,
        entity: &str,
        name: &str,
        seen: &mut Associations,
    ) -> Option<String> {
        self.ask_data_definitions([entity]);
        let d = self.cds(entity)?;
        let named = |n: &str| n.eq_ignore_ascii_case(name);
        let own = d.associations.iter().find(|a| named(&a.name));
        let element = d.elements.iter().find(|e| named(&e.name));
        if let Some(e) = element {
            if let Some(target) = redirected_to(&e.text) {
                return Some(target);
            }
            let path = abap_sql::cds::element_path(&d, e);
            let itself = |p: &abap_sql::cds::Path| {
                p.source.is_none() && matches!(p.parts.as_slice(), [one] if named(one))
            };
            if let Some(path) = path.filter(|p| !itself(p)) {
                let targets = self.association_targets(&d, &path, seen);
                if targets.len() >= path.parts.len() {
                    return targets.last().cloned();
                }
            }
        }
        if let Some(a) = own {
            return Some(a.target.clone());
        }
        d.sources
            .iter()
            .find_map(|s| self.association_target(cds_entity(&s.name), name, seen))
    }

    /// The entities a database statement reads through path expressions,
    /// `\_text` of `SELECT \_text-name FROM i_country`, upper case.
    pub(crate) fn path_entities(&self, access: &m::DbAccess) -> Vec<String> {
        let of_sources = access
            .tables
            .iter()
            .filter_map(|t| Some((Some(&t.name), t.path.as_ref()?)));
        let of_columns = access
            .association_paths
            .iter()
            .map(|p| (p.table.as_ref(), &p.path));
        let mut out: Vec<String> = Vec::new();
        for (table, path) in of_sources.chain(of_columns) {
            let parts: Vec<&str> = path.split('\\').filter(|p| !p.is_empty()).collect();
            let starts: Vec<&String> = match table {
                Some(t) => vec![t],
                None => access.tables.iter().map(|t| &t.name).collect(),
            };
            for start in starts {
                let mut entity = start.to_ascii_uppercase();
                for part in &parts {
                    let Some(target) = self.association_target(&entity, part, &mut HashMap::new())
                    else {
                        break;
                    };
                    if !out.contains(&target) {
                        out.push(target.clone());
                    }
                    entity = target;
                }
            }
        }
        out
    }

    /// The CDS table functions a database statement reads, directly or
    /// through CDS views: each with its AMDP method, `class=>method`, and
    /// the entities on the way, the named data source first.
    fn table_functions(&self, source: &str) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        let mut path = Vec::new();
        self.reach_table_functions(source, &mut path, &mut out);
        out
    }

    fn reach_table_functions(
        &self,
        name: &str,
        path: &mut Vec<String>,
        out: &mut Vec<(String, Vec<String>)>,
    ) {
        let key = name.to_ascii_uppercase();
        // views on views stop somewhere; a cycle would be an error of the system
        if path.len() >= 10 || path.contains(&key) {
            return;
        }
        let Some(d) = self.cds(&key) else { return };
        path.push(key);
        if d.kind.contains("table function") {
            if let Some(method) = d.implemented_by.as_ref().filter(|m| m.contains("=>")) {
                out.push((method.clone(), path.clone()));
            }
        } else {
            for s in &d.sources {
                self.reach_table_functions(cds_entity(&s.name), path, out);
            }
        }
        path.pop();
    }

    /// Reads the data definitions of the CDS entities among the names, and
    /// of those they select from, level by level: one query per level
    /// tells which names have one.
    fn load_data_definitions(&self, names: impl IntoIterator<Item = String>) {
        let mut level: BTreeSet<String> = names.into_iter().collect();
        let mut seen: HashSet<String> = level.iter().cloned().collect();
        while !level.is_empty() && !self.cancelled() {
            self.ask_data_definitions(level.iter().map(String::as_str));
            let mut next = BTreeSet::new();
            for d in level.iter().filter_map(|n| self.cds(n)) {
                if !d.kind.contains("table function") {
                    let sources = d.sources.iter().map(|s| cds_entity(&s.name).to_string());
                    next.extend(sources.filter(|s| seen.insert(s.clone())));
                }
            }
            level = next;
        }
    }

    /// Calls of the AMDP methods of the CDS table functions that the ABAP
    /// SQL statements of a source read, directly or through CDS views.
    fn table_function_calls(&self, file: &abap_syntax::File, unit: &str) -> Vec<m::Call> {
        let blocks = crate::context::statement_blocks(file);
        let accesses: Vec<Option<m::DbAccess>> = file
            .statements
            .iter()
            .map(|s| abap_sql::parse_statement(file, s))
            .collect();
        self.load_data_definitions(
            accesses
                .iter()
                .flatten()
                .flat_map(|a| &a.tables)
                .filter(|t| {
                    !t.dynamic
                        && !matches!(t.role, m::DbTableRole::Cte | m::DbTableRole::InternalTable)
                })
                .map(|t| t.name.to_ascii_uppercase()),
        );
        let mut out = Vec::new();
        for (i, s) in file.statements.iter().enumerate() {
            let Some(access) = accesses[i].as_ref() else {
                continue;
            };
            let mut seen = BTreeSet::new();
            for t in &access.tables {
                if t.dynamic
                    || matches!(t.role, m::DbTableRole::Cte | m::DbTableRole::InternalTable)
                    || !seen.insert(t.name.to_ascii_uppercase())
                {
                    continue;
                }
                for (method, through) in self.table_functions(&t.name) {
                    let Some((class, name)) = method.split_once("=>") else {
                        continue;
                    };
                    let mut c = crate::calls::new_call(
                        m::CallKind::Method,
                        name.to_ascii_lowercase(),
                        false,
                        vec!["TABLE FUNCTION".to_string()],
                    );
                    c.class = Some(class.to_ascii_uppercase());
                    c.receiver = Some(class.to_ascii_uppercase());
                    c.is_static = true;
                    c.through = through;
                    c.from = blocks[i].clone();
                    c.unit = Some(unit.to_string());
                    c.text = file.statement_text(s);
                    c.span = crate::calls::span_of(file, s);
                    out.push(c);
                }
            }
        }
        out
    }

    /// A dictionary structure or table.
    pub fn structure(&self, name: &str) -> Option<Arc<ddic::Structure>> {
        let key = name.to_ascii_uppercase();
        if let Some(s) = self.structures.lock().unwrap().get(&key) {
            return s.clone();
        }
        let s = if is_builtin_type(&key) {
            None
        } else {
            self.read(&SourceRef::table(&key), ddic::structure)
                .map(Arc::new)
        };
        self.structures.lock().unwrap().insert(key, s.clone());
        s
    }

    /// The line type of a dictionary table type, like `string` of
    /// `string_table`.
    pub fn table_type_line(&self, name: &str) -> Option<m::DataType> {
        let key = name.to_ascii_uppercase();
        if let Some(t) = self.table_types.lock().unwrap().get(&key) {
            return t.clone();
        }
        let t = if is_builtin_type(&key) {
            None
        } else {
            self.read(&SourceRef::table_type(&key), ddic::table_type_line)
        };
        self.table_types.lock().unwrap().insert(key, t.clone());
        t
    }

    /// The type of a dictionary type other than a table type: that of a
    /// data element, through its domain where abapGit keeps the type there,
    /// or a structure or table. `None` if no provider has it.
    pub fn dictionary_type(&self, name: &str) -> Option<m::DataType> {
        let key = name.to_ascii_uppercase();
        if let Some(t) = self.dictionary_types.lock().unwrap().get(&key) {
            return t.clone();
        }
        let t = if is_builtin_type(&key) || key.contains(['-', '=', ' ', '~']) {
            None
        } else {
            self.load_dictionary_type(&key)
        };
        self.dictionary_types.lock().unwrap().insert(key, t.clone());
        t
    }

    fn load_dictionary_type(&self, key: &str) -> Option<m::DataType> {
        if let Some(source) = self.fetch_dictionary(&SourceRef::data_element(key)) {
            let ty = match self.parsed(&source, ddic::data_element)? {
                ddic::Element::Type(t) => t,
                ddic::Element::Domain(d) => self.read(&SourceRef::domain(&d), ddic::domain_type)?,
                ddic::Element::Reference(r) => return Some(r),
            };
            return Some(m::DataType {
                data_element: Some(key.to_string()),
                ..ty
            });
        }
        self.structure(key).map(|_| m::DataType {
            name: Some(key.to_ascii_lowercase()),
            ..crate::types::structure()
        })
    }

    /// The type of a component of a dictionary structure or table, also of
    /// a structure it includes.
    pub fn dictionary_component(&self, structure: &str, component: &str) -> Option<m::DataType> {
        self.component_in(structure, &component.to_ascii_lowercase(), 0)
    }

    fn component_in(&self, structure: &str, component: &str, level: u32) -> Option<m::DataType> {
        if level > 10 {
            return None;
        }
        let s = self.structure(structure)?;
        if let Some((_, b)) = s.builtins.iter().find(|(n, _)| n == component) {
            return Some(b.clone());
        }
        match s.component(component) {
            Some(Some(ValueType::Data(t))) => Some(
                self.dictionary_type(t)
                    .unwrap_or_else(|| crate::types::named(t)),
            ),
            Some(Some(ValueType::Ref(t))) => Some(crate::types::reference(t)),
            Some(None) => None,
            None => s
                .includes
                .iter()
                .find_map(|i| self.component_in(i, component, level + 1)),
        }
    }

    /// A type group, like `abap` with `abap_bool` and `abap_compdescr_tab`.
    pub fn type_group(&self, name: &str) -> Option<Arc<Object>> {
        self.object(&SourceRef::type_group(name))
    }

    /// The class or interface a dictionary data element refers to, when it
    /// is typed as a reference.
    pub fn data_element_reference(&self, name: &str) -> Option<String> {
        let key = name.to_ascii_uppercase();
        if let Some(r) = self.data_elements.lock().unwrap().get(&key) {
            return r.clone();
        }
        let r = if is_builtin_type(&key) {
            None
        } else {
            self.fetch_text(&SourceRef::data_element(&key))
                .and_then(|text| ddic::data_element_reference(&text))
        };
        self.data_elements.lock().unwrap().insert(key, r.clone());
        r
    }

    /// All sources of an object: class parts, includes of programs, function
    /// modules of function groups. `None` if the object itself is missing.
    pub fn object(&self, r: &SourceRef) -> Option<Arc<Object>> {
        let r = r.object();
        if is_root_class(&r) {
            return None;
        }
        let root = self.roots.lock().unwrap().contains(&r);
        if !root {
            if self.cancelled() {
                self.skip(&r, m::Unresolved::Cancelled);
                return None;
            }
            if !self.follow.allows(&r.name) {
                self.skip(&r, m::Unresolved::NotFollowed);
                return None;
            }
        }
        // another thread loading it is waited for
        let slot = slot(&self.objects, &r);
        slot.get_or_init(|| {
            let loaded = self.loads.fetch_add(1, Ordering::SeqCst) + 1;
            if !root && self.follow.limit.is_some_and(|l| loaded > l) {
                self.skip(&r, m::Unresolved::Limit);
                return None;
            }
            self.loading.fetch_add(1, Ordering::SeqCst);
            let object = self.load_object(&r).map(Arc::new);
            self.loading.fetch_sub(1, Ordering::SeqCst);
            if let Some(progress) = &self.progress {
                let outcome = if object.is_some() {
                    if self.cached.lock().unwrap().contains(&r) {
                        Outcome::Cached
                    } else {
                        Outcome::Loaded
                    }
                } else if self.failed.lock().unwrap().contains(&r) {
                    Outcome::Error
                } else {
                    Outcome::Missing
                };
                progress(&Progress {
                    loaded,
                    queued: self.waiting.load(Ordering::SeqCst)
                        + self.loading.load(Ordering::SeqCst),
                    object: r.to_string(),
                    kind: r.kind.as_str(),
                    outcome,
                });
            }
            object
        })
        .clone()
    }

    /// Loads the objects calls lead to, up to `depth` hops from the roots,
    /// several at once: an SAP system answers each request on its own.
    /// Analyses after it find them loaded.
    pub fn preload(&self, roots: &[SourceRef], depth: u32) {
        self.add_roots(roots);
        let mut level: Vec<SourceRef> = roots.iter().map(SourceRef::object).collect();
        let mut seen: BTreeSet<SourceRef> = level.iter().cloned().collect();
        for d in 0..=depth {
            let objects: Vec<Arc<Object>> = self.load_level(&level).into_iter().flatten().collect();
            // once cancelled, objects are not loaded and types not looked up
            if self.cancelled() {
                break;
            }
            self.load_named_types(&objects);
            self.load_declared_types(&objects);
            let calls: Vec<m::Call> = parallel_map(&objects, |o| self.object_calls(o))
                .into_iter()
                .flatten()
                .collect();
            // the calls of the last level are not followed
            if d == depth {
                break;
            }
            level = self
                .queued_map(&calls, |c| self.logic_targets(c))
                .into_iter()
                .flatten()
                .filter(|t| seen.insert(t.clone()))
                .collect();
        }
    }

    /// The objects of a level, several at once.
    fn load_level(&self, level: &[SourceRef]) -> Vec<Option<Arc<Object>>> {
        self.queued_map(level, |r| self.object(r))
    }

    /// [`parallel_map`] of a step that loads objects, like those of a level
    /// or the targets of calls: the items not started yet are `queued` in
    /// the progress.
    fn queued_map<T: Sync, R: Send>(&self, items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
        self.waiting.store(items.len(), Ordering::SeqCst);
        let out = parallel_map(items, |item| {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            f(item)
        });
        self.waiting.store(0, Ordering::SeqCst);
        out
    }

    /// Working out the calls of an object loads the classes they are of,
    /// one by one; with fewer objects than threads, the classes their code
    /// names are loaded before, several at once.
    fn load_named_types(&self, objects: &[Arc<Object>]) {
        if objects.len() >= PARALLEL_LOADS {
            return;
        }
        let mut names: Vec<String> = objects.iter().flat_map(|o| named_types(o)).collect();
        names.sort();
        names.dedup();
        parallel_map(&names, |n| self.type_object(n));
    }

    /// Typing data asks the dictionary for one name after the other: the
    /// types the declarations and parameters of the objects name are looked
    /// up before, several at once. Names declared with TYPES in the object
    /// are left out.
    fn load_declared_types(&self, objects: &[Arc<Object>]) {
        let mut work: Vec<(Arc<Object>, String)> = Vec::new();
        for o in objects {
            let (named, local) = declared_type_names(&o.symbols);
            work.extend(
                named
                    .into_iter()
                    .filter(|n| !local.contains(n))
                    .map(|n| (o.clone(), n)),
            );
        }
        parallel_map(&work, |(o, name)| {
            crate::types::Types::of_program(&o.symbols)
                .with_classes(Some(self))
                .type_of_name(name);
        });
    }

    fn load_object(&self, r: &SourceRef) -> Option<Object> {
        let main = self.unit(r)?;
        let mut units = vec![main];
        let mut missing_includes = Vec::new();
        match r.kind {
            ObjectKind::Clas => {
                let parts: Vec<SourceRef> = ClassPart::ALL
                    .iter()
                    .filter(|p| self.follow.tests || **p != ClassPart::TestClasses)
                    .map(|p| r.clone().with_part(*p))
                    .collect();
                units.extend(parallel_map(&parts, |p| self.unit(p)).into_iter().flatten());
            }
            ObjectKind::Fugr => {
                if let Ok(fms) = self.provider.function_modules(&r.name) {
                    let fms: Vec<SourceRef> =
                        fms.iter().map(|f| SourceRef::function_module(f)).collect();
                    units.extend(parallel_map(&fms, |f| self.unit(f)).into_iter().flatten());
                }
            }
            _ => {}
        }
        // INCLUDE statements, recursively
        let mut seen: BTreeSet<SourceRef> = units.iter().map(|u| u.reference.clone()).collect();
        let all = units.clone();
        self.add_includes(all, &mut units, &mut seen, &mut missing_includes);
        let (enhancements, enhanced) = self.enhance(r, &mut units);
        // enhancement code may include more
        let enhanced: Vec<Arc<Unit>> = enhanced.iter().map(|i| units[*i].clone()).collect();
        self.add_includes(enhanced, &mut units, &mut seen, &mut missing_includes);
        // macros of one part (class macros include, TOP include) are usable in
        // the others: parse again where a call of such a macro was not expanded
        let macros: Vec<abap_syntax::MacroDef> =
            units.iter().flat_map(|u| u.file.macros()).collect();
        if !macros.is_empty() {
            for u in units.iter_mut() {
                let calls_other = u.file.statements.iter().any(|s| {
                    s.kind == K::Unknown
                        && u.file
                            .tokens()
                            .get(s.tokens[0])
                            .is_some_and(|t| macros.iter().any(|m| m.name == t.upper()))
                });
                if calls_other {
                    let source = &u.file.lexed.source;
                    let file = abap_syntax::parse_with_macros(source, &macros);
                    let symbols = crate::symbols_of(&file);
                    *u = Arc::new(Unit {
                        reference: u.reference.clone(),
                        origin: u.origin.clone(),
                        file,
                        symbols,
                    });
                }
            }
        }
        // `MODIFY dbtab.` in one include on a TABLES work area of another,
        // like the TOP include
        let mut work_areas: Vec<String> = units
            .iter()
            .flat_map(|u| u.file.table_work_areas())
            .collect();
        // a function module by itself: those of the TOP include of its
        // group, looked up only for a short form on a name not declared here
        if r.kind == ObjectKind::Func {
            let open = units.iter().any(|u| {
                u.file.statements.iter().any(|s| {
                    matches!(s.kind, K::ModifyInternal | K::DeleteInternal)
                        && u.file
                            .short_form_name(s)
                            .is_some_and(|n| !work_areas.contains(&n))
                })
            });
            if open {
                work_areas.extend(self.function_group_work_areas(&r.name));
            }
        }
        for u in units.iter_mut() {
            let short_form = u.file.statements.iter().any(|s| {
                matches!(s.kind, K::ModifyInternal | K::DeleteInternal)
                    && u.file
                        .short_form_name(s)
                        .is_some_and(|n| work_areas.contains(&n))
            });
            if short_form {
                let mut file = u.file.clone();
                file.short_forms_on_work_areas(&work_areas);
                let symbols = crate::symbols_of(&file);
                *u = Arc::new(Unit {
                    reference: u.reference.clone(),
                    origin: u.origin.clone(),
                    file,
                    symbols,
                });
            }
        }
        let symbols = merge_symbols(units.iter().map(|u| &u.symbols));
        Some(Object {
            reference: r.clone(),
            units,
            symbols,
            missing_includes,
            enhancements,
        })
    }

    /// The group of a function module, upper case; none when not known.
    fn function_group(&self, function: &str) -> Option<String> {
        match self.provider.function_group(function) {
            Ok(g) => g.map(|g| g.to_ascii_uppercase()),
            Err(e) => {
                self.record(format!("function_group:{function}"), &e);
                None
            }
        }
    }

    /// The work areas of TABLES in the TOP include of the group of a
    /// function module, `L<group>TOP` or `/ABC/L<group>TOP`, and in the
    /// includes it includes; empty when the group is not known.
    fn function_group_work_areas(&self, function: &str) -> Vec<String> {
        let Some(group) = self.function_group(function) else {
            return Vec::new();
        };
        if let Some(w) = self.group_work_areas.lock().unwrap().get(&group) {
            return w.clone();
        }
        let top = match group.strip_prefix('/').and_then(|g| g.split_once('/')) {
            Some((ns, name)) => format!("/{ns}/L{name}TOP"),
            None => format!("L{group}TOP"),
        };
        let mut seen: BTreeSet<String> = BTreeSet::from([top.clone()]);
        let mut level = vec![top];
        let mut out = Vec::new();
        while !level.is_empty() {
            let units = parallel_map(&level, |name| self.unit(&SourceRef::program(name)));
            level = Vec::new();
            for u in units.into_iter().flatten() {
                out.extend(u.file.table_work_areas());
                for name in includes(&u.file) {
                    if seen.len() < MAX_INCLUDES && seen.insert(name.clone()) {
                        level.push(name);
                    }
                }
            }
        }
        self.group_work_areas
            .lock()
            .unwrap()
            .insert(group, out.clone());
        out
    }

    /// Adds the units the INCLUDE statements of `level` name, recursively;
    /// the includes of one level are loaded at once.
    fn add_includes(
        &self,
        mut level: Vec<Arc<Unit>>,
        units: &mut Vec<Arc<Unit>>,
        seen: &mut BTreeSet<SourceRef>,
        missing: &mut Vec<SourceRef>,
    ) {
        while !level.is_empty() {
            let mut names = Vec::new();
            for u in &level {
                for name in includes(&u.file) {
                    let inc = SourceRef::program(&name);
                    if seen.len() < MAX_INCLUDES && seen.insert(inc.clone()) {
                        names.push(inc);
                    }
                }
            }
            let loaded = parallel_map(&names, |inc| self.unit(inc));
            level = Vec::new();
            for (inc, u) in names.into_iter().zip(loaded) {
                match u {
                    Some(u) => {
                        units.push(u.clone());
                        level.push(u);
                    }
                    None => missing.push(inc),
                }
            }
        }
    }

    /// Puts the code of active enhancement implementations into the units
    /// where it runs; returns the implementations with their origin, and
    /// the units changed.
    fn enhance(
        &self,
        r: &SourceRef,
        units: &mut [Arc<Unit>],
    ) -> (Vec<(String, String)>, Vec<usize>) {
        if !matches!(
            r.kind,
            ObjectKind::Prog | ObjectKind::Fugr | ObjectKind::Func | ObjectKind::Clas
        ) {
            return (Vec::new(), Vec::new());
        }
        let names: Vec<String> = units.iter().map(|u| program_name(&u.reference)).collect();
        let mut programs = Vec::new();
        let mut functions = Vec::new();
        for (u, name) in units.iter().zip(&names) {
            if u.reference.kind == ObjectKind::Func {
                functions.push(name.clone());
            } else {
                programs.push(name.clone());
            }
        }
        let hooks = match self.provider.enhancements(&programs, &functions) {
            Ok(h) => h,
            Err(e) => {
                self.record(format!("enhancements:{r}"), &e);
                return (Vec::new(), Vec::new());
            }
        };
        if hooks.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let files: Vec<(&str, &File)> = names
            .iter()
            .zip(units.iter())
            .map(|(n, u)| (n.as_str(), &u.file))
            .collect();
        let (texts, applied) = crate::enhance::apply(&files, &hooks);
        let mut out: Vec<(String, String)> = Vec::new();
        for h in applied {
            if !out.iter().any(|(n, _)| *n == h.enhancement) {
                out.push((h.enhancement.clone(), h.origin.clone()));
            }
        }
        let changed: Vec<usize> = texts.iter().map(|(i, _)| *i).collect();
        for (i, text) in texts {
            let file = abap_syntax::parse(&text);
            let symbols = crate::symbols_of(&file);
            units[i] = Arc::new(Unit {
                reference: units[i].reference.clone(),
                origin: units[i].origin.clone(),
                file,
                symbols,
            });
        }
        (out, changed)
    }

    /// A BAdI of an enhancement spot by its name, as far as the provider
    /// knows it.
    pub fn badi(&self, name: &str) -> Option<Badi> {
        let key = name.to_ascii_uppercase();
        self.provider.badi(&key).unwrap_or_else(|e| {
            self.record(format!("badi:{key}"), &e);
            None
        })
    }

    /// A classic BAdI by its interface, as far as the provider knows it.
    pub fn classic_badi(&self, interface: &str) -> Option<Badi> {
        let key = interface.to_ascii_uppercase();
        self.provider.classic_badi(&key).unwrap_or_else(|e| {
            self.record(format!("classic_badi:{key}"), &e);
            None
        })
    }

    /// A classic BAdI by its name, the exit name of `CL_EXITHANDLER`.
    pub fn exit_badi(&self, exit: &str) -> Option<Badi> {
        let key = exit.to_ascii_uppercase();
        let interface = self.provider.exit_interface(&key).unwrap_or_else(|e| {
            self.record(format!("classic_badi:{key}"), &e);
            None
        })?;
        self.classic_badi(&interface)
    }

    /// The database tables of an HR infotype, when the system tells them.
    pub(crate) fn infotype_tables(&self, number: &str) -> Option<InfotypeTables> {
        self.infotype_tables
            .get_or_init(|| match self.provider.infotype_tables() {
                Ok(tables) => tables.unwrap_or_default(),
                Err(e) => {
                    self.record("infotype tables".to_string(), &e);
                    HashMap::new()
                }
            })
            .get(number)
            .cloned()
    }

    /// Global classes implementing an interface, as far as the provider can
    /// list them, upper case. For the interface of a classic BAdI the
    /// classes of its active implementations, else its default class.
    pub fn implementations(&self, interface: &str) -> Vec<String> {
        let key = interface.to_ascii_uppercase();
        if let Some(c) = self.implementations.lock().unwrap().get(&key) {
            return c.clone();
        }
        if let Some(b) = self.classic_badi(&key) {
            let classes = badi_classes(&b);
            self.implementations
                .lock()
                .unwrap()
                .insert(key, classes.clone());
            return classes;
        }
        let candidates = match self.provider.implementations(&key) {
            Ok(c) => c,
            Err(e) => {
                self.record(format!("implementations:{key}"), &e);
                Vec::new()
            }
        };
        // a where-used list also names classes only using the interface:
        // keep those whose definition implements it, itself or through an
        // interface that includes it; long lists are kept unchecked, they
        // are too many to follow anyway
        let classes = if candidates.len() > MAX_CHECKED_IMPLEMENTATIONS {
            candidates
        } else {
            let implements = parallel_map(&candidates, |c| {
                self.object(&SourceRef::class(c)).is_some_and(|o| {
                    type_info(&o.symbols, c).is_some_and(|i| {
                        includes_interface(&o.symbols, &i.interfaces, &key, &|other| {
                            self.included_interfaces(other)
                        })
                    })
                })
            });
            candidates
                .into_iter()
                .zip(implements)
                .filter_map(|(c, yes)| yes.then_some(c))
                .collect()
        };
        self.implementations
            .lock()
            .unwrap()
            .insert(key, classes.clone());
        classes
    }

    /// The interfaces a global interface includes.
    fn included_interfaces(&self, interface: &str) -> Vec<String> {
        self.object(&SourceRef::interface(interface))
            .and_then(|o| {
                let info = type_info(&o.symbols, interface)?;
                Some(info.interfaces.iter().map(|i| i.to_string()).collect())
            })
            .unwrap_or_default()
    }

    /// Global classes inheriting directly from a class, as far as the
    /// provider can list them, upper case.
    pub fn subclasses(&self, class: &str) -> Vec<String> {
        let key = class.to_ascii_uppercase();
        if let Some(c) = self.subclasses.lock().unwrap().get(&key) {
            return c.clone();
        }
        let classes = match self.provider.subclasses(&key) {
            Ok(c) => c,
            Err(e) => {
                self.record(format!("subclasses:{key}"), &e);
                Vec::new()
            }
        };
        self.subclasses.lock().unwrap().insert(key, classes.clone());
        classes
    }

    /// The object of a class or interface name, whichever exists; names
    /// like `zif_x` are looked up as interfaces first.
    pub fn type_object(&self, name: &str) -> Option<Arc<Object>> {
        // REF TO data, REF TO object: generic, no source
        if name.eq_ignore_ascii_case("data") || name.eq_ignore_ascii_case("object") {
            return None;
        }
        let (first, second) = if interface_name(name) {
            (SourceRef::interface(name), SourceRef::class(name))
        } else {
            (SourceRef::class(name), SourceRef::interface(name))
        };
        self.object(&first).or_else(|| {
            // a name not followed is skipped once
            (self.skip_reason(&first).is_none())
                .then(|| self.object(&second))
                .flatten()
        })
    }

    /// Calls of an object, types resolved through the workspace.
    pub fn object_calls(&self, object: &Object) -> Vec<m::Call> {
        let slot = slot(&self.calls, &object.reference);
        let calls = slot.get_or_init(|| Some(Arc::new(self.find_calls(object))));
        calls.as_deref().cloned().unwrap_or_default()
    }

    fn find_calls(&self, object: &Object) -> Vec<m::Call> {
        let resolver = WorkspaceResolver { workspace: self };
        let local = SymbolsResolver {
            symbols: &object.symbols,
            fallback: Some(&resolver),
        };
        // a program without REPORT is an include: the object is the program
        let program =
            crate::calls::main_program(&object.symbols).or_else(|| match object.reference.kind {
                ObjectKind::Prog => Some(object.reference.name.clone()),
                ObjectKind::Fugr => Some(main_program_of_group(&object.reference.name)),
                _ => None,
            });
        let mut out = Vec::new();
        let mut globals = HashMap::new();
        for u in &object.units {
            let found = CallExtractor {
                file: &u.file,
                symbols: &object.symbols,
                resolver: &local,
                program: None,
                globals: &globals,
            }
            .inline_globals();
            globals.extend(found);
        }
        for u in &object.units {
            let calls = CallExtractor {
                file: &u.file,
                symbols: &object.symbols,
                resolver: &local,
                program: program.clone(),
                globals: &globals,
            }
            .calls();
            for mut c in calls {
                c.unit = Some(u.reference.to_string());
                self.badi_call(&mut c);
                out.push(c);
            }
            out.extend(self.table_function_calls(&u.file, &u.reference.to_string()));
        }
        // a function module by itself: a form that is not in it is in another
        // include of its group
        if object.reference.kind == ObjectKind::Func {
            let elsewhere = |c: &m::Call| {
                c.kind == m::CallKind::Form
                    && !c.dynamic
                    && c.program.is_none()
                    && !object
                        .symbols
                        .forms
                        .iter()
                        .any(|f| f.name.eq_ignore_ascii_case(&c.name))
            };
            if out.iter().any(elsewhere) {
                let group = self.function_group(&object.reference.name);
                let main = group.map(|g| main_program_of_group(&g).to_ascii_lowercase());
                for c in out.iter_mut().filter(|c| elsewhere(c)) {
                    c.program = main.clone();
                }
            }
        }
        if let Some(program) =
            program.filter(|_| matches!(object.reference.kind, ObjectKind::Prog | ObjectKind::Fugr))
        {
            for screen in self.screens(&program) {
                for mut c in flow_logic_calls(&screen) {
                    c.unit = Some(object.reference.to_string());
                    out.push(c);
                }
            }
        }
        out
    }

    /// The screens of a program with their flow logic; none where the
    /// provider does not know them.
    pub fn screens(&self, program: &str) -> Vec<abap_source::Screen> {
        self.provider.screens(program).unwrap_or_default()
    }

    /// `CALL BADI` names the BAdI where a class goes: its interface has the
    /// method, its implementations run. A method of the interface of a
    /// classic BAdI runs the classes of its implementations too.
    /// `cl_exithandler=>get_instance( exit_name = 'X' )` names the BAdI
    /// whose instance it gives.
    fn badi_call(&self, c: &mut m::Call) {
        if c.kind != m::CallKind::Method {
            return;
        }
        let Some(name) = c.class.clone() else {
            return;
        };
        if name.eq_ignore_ascii_case("cl_exithandler")
            && c.name.eq_ignore_ascii_case("get_instance")
        {
            let exit = c
                .arguments
                .iter()
                .find(|a| a.parameter.as_deref() == Some("exit_name"))
                .and_then(|a| a.constant.clone());
            if let Some(b) = exit.and_then(|e| self.exit_badi(e.trim())) {
                c.badi = Some(b.name.to_ascii_uppercase());
                c.implementations = badi_classes(&b);
            }
        } else if c.options.iter().any(|o| o == "BADI") {
            if let Some(b) = self.badi(&name) {
                if let Some(interface) = b.interface.clone() {
                    c.badi = Some(name.to_ascii_uppercase());
                    c.class = Some(interface);
                    c.implementations = badi_classes(&b);
                }
            }
        } else if !c.is_static && interface_name(&name) {
            if let Some(b) = self.classic_badi(&name) {
                c.implementations = badi_classes(&b);
            }
        }
    }

    /// Calls reachable from the roots: roots are analyzed, called objects are
    /// loaded and analyzed up to `depth` hops; objects one hop further are
    /// only loaded to resolve the calls into them.
    pub fn call_graph(&self, roots: &[SourceRef], depth: u32) -> m::CallGraph {
        let mut graph = m::CallGraph {
            schema_version: m::SCHEMA_VERSION,
            roots: roots.iter().map(|r| r.to_string()).collect(),
            units: Vec::new(),
            calls: Vec::new(),
            missing: Vec::new(),
            skipped: Vec::new(),
            errors: Vec::new(),
            notes: Vec::new(),
        };
        self.add_roots(roots);
        let mut level: Vec<SourceRef> = Vec::new();
        let mut seen: BTreeSet<SourceRef> = BTreeSet::new();
        for r in roots {
            if seen.insert(r.object()) {
                level.push(r.object());
            }
        }
        let mut missing: BTreeSet<String> = BTreeSet::new();
        let mut d = 0;
        // one level after the other; within a level, objects, their calls and
        // what the calls need are loaded several at once
        while !level.is_empty() {
            let objects = self.load_level(&level);
            if d < depth {
                let loaded: Vec<Arc<Object>> = objects.iter().flatten().cloned().collect();
                self.load_named_types(&loaded);
            }
            let calls: Vec<Vec<m::Call>> = parallel_map(&objects, |o| match o {
                Some(o) if d < depth => self.object_calls(o),
                _ => Vec::new(),
            });
            let each: Vec<(usize, usize)> = calls
                .iter()
                .enumerate()
                .flat_map(|(i, c)| (0..c.len()).map(move |k| (i, k)))
                .collect();
            let facts = self.queued_map(&each, |(i, k)| {
                let (Some(object), c) = (&objects[*i], &calls[*i][*k]) else {
                    return (Vec::new(), false, false, None);
                };
                let resolved = self.resolved(c, object);
                let incomplete = !resolved
                    && matches!(c.kind, m::CallKind::Method | m::CallKind::Constructor)
                    && c.class
                        .as_deref()
                        .is_some_and(|class| !self.hierarchy_known(class, object, 0));
                let why = (!resolved).then(|| self.unresolved(c, incomplete));
                (self.targets(c), resolved, incomplete, why)
            });
            let mut facts = facts.into_iter();
            let mut next = Vec::new();
            for ((r, object), calls) in level.iter().zip(&objects).zip(calls) {
                let Some(object) = object else {
                    // not loaded on purpose, or failed: in `skipped`, `errors`
                    if self.skip_reason(r).is_none() && !self.failed(r) {
                        missing.insert(r.to_string());
                    }
                    continue;
                };
                for u in &object.units {
                    graph.units.push(m::GraphUnit {
                        reference: u.reference.to_string(),
                        origin: u.origin.clone(),
                        depth: d,
                    });
                }
                // code of enhancement implementations in the sources
                for (name, origin) in &object.enhancements {
                    graph.units.push(m::GraphUnit {
                        reference: format!("ENHO:{name}"),
                        origin: origin.clone(),
                        depth: d,
                    });
                }
                missing.extend(object.missing_includes.iter().map(|i| i.to_string()));
                for mut c in calls {
                    let (targets, resolved, incomplete, why) = facts.next().unwrap_or_default();
                    for target in targets {
                        if seen.insert(target.clone()) {
                            next.push(target);
                        }
                    }
                    c.resolved = resolved;
                    c.hierarchy_incomplete = incomplete;
                    c.unresolved = why;
                    graph.calls.push(c);
                }
            }
            level = next;
            d += 1;
        }
        graph.missing = missing.into_iter().collect();
        graph.skipped = self.skipped();
        graph.errors = self.errors();
        graph.notes = self.notes();
        graph
    }

    /// Objects a call leads to in the logic, which follows calls of an
    /// interface method into the implementations too.
    fn logic_targets(&self, c: &m::Call) -> Vec<SourceRef> {
        let mut out = self.targets(c);
        let dispatched = c.kind == m::CallKind::Method && !c.is_static && c.badi.is_none();
        let interface = out.first().is_some_and(|r| r.kind == ObjectKind::Intf);
        if dispatched && interface {
            if let Some(class) = &c.class {
                let classes = self.implementations(class);
                if classes.len() <= crate::logic::MAX_IMPLEMENTATIONS {
                    out.extend(classes.iter().map(|c| SourceRef::class(c)));
                }
            }
        }
        out
    }

    /// Objects a call leads to.
    fn targets(&self, c: &m::Call) -> Vec<SourceRef> {
        if c.dynamic {
            return Vec::new();
        }
        match c.kind {
            m::CallKind::Function => vec![SourceRef::function_module(&c.name)],
            m::CallKind::Submit => vec![SourceRef::program(&c.name)],
            m::CallKind::Form => c.program.iter().map(|p| SourceRef::program(p)).collect(),
            m::CallKind::Method | m::CallKind::Constructor => {
                let mut out: Vec<SourceRef> = c
                    .class
                    .as_deref()
                    .and_then(|cls| self.type_object(cls))
                    .map(|o| vec![o.reference.clone()])
                    .unwrap_or_default();
                // a BAdI runs the classes of its active implementations
                let badi = match (&c.badi, c.class.as_deref()) {
                    // get_instance only creates it
                    (Some(_), _) if c.is_static => None,
                    (Some(name), _) => self.badi(name),
                    (None, Some(cls))
                        if out.first().is_some_and(|r| r.kind == ObjectKind::Intf) =>
                    {
                        self.classic_badi(cls)
                    }
                    _ => None,
                };
                if let Some(b) = badi {
                    out.extend(badi_classes(&b).iter().map(|cls| SourceRef::class(cls)));
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Why the target of an unresolved call was not found.
    fn unresolved(&self, c: &m::Call, incomplete: bool) -> m::Unresolved {
        use m::Unresolved as U;
        if c.dynamic {
            return U::Dynamic;
        }
        let targets: Vec<SourceRef> = match c.kind {
            m::CallKind::Function => vec![SourceRef::function_module(&c.name)],
            m::CallKind::Submit | m::CallKind::Include => vec![SourceRef::program(&c.name)],
            m::CallKind::Form => c.program.iter().map(|p| SourceRef::program(p)).collect(),
            m::CallKind::Method | m::CallKind::Constructor => match &c.class {
                Some(class) => vec![SourceRef::class(class), SourceRef::interface(class)],
                None => return U::UnknownType,
            },
            m::CallKind::Transaction | m::CallKind::Transformation => return U::NotLoaded,
            // in the calling object: its flow logic or dialog module is missing
            m::CallKind::Screen | m::CallKind::Module => return U::Missing,
        };
        if let Some(why) = targets.iter().find_map(|t| self.skip_reason(t)) {
            return why;
        }
        if targets.iter().any(|t| self.failed(t)) {
            return U::LookupFailed;
        }
        if incomplete {
            return U::HierarchyIncomplete;
        }
        U::Missing
    }

    /// Whether the target of a call exists in the loaded sources.
    fn resolved(&self, c: &m::Call, from: &Object) -> bool {
        if c.dynamic {
            return false;
        }
        match c.kind {
            m::CallKind::Function => self.object(&SourceRef::function_module(&c.name)).is_some(),
            m::CallKind::Submit => self.object(&SourceRef::program(&c.name)).is_some(),
            m::CallKind::Form => {
                let symbols = match &c.program {
                    Some(p) => match self.object(&SourceRef::program(p)) {
                        Some(o) => o,
                        None => return false,
                    },
                    None => {
                        return from
                            .symbols
                            .forms
                            .iter()
                            .any(|f| f.name.eq_ignore_ascii_case(&c.name))
                    }
                };
                symbols
                    .symbols
                    .forms
                    .iter()
                    .any(|f| f.name.eq_ignore_ascii_case(&c.name))
            }
            m::CallKind::Include => self.object(&SourceRef::program(&c.name)).is_some(),
            // a screen of the program, a dialog module of it
            m::CallKind::Screen => {
                let program = crate::calls::main_program(&from.symbols).or_else(|| {
                    match from.reference.kind {
                        ObjectKind::Prog => Some(from.reference.name.clone()),
                        ObjectKind::Fugr => Some(main_program_of_group(&from.reference.name)),
                        _ => None,
                    }
                });
                program.is_some_and(|p| self.screens(&p).iter().any(|s| s.number == c.name))
                    || selection_screens(from).contains(&c.name)
            }
            m::CallKind::Module => from
                .symbols
                .modules
                .iter()
                .any(|d| d.kind.is_some() && d.name.eq_ignore_ascii_case(&c.name)),
            m::CallKind::Method | m::CallKind::Constructor => {
                let Some(class) = c.class.as_deref() else {
                    return false;
                };
                // super->constructor( ) also exists when only implicit
                let constructor = c.kind == m::CallKind::Constructor
                    || c.name.eq_ignore_ascii_case("constructor")
                    || c.name.eq_ignore_ascii_case("class_constructor");
                // local classes are in the calling object itself
                method_defined(&from.symbols, class, &c.name, constructor)
                    || self.method_exists(class, &c.name, constructor, 0)
            }
            _ => false,
        }
    }

    /// Whether a class or interface and all its superclasses and interfaces
    /// are in the sources; local classes are looked up in `from`.
    fn hierarchy_known(&self, class: &str, from: &Object, level: u32) -> bool {
        if level > 10 || class.eq_ignore_ascii_case(ROOT_CLASS) {
            return true;
        }
        let object;
        let symbols = if type_info(&from.symbols, class).is_some() {
            &from.symbols
        } else {
            match self.type_object(class) {
                Some(o) => {
                    object = o;
                    &object.symbols
                }
                None => return false,
            }
        };
        let Some(info) = type_info(symbols, class) else {
            return false;
        };
        let parents: Vec<String> = info
            .interfaces
            .iter()
            .map(|i| i.to_string())
            .chain(info.superclass.map(str::to_string))
            .collect();
        parents
            .iter()
            .all(|p| self.hierarchy_known(p, from, level + 1))
    }

    fn method_exists(&self, class: &str, method: &str, constructor: bool, level: u32) -> bool {
        let Some(object) = self.type_object(class) else {
            return false;
        };
        let s = &object.symbols;
        if method_defined(s, class, method, constructor) {
            return true;
        }
        if level > 10 {
            return false;
        }
        let Some(info) = type_info(s, class) else {
            return false;
        };
        // interfaces of other objects, then the superclass
        let interfaces: Vec<String> = info.interfaces.iter().map(|i| i.to_string()).collect();
        let superclass = info.superclass.map(str::to_string);
        let (intf, meth) = match method.split_once('~') {
            Some((i, mth)) => (Some(i.to_string()), mth.to_string()),
            None => (None, method.to_string()),
        };
        interfaces.iter().any(|i| match &intf {
            // of an interface included in this one, `METHOD zif_inner~run`
            Some(x) if !x.eq_ignore_ascii_case(i) => {
                self.method_exists(i, method, false, level + 1)
            }
            _ => self.method_exists(i, &meth, false, level + 1),
        }) || superclass.is_some_and(|sc| self.method_exists(&sc, method, constructor, level + 1))
    }
}

/// Types of classes in other objects, loaded on demand.
struct WorkspaceResolver<'a> {
    workspace: &'a Workspace,
}

impl WorkspaceResolver<'_> {
    fn with<T>(&self, class: &str, f: impl FnOnce(&SymbolsResolver) -> Option<T>) -> Option<T> {
        let object = self.workspace.type_object(class)?;
        let resolver = SymbolsResolver {
            symbols: &object.symbols,
            fallback: Some(self),
        };
        f(&resolver)
    }
}

impl WorkspaceResolver<'_> {
    /// A component of a dictionary structure, also in its includes.
    fn dictionary_component(
        &self,
        structure: &str,
        component: &str,
        level: u32,
    ) -> Option<ValueType> {
        if level > 10 {
            return None;
        }
        let s = self.workspace.structure(structure)?;
        if let Some(ty) = s.component(component) {
            return ty.clone();
        }
        s.includes
            .iter()
            .find_map(|i| self.dictionary_component(i, component, level + 1))
    }
}

impl TypeResolver for WorkspaceResolver<'_> {
    fn returning_type(&self, class: &str, method: &str) -> Option<ValueType> {
        self.with(class, |r| {
            type_info(r.symbols, class)?;
            r.returning_type(class, method)
        })
    }

    fn attribute_type(&self, class: &str, attribute: &str) -> Option<ValueType> {
        if self.workspace.type_object(class).is_none() {
            // a reference to a structure: lr->component
            return self.component_type(class, attribute);
        }
        self.with(class, |r| {
            type_info(r.symbols, class)?;
            r.attribute_type(class, attribute)
        })
    }

    fn superclass(&self, class: &str) -> Option<String> {
        self.with(class, |r| {
            type_info(r.symbols, class)?.superclass.map(str::to_string)
        })
    }

    fn method_parameters(&self, class: &str, method: &str) -> Option<Vec<(String, ValueType)>> {
        self.with(class, |r| {
            type_info(r.symbols, class)?;
            r.method_parameters(class, method)
        })
    }

    fn component_type(&self, structure: &str, component: &str) -> Option<ValueType> {
        // a type of a class or interface: zcl_x=>ty_s
        if let Some((class, ty)) = structure.split_once("=>") {
            return self.with(class, |r| {
                type_info(r.symbols, class)?;
                r.component_type(ty, component)
            });
        }
        self.dictionary_component(structure, component, 0)
    }

    fn data_element_reference(&self, name: &str) -> Option<String> {
        if let Some((class, ty)) = name.split_once("=>") {
            return self.with(class, |r| {
                type_info(r.symbols, class)?;
                r.data_element_reference(ty)
            });
        }
        self.workspace.data_element_reference(name)
    }
}

/// Names of the INCLUDE statements of a file.
fn includes(file: &File) -> Vec<String> {
    file.statements
        .iter()
        .filter(|s| s.kind == K::Include)
        .filter_map(|s| abap_syntax::decl::first_name(file, s, 1).map(|n| n.0))
        .collect()
}

/// Symbols of several sources of one object; class implementations found
/// in another part are attached to their definition.
pub fn merge_symbols<'a>(parts: impl Iterator<Item = &'a m::FileSymbols>) -> m::FileSymbols {
    let mut out = m::FileSymbols {
        schema_version: m::SCHEMA_VERSION,
        program: None,
        classes: Vec::new(),
        interfaces: Vec::new(),
        forms: Vec::new(),
        function_modules: Vec::new(),
        modules: Vec::new(),
        event_blocks: Vec::new(),
        macros: Vec::new(),
        includes: Vec::new(),
        declarations: Vec::new(),
        orphan_implementations: Vec::new(),
    };
    for p in parts {
        out.program = out.program.or_else(|| p.program.clone());
        out.classes.extend(p.classes.iter().cloned());
        out.interfaces.extend(p.interfaces.iter().cloned());
        out.forms.extend(p.forms.iter().cloned());
        out.function_modules
            .extend(p.function_modules.iter().cloned());
        out.modules.extend(p.modules.iter().cloned());
        out.event_blocks.extend(p.event_blocks.iter().cloned());
        out.macros.extend(p.macros.iter().cloned());
        out.includes.extend(p.includes.iter().cloned());
        out.declarations.extend(p.declarations.iter().cloned());
        out.orphan_implementations
            .extend(p.orphan_implementations.iter().cloned());
    }
    let orphans = std::mem::take(&mut out.orphan_implementations);
    for o in orphans {
        match out
            .classes
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(&o.class) && c.implementation.is_none())
        {
            Some(c) => c.implementation = Some(o.implementation),
            None => out.orphan_implementations.push(o),
        }
    }
    // types declared in one part, like the TOP include, type the others
    crate::symbols::resolve_types(&mut out);
    out
}

/// Whether a name is written as interfaces usually are: `if_x`, `zif_x`,
/// `yif_x`, also in a namespace, `/abc/if_x`.
fn interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let local = match lower.strip_prefix('/') {
        Some(rest) => rest.split_once('/').map_or(rest, |(_, n)| n),
        None => &lower,
    };
    ["if_", "zif_", "yif_"].iter().any(|p| local.starts_with(p))
}

/// Counts one more of the kind and keeps the first by name, as lookups run
/// in an order that differs between runs.
fn count_first(map: &mut BTreeMap<ObjectKind, (usize, String)>, kind: ObjectKind, text: String) {
    let entry = map.entry(kind).or_insert_with(|| (0, text.clone()));
    entry.0 += 1;
    if text < entry.1 {
        entry.1 = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use abap_source::{Hook, MemoryProvider};

    fn workspace() -> Workspace {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.\nINCLUDE zreport_top.\nINCLUDE zreport_missing.\nSTART-OF-SELECTION.\n  go_app = zcl_app=>create( ).\n  go_app->run( ).\n  PERFORM log.\nFORM log.\n  CALL FUNCTION 'Z_LOG'.\nENDFORM.",
        );
        p.insert(
            SourceRef::program("ZREPORT_TOP"),
            "DATA go_app TYPE REF TO zcl_app.",
        );
        p.insert(
            SourceRef::class("ZCL_APP"),
            "CLASS zcl_app DEFINITION PUBLIC INHERITING FROM zcl_base.\n  PUBLIC SECTION.\n    CLASS-METHODS create RETURNING VALUE(ro) TYPE REF TO zcl_app.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_app IMPLEMENTATION.\n  METHOD create.\n    ro = NEW #( ).\n  ENDMETHOD.\n  METHOD run.\n    get_repo( )->save( ).\n    lcl_helper=>help( ).\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_APP").with_part(ClassPart::Definitions),
            "CLASS lcl_helper DEFINITION.\n  PUBLIC SECTION.\n    CLASS-METHODS help.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_APP").with_part(ClassPart::Implementations),
            "CLASS lcl_helper IMPLEMENTATION.\n  METHOD help.\n    SUBMIZ x.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_BASE"),
            "CLASS zcl_base DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS get_repo RETURNING VALUE(ro) TYPE REF TO zif_repo.\nENDCLASS.\nCLASS zcl_base IMPLEMENTATION.\n  METHOD get_repo.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::interface("ZIF_REPO"),
            "INTERFACE zif_repo PUBLIC.\n  METHODS save.\nENDINTERFACE.",
        );
        Workspace::new(Box::new(p))
    }

    #[test]
    fn macros_of_other_parts() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_M"),
            "CLASS zcl_m DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS run.
ENDCLASS.
CLASS zcl_m IMPLEMENTATION.
  METHOD run.
    log 'x'.
  ENDMETHOD.
ENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_M").with_part(ClassPart::Macros),
            "DEFINE log.
  CALL FUNCTION 'Z_LOG' EXPORTING text = &1.
END-OF-DEFINITION.",
        );
        let ws = Workspace::new(Box::new(p));
        let object = ws.object(&SourceRef::class("ZCL_M")).unwrap();
        let calls = ws.object_calls(&object);
        assert!(calls
            .iter()
            .any(|c| c.kind == m::CallKind::Function && c.name == "Z_LOG"));
    }

    #[test]
    fn short_forms_on_work_areas_of_other_includes() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZTP"),
            "REPORT ztp.\nINCLUDE ztp_top.\nSTART-OF-SELECTION.\n  MODIFY tpara.\n  DELETE tpara.\n  MODIFY lt_x.",
        );
        p.insert(
            SourceRef::program("ZTP_TOP"),
            "TABLES tpara.\nDATA lt_x TYPE TABLE OF i WITH HEADER LINE.",
        );
        let ws = Workspace::new(Box::new(p));
        let object = ws.object(&SourceRef::program("ZTP")).unwrap();
        let kinds: Vec<K> = object.units[0]
            .file
            .statements
            .iter()
            .map(|s| s.kind)
            .filter(|k| matches!(k, K::ModifyDatabase | K::DeleteDatabase | K::ModifyInternal))
            .collect();
        assert_eq!(
            kinds,
            [K::ModifyDatabase, K::DeleteDatabase, K::ModifyInternal]
        );
    }

    #[test]
    fn function_module_sees_tables_of_its_top_include() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::function_module("Z_FM"),
            "FUNCTION z_fm.
  MODIFY tpara.
  DELETE *t100.
  MODIFY lt_x.
ENDFUNCTION.",
        );
        p.insert_function_group("Z_FM", "ZGRP");
        p.insert(
            SourceRef::program("LZGRPTOP"),
            "FUNCTION-POOL zgrp.
TABLES tpara.
INCLUDE lzgrpd01.",
        );
        p.insert(SourceRef::program("LZGRPD01"), "TABLES *t100.");
        // a namespaced group
        p.insert(
            SourceRef::function_module("/ABC/FM"),
            "FUNCTION /abc/fm.
  MODIFY tpara.
ENDFUNCTION.",
        );
        p.insert_function_group("/ABC/FM", "/ABC/GRP");
        p.insert(SourceRef::program("/ABC/LGRPTOP"), "TABLES tpara.");
        let ws = Workspace::new(Box::new(p));
        let kinds = |name: &str| -> Vec<K> {
            let object = ws.object(&SourceRef::function_module(name)).unwrap();
            object.units[0]
                .file
                .statements
                .iter()
                .map(|s| s.kind)
                .filter(|k| matches!(k, K::ModifyDatabase | K::DeleteDatabase | K::ModifyInternal))
                .collect()
        };
        assert_eq!(
            kinds("Z_FM"),
            [K::ModifyDatabase, K::DeleteDatabase, K::ModifyInternal]
        );
        assert_eq!(kinds("/ABC/FM"), [K::ModifyDatabase]);
        // logic has the write on the table
        let logic = ws.logic(&SourceRef::function_module("Z_FM"), 0);
        let tables: Vec<(String, m::AccessKind)> = logic.procedures[0]
            .body
            .iter()
            .flat_map(|s| {
                s.tables
                    .iter()
                    .map(|t| (t.name.to_ascii_uppercase(), t.access))
            })
            .collect();
        assert_eq!(
            tables,
            [
                ("TPARA".to_string(), m::AccessKind::Write),
                ("T100".to_string(), m::AccessKind::Write)
            ]
        );
    }

    #[test]
    fn test_classes_only_on_request() {
        let provider = || {
            let mut p = MemoryProvider::new();
            p.insert(
                SourceRef::class("ZCL_T"),
                "CLASS zcl_t DEFINITION PUBLIC.
ENDCLASS.
CLASS zcl_t IMPLEMENTATION.
ENDCLASS.",
            );
            p.insert(
                SourceRef::class("ZCL_T").with_part(ClassPart::TestClasses),
                "CLASS ltc DEFINITION FOR TESTING.
  PRIVATE SECTION.
    METHODS t FOR TESTING.
ENDCLASS.
CLASS ltc IMPLEMENTATION.
  METHOD t.
    DELETE FROM ztab.
  ENDMETHOD.
ENDCLASS.",
            );
            Box::new(p)
        };
        let parts = |tests: bool| -> usize {
            let ws = Workspace::new(provider()).with_follow(Follow {
                tests,
                ..Follow::default()
            });
            ws.object(&SourceRef::class("ZCL_T")).unwrap().units.len()
        };
        assert_eq!(parts(false), 1);
        assert_eq!(parts(true), 2);
    }

    /// Fails like an SAP system for the root class.
    struct NoRootClass(MemoryProvider);

    impl SourceProvider for NoRootClass {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            assert!(!is_root_class(r), "{r} requested");
            self.0.fetch(r)
        }

        fn describe(&self) -> String {
            self.0.describe()
        }
    }

    #[test]
    fn root_class_is_not_requested() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_ANY"),
            "CLASS zcl_any DEFINITION PUBLIC INHERITING FROM object.
  PUBLIC SECTION.
    METHODS run IMPORTING io TYPE REF TO object.
ENDCLASS.
CLASS zcl_any IMPLEMENTATION.
  METHOD run.
    io->to_string( ).
    CALL METHOD io->('RUN').
  ENDMETHOD.
ENDCLASS.",
        );
        let ws = Workspace::new(Box::new(NoRootClass(p)));
        let g = ws.call_graph(&[SourceRef::class("ZCL_ANY")], 2);
        assert!(g.missing.is_empty(), "{:?}", g.missing);
        assert!(g.errors.is_empty(), "{:?}", g.errors);
        ws.logic(&SourceRef::class("ZCL_ANY"), 2);
    }

    /// A class implements the interfaces included in the one it names; its
    /// methods are named after the interface that has them.
    #[test]
    fn implementations_through_including_interfaces() {
        let provider = || {
            let mut p = MemoryProvider::new();
            for (name, body) in [
                ("ZIF_INNER", "METHODS run."),
                (
                    "ZIF_OUTER",
                    "INTERFACES zif_inner.\n  ALIASES go FOR zif_inner~run.",
                ),
                ("ZIF_OUTMOST", "INTERFACES: zif_other, zif_outer."),
                ("ZIF_OTHER", "METHODS stop."),
            ] {
                p.insert(
                    SourceRef::interface(name),
                    format!("INTERFACE {name} PUBLIC.\n  {body}\nENDINTERFACE."),
                );
            }
            for (class, interface, method, table) in [
                ("ZCL_DIRECT", "zif_inner", "zif_inner~run", "zdirect"),
                ("ZCL_NESTED", "zif_outer", "zif_inner~run", "znested"),
                ("ZCL_DEEP", "zif_outmost", "zif_inner~run", "zdeep"),
                ("ZCL_OTHER", "zif_other", "zif_other~stop", "zother"),
            ] {
                p.insert(
                SourceRef::class(class),
                format!(
                    "CLASS {class} DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    INTERFACES {interface}.\nENDCLASS.\nCLASS {class} IMPLEMENTATION.\n  METHOD {method}.\n    DELETE FROM {table} WHERE id = 1.\n  ENDMETHOD.\nENDCLASS."
                ),
            );
            }
            p
        };
        let ws = Workspace::new(Box::new(provider()));
        assert_eq!(
            ws.implementations("zif_inner"),
            ["ZCL_DEEP", "ZCL_DIRECT", "ZCL_NESTED"]
        );
        assert_eq!(ws.implementations("ZIF_OUTER"), ["ZCL_DEEP", "ZCL_NESTED"]);
        assert_eq!(ws.implementations("ZIF_OTHER"), ["ZCL_DEEP", "ZCL_OTHER"]);
        // through the inner interface, and through the outer one with the
        // name of the inner or an alias
        for (reference, call, tables) in [
            (
                "zif_inner",
                "run",
                ["ZDIRECT", "ZNESTED", "ZDEEP"].as_slice(),
            ),
            ("zif_outer", "zif_inner~run", &["ZNESTED", "ZDEEP"]),
            ("zif_outer", "go", &["ZNESTED", "ZDEEP"]),
            ("zif_outmost", "zif_inner~run", &["ZDEEP"]),
        ] {
            let mut p = provider();
            p.insert(
                SourceRef::program("ZREPORT"),
                format!("REPORT zreport.\nDATA lo TYPE REF TO {reference}.\nSTART-OF-SELECTION.\n  lo->{call}( )."),
            );
            let ws = Workspace::new(Box::new(p));
            let logic = ws.logic(&SourceRef::program("ZREPORT"), 2);
            let logic = serde_json::to_string(&logic).unwrap();
            for table in ["ZDIRECT", "ZNESTED", "ZDEEP", "ZOTHER"] {
                assert_eq!(
                    logic.contains(table),
                    tables.contains(&table),
                    "{reference} {call}: {table}"
                );
            }
        }
    }

    #[test]
    fn redefinitions_in_other_objects() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_BASE"),
            "CLASS zcl_base DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS save.
ENDCLASS.
CLASS zcl_base IMPLEMENTATION.
  METHOD save.
  ENDMETHOD.
ENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_DB"),
            "CLASS zcl_db DEFINITION PUBLIC INHERITING FROM zcl_base.
  PUBLIC SECTION.
    METHODS save REDEFINITION.
ENDCLASS.
CLASS zcl_db IMPLEMENTATION.
  METHOD save.
    DELETE FROM zorders WHERE id = 1.
  ENDMETHOD.
ENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_OTHER"),
            "CLASS zcl_other DEFINITION PUBLIC INHERITING FROM zcl_base.
ENDCLASS.
CLASS zcl_other IMPLEMENTATION.
ENDCLASS.",
        );
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.
DATA go TYPE REF TO zcl_base.
START-OF-SELECTION.
  go->save( ).",
        );
        let ws = Workspace::new(Box::new(p));
        assert_eq!(ws.subclasses("zcl_base"), ["ZCL_DB", "ZCL_OTHER"]);
        let l = ws.logic(&SourceRef::program("ZREPORT"), 1);
        let effects: Vec<(&str, Option<&str>)> = l.procedures[0]
            .effects
            .iter()
            .map(|e| (e.name.as_str(), e.via[0].class.as_deref()))
            .collect();
        assert_eq!(effects, [("ZORDERS", Some("zcl_db"))]);
        // not followed into other objects: only the class the call names
        let l = ws.logic(&SourceRef::program("ZREPORT"), 0);
        assert!(l.procedures[0].effects.is_empty());
    }

    #[test]
    fn submitted_programs() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZCALLER"),
            "REPORT zcaller.
DATA gv_id TYPE i.
DATA gv_count TYPE i.
START-OF-SELECTION.
  SELECT SINGLE id FROM zheads INTO @gv_id.
  SUBMIT zpost WITH p_id = gv_id WITH p_mode = 'X' AND RETURN.",
        );
        p.insert(
            SourceRef::program("ZPOST"),
            "REPORT zpost.
PARAMETERS p_id TYPE i.
PARAMETERS p_mode TYPE c.
DATA gv_total TYPE i.
INITIALIZATION.
  gv_total = 0.
START-OF-SELECTION.
  SELECT SINGLE amount FROM zitems INTO @gv_total WHERE id = @p_id.
  PERFORM post.
FORM post.
  UPDATE ztotals SET total = @gv_total WHERE id = @p_id.
ENDFORM.",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZCALLER"), 1);
        let start = l
            .procedures
            .iter()
            .find(|p| p.unit.as_deref() == Some("PROG:ZCALLER"))
            .unwrap();
        // the tables of the submitted program, its own data not; ZTOTALS
        // depends on ZHEADS through gv_id passed to p_id
        let effects: Vec<String> = start
            .effects
            .iter()
            .map(|e| {
                format!(
                    "{} via {} from {} tables {}",
                    e.name,
                    e.via
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(","),
                    e.inputs.join(","),
                    e.tables.join(",")
                )
            })
            .collect();
        assert_eq!(
            effects,
            [
                "ZTOTALS via ZPOST from  tables ZHEADS,ZITEMS",
                "gv_id via  from  tables ZHEADS"
            ],
            "{:#?}",
            start.effects
        );
        // not followed with depth 0
        let l = ws.logic(&SourceRef::program("ZCALLER"), 0);
        assert!(l
            .procedures
            .iter()
            .all(|p| p.effects.iter().all(|e| e.name != "ZTOTALS")));
    }

    /// A class implementing an interface method by writing a table.
    fn implementation(class: &str, interface: &str, method: &str, table: &str) -> String {
        format!(
            "CLASS {class} DEFINITION PUBLIC.
  PUBLIC SECTION.
    INTERFACES {interface}.
ENDCLASS.
CLASS {class} IMPLEMENTATION.
  METHOD {interface}~{method}.
    DELETE FROM {table} WHERE id = 1.
  ENDMETHOD.
ENDCLASS."
        )
    }

    fn hook(position: &str, code: &str) -> Hook {
        Hook {
            enhancement: "ZENH_ORDERS".into(),
            position: position.into(),
            code: code.into(),
            origin: "memory:ZENH_ORDERS".into(),
        }
    }

    /// A provider whose system cannot answer the enhancement lookup.
    struct WithoutEnhancements(MemoryProvider);

    impl SourceProvider for WithoutEnhancements {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            self.0.fetch(r)
        }

        fn notes(&self) -> Vec<String> {
            vec!["enhancements: not available (no enhancements/enhoxhh)".to_string()]
        }

        fn describe(&self) -> String {
            "test".to_string()
        }
    }

    #[test]
    fn name_patterns() {
        assert!(matches("Z*", "zcl_orders"));
        assert!(matches("/ABC/*", "/ABC/CL_RATES"));
        assert!(matches("*_ENQUEUE", "/ABC/LOCK_ENQUEUE"));
        assert!(matches("Z*_TEST*", "ZCL_X_TEST_HELPER"));
        assert!(!matches("Z*", "CL_ABAP_TYPEDESCR"));
        assert!(matches("BAPI_USER_GET_DETAIL", "bapi_user_get_detail"));
        assert!(!matches("Z*X", "ZX_Y"));
        let f = Follow {
            include: vec!["Z*".into(), "/ABC/*".into()],
            exclude: vec!["ZTEST*".into()],
            limit: None,
            dictionary: None,
            tests: false,
        };
        assert!(f.allows("ZCL_X") && f.allows("/ABC/CL_Y"));
        assert!(!f.allows("ZTEST_X") && !f.allows("CL_GUI_ALV_GRID"));
        assert!(Follow::default().allows("ANYTHING"));
    }

    /// Sources of a report calling custom and standard code.
    fn report() -> MemoryProvider {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZMAIN"),
            "REPORT zmain.
START-OF-SELECTION.
  CALL FUNCTION 'Z_ONE'.
  CALL FUNCTION 'Z_TWO'.
  CALL FUNCTION 'BAPI_USER_GET_DETAIL'.
  CALL FUNCTION 'Z_GONE'.
  CALL FUNCTION lv_name.
  lo_unknown->run( ).
  CALL TRANSACTION 'VA01'.",
        );
        for (name, body) in [
            ("Z_ONE", "  DELETE FROM zone WHERE id = 1."),
            ("Z_TWO", "  DELETE FROM ztwo WHERE id = 1."),
            (
                "BAPI_USER_GET_DETAIL",
                "  SELECT * FROM usr02 INTO TABLE @DATA(lt).",
            ),
        ] {
            p.insert(
                SourceRef::function_module(name),
                format!("FUNCTION {name}.\n{body}\nENDFUNCTION."),
            );
        }
        p
    }

    fn reasons(g: &m::CallGraph) -> Vec<String> {
        g.calls
            .iter()
            .map(|c| format!("{} {:?}", c.name, c.unresolved))
            .collect()
    }

    #[test]
    fn calls_say_why_they_are_unresolved() {
        let ws = Workspace::new(Box::new(report()));
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        assert_eq!(
            reasons(&g),
            [
                "Z_ONE None",
                "Z_TWO None",
                "BAPI_USER_GET_DETAIL None",
                "Z_GONE Some(Missing)",
                "lv_name Some(Dynamic)",
                "run Some(UnknownType)",
                "VA01 Some(NotLoaded)",
            ]
        );
    }

    #[test]
    fn a_skipped_superclass_leaves_the_hierarchy_incomplete() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZMAIN"),
            "REPORT zmain.\nDATA lo TYPE REF TO zcl_sub.\nSTART-OF-SELECTION.\n  lo->inherited( ).\n  lo->own( ).",
        );
        p.insert(
            SourceRef::class("ZCL_SUB"),
            "CLASS zcl_sub DEFINITION PUBLIC INHERITING FROM cl_std.\n  PUBLIC SECTION.\n    METHODS own.\nENDCLASS.\nCLASS zcl_sub IMPLEMENTATION.\n  METHOD own.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("CL_STD"),
            "CLASS cl_std DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS inherited.\nENDCLASS.\nCLASS cl_std IMPLEMENTATION.\n  METHOD inherited.\n  ENDMETHOD.\nENDCLASS.",
        );
        let p = Arc::new(p);
        let graph = |follow: Follow| {
            let ws = Workspace::new(Box::new(Shared(p.clone()))).with_follow(follow);
            let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
            let calls: Vec<(String, bool, bool, Option<m::Unresolved>)> = g
                .calls
                .iter()
                .map(|c| {
                    (
                        c.name.clone(),
                        c.resolved,
                        c.hierarchy_incomplete,
                        c.unresolved,
                    )
                })
                .collect();
            (calls, g.skipped)
        };
        let expected = vec![
            (
                "inherited".to_string(),
                false,
                true,
                Some(m::Unresolved::HierarchyIncomplete),
            ),
            ("own".to_string(), true, false, None),
        ];
        // not followed
        let (calls, skipped) = graph(Follow {
            include: vec!["Z*".into()],
            ..Follow::default()
        });
        assert_eq!(calls, expected);
        assert_eq!(skipped[0].object, "CLAS:CL_STD");
        // beyond the limit: the program and the class only
        let (calls, skipped) = graph(Follow {
            limit: Some(2),
            ..Follow::default()
        });
        assert_eq!(calls, expected);
        assert_eq!(skipped[0].reason, m::Unresolved::Limit);
        // all loaded: the method is found in the superclass
        let (calls, _) = graph(Follow::default());
        assert!(calls.iter().all(|c| c.1 && !c.2), "{calls:?}");
    }

    /// A provider shared between workspaces.
    struct Shared(Arc<MemoryProvider>);

    impl SourceProvider for Shared {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            self.0.fetch(r)
        }

        fn describe(&self) -> String {
            "shared".to_string()
        }
    }

    #[test]
    fn follow_patterns_and_limit() {
        let follow = Follow {
            include: vec!["Z*".into()],
            exclude: vec![],
            limit: None,
            dictionary: None,
            tests: false,
        };
        let ws = Workspace::new(Box::new(report())).with_follow(follow.clone());
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        assert!(reasons(&g).contains(&"BAPI_USER_GET_DETAIL Some(NotFollowed)".to_string()));
        let not_followed = [m::Skipped {
            object: "FUNC:BAPI_USER_GET_DETAIL".into(),
            reason: m::Unresolved::NotFollowed,
        }];
        assert_eq!(g.skipped, not_followed);
        // not followed is not missing
        assert_eq!(g.missing, ["FUNC:Z_GONE"]);
        // the root is loaded even when the patterns leave it out
        let ws = Workspace::new(Box::new(report())).with_follow(Follow {
            include: vec!["Y*".into()],
            ..follow.clone()
        });
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        assert_eq!(g.units[0].reference, "PROG:ZMAIN");
        // the root and one more object
        let ws = Workspace::new(Box::new(report())).with_follow(Follow {
            limit: Some(2),
            ..Follow::default()
        });
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        let limited: Vec<&str> = g
            .calls
            .iter()
            .filter(|c| c.unresolved == Some(m::Unresolved::Limit))
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(limited.len(), 3, "{limited:?}");
        let beyond = g.skipped.len();
        assert!(
            g.notes.iter().any(|n| n
                == &format!(
                    "limit: 2 objects looked for (2 found), {beyond} more were not loaded"
                )),
            "{:?}",
            g.notes
        );
        // logic too: the effects of the objects followed only
        let ws = Workspace::new(Box::new(report())).with_follow(follow);
        let l = ws.logic(&SourceRef::program("ZMAIN"), 1);
        let effects: Vec<&str> = l.procedures[0]
            .effects
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(effects, ["ZONE", "ZTWO"]);
        assert_eq!(l.skipped, not_followed);
        assert_eq!(l.missing, ["FUNC:Z_GONE"]);
    }

    #[test]
    fn progress_and_cancel() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (log, stop) = (seen.clone(), cancel.clone());
        let ws = Workspace::new(Box::new(report()))
            .with_progress(Box::new(move |p| {
                log.lock().unwrap().push(p.object.clone());
                // cancelled after the first object called
                if p.object == "FUNC:Z_ONE" {
                    stop.store(true, Ordering::Relaxed);
                }
            }))
            .with_cancel(cancel);
        // one by one, so the order is known
        IN_PARALLEL.with(|p| p.set(true));
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        IN_PARALLEL.with(|p| p.set(false));
        assert_eq!(*seen.lock().unwrap(), ["PROG:ZMAIN", "FUNC:Z_ONE"]);
        assert!(reasons(&g).contains(&"Z_TWO Some(Cancelled)".to_string()));
        assert!(g.notes.iter().any(|n| n.starts_with("cancelled")));
    }

    /// Sources of a cache for Z_ONE, an error for Z_TWO.
    struct Mixed(MemoryProvider);

    impl SourceProvider for Mixed {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            if r.name == "Z_TWO" {
                return Err(SourceError::Network("down".into()));
            }
            Ok(self.0.fetch(r)?.map(|s| abap_source::Source {
                cached: r.name == "Z_ONE",
                ..s
            }))
        }

        fn describe(&self) -> String {
            "test".to_string()
        }
    }

    #[test]
    fn progress_tells_kind_outcome_and_queue() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let ws = Workspace::new(Box::new(Mixed(report()))).with_progress(Box::new(move |p| {
            log.lock().unwrap().push((
                p.loaded,
                p.queued,
                p.object.clone(),
                p.kind,
                p.outcome.as_str(),
            ))
        }));
        // one by one, so the order is known
        IN_PARALLEL.with(|p| p.set(true));
        ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        IN_PARALLEL.with(|p| p.set(false));
        let seen = seen.lock().unwrap();
        let outcomes: Vec<(&str, &str, &str)> = seen
            .iter()
            .map(|(_, _, o, k, outcome)| (o.as_str(), *k, *outcome))
            .collect();
        assert_eq!(
            outcomes,
            [
                ("PROG:ZMAIN", "PROG", "loaded"),
                ("FUNC:Z_ONE", "FUNC", "cached"),
                ("FUNC:Z_TWO", "FUNC", "error"),
                ("FUNC:BAPI_USER_GET_DETAIL", "FUNC", "loaded"),
                ("FUNC:Z_GONE", "FUNC", "missing"),
            ]
        );
        let counts: Vec<(usize, usize)> = seen.iter().map(|(l, q, ..)| (*l, *q)).collect();
        // the targets load while the 7 calls of ZMAIN are resolved
        assert_eq!(counts, [(1, 0), (2, 6), (3, 5), (4, 4), (5, 3)]);
    }

    #[test]
    fn dictionary_texts_that_cannot_be_read_are_noted() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.\nDATA: a TYPE zd_json, b TYPE zd_json2, c TYPE zd_ok, s TYPE zs_bad.\nWRITE a.",
        );
        p.insert(SourceRef::data_element("ZD_JSON"), r#"{"type": "CHAR"}"#);
        p.insert(SourceRef::data_element("ZD_JSON2"), "");
        p.insert(
            SourceRef::data_element("ZD_OK"),
            "<DD04V><DATATYPE>CHAR</DATATYPE><LENG>000002</LENG></DD04V>",
        );
        p.insert(SourceRef::table("ZS_BAD"), "no structure");
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZREPORT"), 0);
        assert_eq!(
            l.notes,
            [
                "data elements: 2 texts could not be read, their types stay names (first: DTEL:ZD_JSON from memory:DTEL:ZD_JSON)",
                "structures: 1 texts could not be read, their types stay names (first: TABL:ZS_BAD from memory:TABL:ZS_BAD)",
            ]
        );
    }

    /// A provider failing for one object.
    struct Failing(MemoryProvider);

    impl SourceProvider for Failing {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            match r.name.as_str() {
                "Z_TWO" => Err(SourceError::Http {
                    status: 503,
                    url: "https://sap/sap/bc/adt/functions/groups/z/fmodules/z_two".into(),
                }),
                "Z_ONE" => Err(SourceError::Auth {
                    url: "https://sap/sap/bc/adt/functions/groups/z/fmodules/z_one".into(),
                }),
                _ => self.0.fetch(r),
            }
        }

        fn describe(&self) -> String {
            "test".to_string()
        }
    }

    #[test]
    fn errors_are_structured() {
        let ws = Workspace::new(Box::new(Failing(report())));
        let g = ws.call_graph(&[SourceRef::program("ZMAIN")], 1);
        let mut errors = g.errors.clone();
        errors.sort_by(|a, b| a.object.cmp(&b.object));
        let summary: Vec<(&str, m::ErrorCode, bool, Option<u16>)> = errors
            .iter()
            .map(|e| (e.object.as_str(), e.code, e.retryable, e.status))
            .collect();
        assert_eq!(
            summary,
            [
                ("FUNC:Z_ONE", m::ErrorCode::Auth, false, None),
                ("FUNC:Z_TWO", m::ErrorCode::Http, true, Some(503)),
            ]
        );
        assert!(errors[1].cause.starts_with("HTTP 503 for https://sap/"));
        assert!(reasons(&g).contains(&"Z_TWO Some(LookupFailed)".to_string()));
        // a failed object is not missing
        assert_eq!(g.missing, ["FUNC:Z_GONE"]);
    }

    #[test]
    fn notes_of_the_provider_are_in_the_results() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.
WRITE 1.",
        );
        let ws = Workspace::new(Box::new(WithoutEnhancements(p)));
        let graph = ws.call_graph(&[SourceRef::program("ZREPORT")], 1);
        assert_eq!(
            graph.notes,
            ["enhancements: not available (no enhancements/enhoxhh)"]
        );
        assert!(graph.errors.is_empty());
        let logic = ws.logic(&SourceRef::program("ZREPORT"), 0);
        assert_eq!(logic.notes, graph.notes);
        assert!(crate::text::call_graph(&graph).contains("notes: enhancements: not available"));
    }

    #[test]
    fn parallel_loads_keep_their_order() {
        let items: Vec<usize> = (0..100).collect();
        let open = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let out = parallel_map(&items, |i| {
            let now = open.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            // work started in a thread stays in it
            let inner = parallel_map(&[1, 2, 3], |x| x * 2);
            std::thread::sleep(std::time::Duration::from_millis(1));
            open.fetch_sub(1, Ordering::SeqCst);
            i * 10 + inner.len()
        });
        assert_eq!(out, (0..100).map(|i| i * 10 + 3).collect::<Vec<_>>());
        assert!(most.load(Ordering::SeqCst) <= PARALLEL_LOADS);
        assert!(most.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn objects_load_once_across_threads() {
        let mut p = MemoryProvider::new();
        p.insert(SourceRef::program("ZREPORT"), "REPORT zreport.");
        let ws = Workspace::new(Box::new(p));
        let refs: Vec<SourceRef> = (0..20).map(|_| SourceRef::program("ZREPORT")).collect();
        let objects = parallel_map(&refs, |r| ws.object(r).unwrap());
        assert!(objects.iter().all(|o| Arc::ptr_eq(o, &objects[0])));
    }

    #[test]
    fn enhancements_run_where_they_are() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZORDERS"),
            "REPORT zorders.
INCLUDE zorders_f01.
START-OF-SELECTION.
  PERFORM save USING 1.",
        );
        p.insert(
            SourceRef::program("ZORDERS_F01"),
            "FORM save USING iv_id TYPE i.
  ENHANCEMENT-POINT ep_save SPOTS zes_orders.
  UPDATE zorders SET status = 'S' WHERE id = iv_id.
ENDFORM.",
        );
        p.insert_hook(hook(
            r"\PR:ZORDERS\EX:EP_SAVE\EI",
            "ENHANCEMENT 1 ZENH_ORDERS.    \"active version
  DELETE FROM zorder_log WHERE id = iv_id.
  CALL FUNCTION 'Z_NOTIFY'.
ENDENHANCEMENT.",
        ));
        p.insert_hook(hook(
            r"\PR:ZORDERS\FO:SAVE\SE:END\EI",
            "ENHANCEMENT 2 ZENH_ORDERS.
  INSERT zorder_audit FROM @( VALUE #( id = iv_id ) ).
ENDENHANCEMENT.",
        ));
        // of another program
        p.insert_hook(hook(
            r"\PR:ZOTHER\FO:SAVE\SE:END\EI",
            "ENHANCEMENT 3 ZENH_ORDERS.
  DELETE FROM zother.
ENDENHANCEMENT.",
        ));
        let ws = Workspace::new(Box::new(p));

        let graph = ws.call_graph(&[SourceRef::program("ZORDERS")], 1);
        let notify = graph.calls.iter().find(|c| c.name == "Z_NOTIFY").unwrap();
        // on the row of the enhancement point
        assert_eq!(notify.span.start.row, 2);
        assert_eq!(notify.unit.as_deref(), Some("PROG:ZORDERS_F01"));
        assert!(graph
            .units
            .iter()
            .any(|u| u.reference == "ENHO:ZENH_ORDERS" && u.origin == "memory:ZENH_ORDERS"));

        let l = ws.logic(&SourceRef::program("ZORDERS"), 1);
        let save = l
            .procedures
            .iter()
            .find(|p| p.block.name.eq_ignore_ascii_case("save"))
            .unwrap();
        let effects: Vec<&str> = save
            .effects
            .iter()
            .filter(|e| e.scope == m::DataScope::Database)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            effects,
            ["ZORDERS", "ZORDER_AUDIT", "ZORDER_LOG"],
            "{:#?}",
            save.effects
        );
    }

    #[test]
    fn badis_and_customer_exits() {
        let mut p = MemoryProvider::new();
        // a BAdI of an enhancement spot: one active implementation, one
        // class implementing the interface without being active
        p.insert(
            SourceRef::interface("ZIF_BADI_CHECK"),
            "INTERFACE zif_badi_check PUBLIC.\n  METHODS check.\nENDINTERFACE.",
        );
        p.insert(
            SourceRef::class("ZCL_CHECK_ACTIVE"),
            implementation("zcl_check_active", "zif_badi_check", "check", "zactive"),
        );
        p.insert(
            SourceRef::class("ZCL_CHECK_INACTIVE"),
            implementation("zcl_check_inactive", "zif_badi_check", "check", "zinactive"),
        );
        p.insert_badi(Badi {
            name: "ZBADI_CHECK".into(),
            interface: Some("ZIF_BADI_CHECK".into()),
            implementations: vec!["ZCL_CHECK_ACTIVE".into()],
            fallback: None,
            classic: false,
        });
        // a classic BAdI: the generated adapter class implements the
        // interface too, but runs no code of its own
        p.insert(
            SourceRef::interface("ZIF_EX_OLD"),
            "INTERFACE zif_ex_old PUBLIC.\n  METHODS run.\nENDINTERFACE.",
        );
        p.insert(
            SourceRef::class("ZCL_IM_OLD"),
            implementation("zcl_im_old", "zif_ex_old", "run", "zold"),
        );
        p.insert(
            SourceRef::class("ZCL_EX_OLD"),
            implementation("zcl_ex_old", "zif_ex_old", "run", "zadapter"),
        );
        p.insert_badi(Badi {
            name: "ZOLD".into(),
            interface: Some("ZIF_EX_OLD".into()),
            implementations: vec!["ZCL_IM_OLD".into()],
            fallback: None,
            classic: true,
        });
        // a customer exit of the program, in its function group
        p.insert(
            SourceRef::function_module("EXIT_ZREPORT_001"),
            "FUNCTION exit_zreport_001.\n  DELETE FROM zexit WHERE id = 1.\nENDFUNCTION.",
        );
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.
DATA lo_badi TYPE REF TO zbadi_check.
DATA lo_old TYPE REF TO zif_ex_old.
START-OF-SELECTION.
  GET BADI lo_badi.
  CALL BADI lo_badi->check.
  CALL METHOD cl_exithandler=>get_instance CHANGING instance = lo_old.
  lo_old->run( ).
  CALL CUSTOMER-FUNCTION '001'.",
        );
        let ws = Workspace::new(Box::new(p));
        assert_eq!(ws.implementations("zif_ex_old"), ["ZCL_IM_OLD"]);

        let graph = ws.call_graph(&[SourceRef::program("ZREPORT")], 1);
        let badi = graph.calls.iter().find(|c| c.name == "check").unwrap();
        assert_eq!(badi.badi.as_deref(), Some("ZBADI_CHECK"));
        assert_eq!(badi.class.as_deref(), Some("ZIF_BADI_CHECK"));
        assert!(badi.resolved);
        // the active implementation, not the class only implementing it
        assert_eq!(badi.implementations, ["ZCL_CHECK_ACTIVE"]);
        // a classic BAdI through its interface: not its adapter class
        let old = graph.calls.iter().find(|c| c.name == "run").unwrap();
        assert_eq!(old.class.as_deref(), Some("zif_ex_old"));
        assert_eq!(old.implementations, ["ZCL_IM_OLD"]);
        assert!(
            crate::text::call_graph(&graph).contains("[BADI ZBADI_CHECK, runs ZCL_CHECK_ACTIVE]")
        );
        // other calls have none
        assert!(graph
            .calls
            .iter()
            .filter(|c| c.name != "check" && c.name != "run")
            .all(|c| c.implementations.is_empty()));
        let exit = graph
            .calls
            .iter()
            .find(|c| c.kind == m::CallKind::Function)
            .unwrap();
        assert_eq!(exit.name, "EXIT_ZREPORT_001");
        assert!(exit.resolved);
        let units: Vec<&str> = graph.units.iter().map(|u| u.reference.as_str()).collect();
        for loaded in [
            "CLAS:ZCL_CHECK_ACTIVE",
            "CLAS:ZCL_IM_OLD",
            "FUNC:EXIT_ZREPORT_001",
        ] {
            assert!(units.contains(&loaded), "{units:?}");
        }
        for not_run in ["CLAS:ZCL_CHECK_INACTIVE", "CLAS:ZCL_EX_OLD"] {
            assert!(!units.contains(&not_run), "{units:?}");
        }

        // only the active implementations run
        let l = ws.logic(&SourceRef::program("ZREPORT"), 1);
        let mut tables: Vec<&str> = l.procedures[0]
            .effects
            .iter()
            .filter(|e| e.scope == m::DataScope::Database)
            .map(|e| e.name.as_str())
            .collect();
        tables.sort();
        assert_eq!(tables, ["ZACTIVE", "ZEXIT", "ZOLD"]);
    }

    #[test]
    fn calls_through_dictionary_types() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::interface("ZIF_ID"),
            "INTERFACE zif_id PUBLIC.\n  METHODS get_name.\nENDINTERFACE.",
        );
        // DDL as from an SAP system, with an include
        p.insert(
            SourceRef::table("ZS_NODE"),
            "define structure zs_node {\n  include zs_key;\n  idref : zid_ref;\n}",
        );
        p.insert(
            SourceRef::table("ZS_KEY"),
            "define structure zs_key {\n  owner : reference to zif_id;\n}",
        );
        // abapGit data element typed as a reference
        p.insert(
            SourceRef::data_element("ZID_REF"),
            "<DD04V><ROLLNAME>ZID_REF</ROLLNAME><DOMNAME>ZIF_ID</DOMNAME><DATATYPE>REF</DATATYPE><REFKIND>R</REFKIND><REFTYPE>I</REFTYPE></DD04V>",
        );
        p.insert(
            SourceRef::class("ZCL_USE"),
            "CLASS zcl_use DEFINITION PUBLIC.
  PUBLIC SECTION.
    TYPES: BEGIN OF ty_local,
             id TYPE REF TO zif_id,
           END OF ty_local.
    METHODS run IMPORTING io_id TYPE zid_ref ir_node TYPE REF TO zs_node.
ENDCLASS.
CLASS zcl_use IMPLEMENTATION.
  METHOD run.
    DATA ls_node TYPE zs_node.
    DATA ls_local TYPE ty_local.
    io_id->get_name( ).
    ir_node->idref->get_name( ).
    ls_node-idref->get_name( ).
    ls_node-owner->get_name( ).
    ls_local-id->get_name( ).
    DATA(lo_id) = ls_node-idref.
    lo_id->get_name( ).
  ENDMETHOD.
ENDCLASS.",
        );
        let ws = Workspace::new(Box::new(p));
        let g = ws.call_graph(&[SourceRef::class("ZCL_USE")], 1);
        let got: Vec<String> = g
            .calls
            .iter()
            .map(|c| {
                format!(
                    "{:?} {}",
                    c.class.as_deref().map(str::to_uppercase),
                    c.resolved
                )
            })
            .collect();
        assert_eq!(got, vec!["Some(\"ZIF_ID\") true"; 6], "{:#?}", g.calls);
        assert!(g.errors.is_empty(), "{:?}", g.errors);
    }

    #[test]
    fn includes_and_parts() {
        let ws = workspace();
        let prog = ws.object(&SourceRef::program("ZREPORT")).unwrap();
        assert_eq!(prog.units.len(), 2);
        assert_eq!(
            prog.missing_includes,
            [SourceRef::program("ZREPORT_MISSING")]
        );
        assert_eq!(prog.symbols.declarations[0].name, "go_app");

        let class = ws.object(&SourceRef::class("ZCL_APP")).unwrap();
        assert_eq!(class.units.len(), 3);
        let helper = class
            .symbols
            .classes
            .iter()
            .find(|c| c.name == "lcl_helper")
            .unwrap();
        assert!(helper.implementation.is_some());
    }

    #[test]
    fn cds_table_functions_call_their_amdp_method() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZSALES_REPORT"),
            "REPORT zsales_report.\n\
             SELECT * FROM zi_sales INTO TABLE @DATA(lt_view).\n\
             SELECT * FROM ztf_sales( p_year = '2026' ) INTO TABLE @DATA(lt_func).\n\
             SELECT * FROM t100 INTO TABLE @DATA(lt_t100).",
        );
        p.insert(
            SourceRef::data_definition("ZI_SALES"),
            "define view entity ZI_SALES as select from ZTF_SALES( p_year: '2026' ) { key id }",
        );
        p.insert(
            SourceRef::data_definition("ZTF_SALES"),
            "define table function ZTF_SALES with parameters p_year : abap.numc(4)\n\
             returns { key client : abap.clnt; key id : abap.char(10); }\n\
             implemented by method zcl_sales_amdp=>get_sales;",
        );
        p.insert(
            SourceRef::class("ZCL_SALES_AMDP"),
            "CLASS zcl_sales_amdp DEFINITION PUBLIC.\n\
               PUBLIC SECTION.\n\
                 INTERFACES if_amdp_marker_hdb.\n\
                 CLASS-METHODS get_sales FOR TABLE FUNCTION ztf_sales.\n\
             ENDCLASS.\n\
             CLASS zcl_sales_amdp IMPLEMENTATION.\n\
               METHOD get_sales BY DATABASE FUNCTION FOR HDB LANGUAGE SQLSCRIPT\n\
                 OPTIONS READ-ONLY USING zsales.\n\
                 RETURN SELECT client, id FROM zsales WHERE year = :p_year;\n\
               ENDMETHOD.\n\
             ENDCLASS.",
        );
        let ws = Workspace::new(Box::new(p));
        let g = ws.call_graph(&[SourceRef::program("ZSALES_REPORT")], 2);
        let calls: Vec<String> = g
            .calls
            .iter()
            .map(|c| {
                format!(
                    "{} {}=>{} {:?} {:?}{}",
                    c.span.start.row,
                    c.class.as_deref().unwrap_or(""),
                    c.name,
                    c.options,
                    c.through,
                    if c.resolved { " resolved" } else { "" }
                )
            })
            .collect();
        assert_eq!(
            calls,
            [
                r#"2 ZCL_SALES_AMDP=>get_sales ["TABLE FUNCTION"] ["ZI_SALES", "ZTF_SALES"] resolved"#,
                r#"3 ZCL_SALES_AMDP=>get_sales ["TABLE FUNCTION"] ["ZTF_SALES"] resolved"#,
            ]
        );
        assert!(g.units.iter().any(|u| u.reference == "CLAS:ZCL_SALES_AMDP"));
        // in logic, the step reads the tables of the AMDP method too
        let logic = ws.logic(&SourceRef::program("ZSALES_REPORT"), 2);
        let tables: Vec<String> = logic.procedures[0]
            .body
            .iter()
            .flat_map(|s| {
                s.tables.iter().map(move |t| {
                    let via = t
                        .via
                        .as_ref()
                        .map(|v| format!(" via {}=>{}", v.class.as_deref().unwrap_or(""), v.name));
                    format!("{} {}{}", s.span.start.row, t.name, via.unwrap_or_default())
                })
            })
            .collect();
        assert_eq!(
            tables,
            [
                "2 ZI_SALES",
                "2 ZSALES via zcl_sales_amdp=>get_sales",
                "3 ZTF_SALES",
                "3 ZSALES via zcl_sales_amdp=>get_sales",
                "4 T100",
            ]
        );
        // no data definition T100: no call, no missing object
        assert!(g.missing.is_empty(), "{:?}", g.missing);
        // a table function whose data definition has another name, as SAP's
        // CDSFRWK_TF_FLIGHT_DETAILS of CDS_TF_FLIGHT_DETAILS
        struct Named(MemoryProvider);
        impl SourceProvider for Named {
            fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
                self.0.fetch(r)
            }
            fn data_definition(&self, entity: &str) -> abap_source::Result<Option<String>> {
                Ok((entity == "ZTF_OTHER_NAME").then(|| "ZDDL_TF".to_string()))
            }
            fn describe(&self) -> String {
                "named".into()
            }
        }
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZSALES_REPORT"),
            "REPORT zsales_report.\nSELECT * FROM ztf_other_name INTO TABLE @DATA(lt).",
        );
        p.insert(
            SourceRef::data_definition("ZDDL_TF"),
            "define table function ZTF_OTHER_NAME returns { key id : abap.char(10); }\n\
             implemented by method zcl_sales_amdp=>get_other;",
        );
        let ws = Workspace::new(Box::new(Named(p)));
        let calls = ws
            .call_graph(&[SourceRef::program("ZSALES_REPORT")], 1)
            .calls;
        assert_eq!(
            calls
                .iter()
                .map(|c| format!("{:?}=>{} {:?}", c.class, c.name, c.through))
                .collect::<Vec<_>>(),
            [r#"Some("ZCL_SALES_AMDP")=>get_other ["ZTF_OTHER_NAME"]"#]
        );
        // only names the follow patterns allow are looked up
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZSALES_REPORT"),
            "REPORT zsales_report.\nSELECT * FROM ztf_sales( p_year = '2026' ) INTO TABLE @DATA(lt).",
        );
        let ws = Workspace::new(Box::new(p)).with_follow(Follow {
            exclude: vec!["ZTF*".to_string()],
            ..Follow::default()
        });
        assert!(ws.cds("ZTF_SALES").is_none());
    }

    #[test]
    fn data_definitions_are_asked_at_once() {
        // a provider that tells for many names at once which are CDS
        // entities: tables get no request of their own (on the SAP_BASIS
        // 7.50 system each table cost a GET of a data definition and a query)
        struct Batch {
            inner: MemoryProvider,
            asked: Arc<Mutex<Vec<String>>>,
        }
        impl SourceProvider for Batch {
            fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
                self.asked.lock().unwrap().push(r.to_string());
                self.inner.fetch(r)
            }
            fn data_definition(&self, entity: &str) -> abap_source::Result<Option<String>> {
                self.asked.lock().unwrap().push(format!("one {entity}"));
                Ok(None)
            }
            fn data_definitions(
                &self,
                entities: &[String],
            ) -> abap_source::Result<Option<HashMap<String, String>>> {
                self.asked
                    .lock()
                    .unwrap()
                    .push(format!("batch {}", entities.join(" ")));
                Ok(Some(
                    entities
                        .iter()
                        .filter(|e| e.starts_with("ZI_") || e.starts_with("ZTF_"))
                        .map(|e| (e.clone(), e.clone()))
                        .collect(),
                ))
            }
            fn describe(&self) -> String {
                "batch".into()
            }
        }
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZSALES_REPORT"),
            "REPORT zsales_report.\n\
             SELECT * FROM zi_sales INTO TABLE @DATA(lt_view).\n\
             SELECT * FROM t100 INTO TABLE @DATA(lt_t100).\n\
             SELECT * FROM mara INNER JOIN marc ON marc~matnr = mara~matnr INTO TABLE @DATA(lt_mat).",
        );
        p.insert(
            SourceRef::data_definition("ZI_SALES"),
            "define view entity ZI_SALES as select from ZTF_SALES( p_year: '2026' ) { key id }",
        );
        p.insert(
            SourceRef::data_definition("ZTF_SALES"),
            "define table function ZTF_SALES with parameters p_year : abap.numc(4)\n\
             returns { key client : abap.clnt; key id : abap.char(10); }\n\
             implemented by method zcl_sales_amdp=>get_sales;",
        );
        let asked = Arc::new(Mutex::new(Vec::new()));
        let provider = Batch {
            inner: p,
            asked: asked.clone(),
        };
        let ws = Workspace::new(Box::new(provider));
        let calls = ws
            .call_graph(&[SourceRef::program("ZSALES_REPORT")], 1)
            .calls;
        assert!(calls // {calls:?}
            .iter()
            .any(|c| c.name == "get_sales" && c.through == ["ZI_SALES", "ZTF_SALES"]));
        let asked = asked.lock().unwrap().clone();
        let dictionary: Vec<&String> = asked
            .iter()
            .filter(|a| a.starts_with("batch") || a.starts_with("one") || a.starts_with("DDLS:"))
            .collect();
        assert_eq!(
            dictionary,
            [
                "batch MARA MARC T100 ZI_SALES",
                "DDLS:ZI_SALES",
                "batch ZTF_SALES",
                "DDLS:ZTF_SALES"
            ]
        );
    }

    #[test]
    fn amdp_arguments_are_no_types() {
        // CL_DEMO_AMDP_FUNCTIONS of the SAP trial: `clnt => :clnt` loaded
        // the classes CLNT and ":"
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_AMDP"),
            "CLASS zcl_amdp DEFINITION PUBLIC.\n\
               PUBLIC SECTION.\n\
                 INTERFACES if_amdp_marker_hdb.\n\
                 CLASS-METHODS get FOR TABLE FUNCTION ztf.\n\
             ENDCLASS.\n\
             CLASS zcl_amdp IMPLEMENTATION.\n\
               METHOD get BY DATABASE FUNCTION FOR HDB LANGUAGE SQLSCRIPT OPTIONS READ-ONLY.\n\
                 RETURN SELECT * FROM \"ZCL_OTHER=>GET\"( clnt => :clnt, carrid => :carrid );\n\
               ENDMETHOD.\n\
             ENDCLASS.",
        );
        let ws = Workspace::new(Box::new(p));
        let object = ws.object(&SourceRef::class("ZCL_AMDP")).unwrap();
        assert_eq!(named_types(&object), ["IF_AMDP_MARKER_HDB"]);
    }

    #[test]
    fn call_graph_across_objects() {
        let ws = workspace();
        let g = ws.call_graph(&[SourceRef::program("ZREPORT")], 2);
        let calls: Vec<String> = g
            .calls
            .iter()
            .map(|c| {
                format!(
                    "{} {:?} {}{}{}",
                    c.unit.as_deref().unwrap_or(""),
                    c.kind,
                    c.class
                        .as_deref()
                        .map(|x| format!("{x}."))
                        .unwrap_or_default(),
                    c.name,
                    if c.resolved { " resolved" } else { "" }
                )
            })
            .collect();
        assert_eq!(
            calls,
            [
                "PROG:ZREPORT Include ZREPORT_TOP resolved",
                "PROG:ZREPORT Include ZREPORT_MISSING",
                "PROG:ZREPORT Method zcl_app.create resolved",
                "PROG:ZREPORT Method zcl_app.run resolved",
                "PROG:ZREPORT Form log resolved",
                "PROG:ZREPORT Function Z_LOG",
                "CLAS:ZCL_APP Constructor zcl_app.constructor resolved",
                "CLAS:ZCL_APP Method zcl_app.get_repo resolved",
                "CLAS:ZCL_APP Method zif_repo.save resolved",
                "CLAS:ZCL_APP Method lcl_helper.help resolved",
            ]
        );
        assert_eq!(g.missing, ["FUNC:Z_LOG", "PROG:ZREPORT_MISSING"]);
        // zcl_base was loaded as superclass for the type of get_repo
        assert!(g
            .units
            .iter()
            .any(|u| u.reference == "CLAS:ZCL_APP/implementations"));
    }

    #[test]
    fn types_from_other_classes() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_USER"),
            "CLASS zcl_user DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_user IMPLEMENTATION.\n  METHOD run.\n    DATA(lo) = zcl_srv=>create( ).\n    DATA(ls) = lo->get( ).\n    DATA(lv_id) = lo->get( )-id.\n    DATA(lv_name) = lo->mv_name.\n    DATA(lt) = lo->zif_srv~list( ).\n    DATA(lt_alias) = lo->items( ).\n    DATA(lv_max) = zcl_srv=>gc_max.\n    lo->fetch( IMPORTING ev_count = DATA(lv_count) ).\n    DATA(lv_cast) = CAST zcl_srv( lo )->get( )-id.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_SRV"),
            "CLASS zcl_srv DEFINITION PUBLIC INHERITING FROM zcl_srv_base.\n  PUBLIC SECTION.\n    INTERFACES zif_srv.\n    ALIASES items FOR zif_srv~list.\n    TYPES: BEGIN OF ty_s, id TYPE i, END OF ty_s.\n    CONSTANTS gc_max TYPE i VALUE 10.\n    CLASS-METHODS create RETURNING VALUE(ro) TYPE REF TO zcl_srv.\n    METHODS get RETURNING VALUE(rs) TYPE ty_s.\nENDCLASS.\n\
CLASS zcl_srv IMPLEMENTATION.\n  METHOD create.\n  ENDMETHOD.\n  METHOD get.\n  ENDMETHOD.\n  METHOD zif_srv~list.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::class("ZCL_SRV_BASE"),
            "CLASS zcl_srv_base DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    DATA mv_name TYPE string.\n    METHODS fetch EXPORTING ev_count TYPE int8.\nENDCLASS.\nCLASS zcl_srv_base IMPLEMENTATION.\n  METHOD fetch.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::interface("ZIF_SRV"),
            "INTERFACE zif_srv PUBLIC.\n  TYPES ty_names TYPE STANDARD TABLE OF string WITH EMPTY KEY.\n  METHODS list RETURNING VALUE(rt) TYPE ty_names.\nENDINTERFACE.",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::class("ZCL_USER"), 1);
        let run = l
            .procedures
            .iter()
            .find(|p| p.block.name.eq_ignore_ascii_case("run"))
            .unwrap();
        let got: Vec<String> = run
            .body
            .iter()
            .flat_map(|s| s.writes.iter().filter(|w| w.declared))
            .map(|w| {
                let ty = w
                    .data_type
                    .as_ref()
                    .map(crate::types::tests::short)
                    .unwrap_or_default();
                format!("{} {ty}", w.name)
            })
            .collect();
        assert_eq!(
            got,
            [
                "lo ref zcl_srv",
                "ls structure zcl_srv=>ty_s",
                "lv_id i",
                "lv_name string",
                "lt table zif_srv=>ty_names of string",
                "lt_alias table zif_srv=>ty_names of string",
                "lv_max i",
                "lv_count int8",
                "lv_cast i",
            ]
        );
    }

    #[test]
    fn types_from_the_dictionary() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_DD"),
            "CLASS zcl_dd DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_dd IMPLEMENTATION.\n  METHOD run.\n    DATA lt_comps TYPE zabc_comp_tab.\n    DATA lt_names TYPE string_table.\n    DATA lt_other TYPE zdemo_rows.\n    LOOP AT lt_comps INTO DATA(ls_comp).\n      DATA(lv_name) = ls_comp-name.\n    ENDLOOP.\n    LOOP AT lt_names INTO DATA(lv_line).\n    ENDLOOP.\n    DATA(lv_flag) = VALUE zabc_flag( ).\n    LOOP AT lt_other INTO DATA(ls_other).\n    ENDLOOP.\n  ENDMETHOD.\nENDCLASS.",
        );
        p.insert(
            SourceRef::type_group("ZABC"),
            "TYPE-POOL zabc.\nTYPES zabc_flag TYPE c LENGTH 1.\nTYPES: BEGIN OF zabc_comp,\n         name TYPE string,\n         flag TYPE zabc_flag,\n       END OF zabc_comp,\n       zabc_comp_tab TYPE STANDARD TABLE OF zabc_comp WITH DEFAULT KEY.",
        );
        p.insert(
            SourceRef::table_type("STRING_TABLE"),
            "<ttyp:tableType><ttyp:rowType><ttyp:typeKind>predefinedAbapType</ttyp:typeKind><ttyp:typeName/><ttyp:builtInType><ttyp:dataType>STRING</ttyp:dataType><ttyp:length>000000</ttyp:length><ttyp:decimals>000000</ttyp:decimals></ttyp:builtInType></ttyp:rowType></ttyp:tableType>",
        );
        p.insert(
            SourceRef::table_type("ZDEMO_ROWS"),
            "<DD40V><TYPENAME>ZDEMO_ROWS</TYPENAME><ROWTYPE>ZDEMO_ROW</ROWTYPE><ROWKIND>S</ROWKIND><DATATYPE>STRU</DATATYPE></DD40V>",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::class("ZCL_DD"), 1);
        let run = &l.procedures[0];
        let mut got = Vec::new();
        fn walk(steps: &[m::Step], got: &mut Vec<String>) {
            for s in steps {
                for w in s.writes.iter().filter(|w| w.declared) {
                    let ty = w
                        .data_type
                        .as_ref()
                        .map(crate::types::tests::short)
                        .unwrap_or_default();
                    got.push(format!("{} {ty}", w.name));
                }
                walk(&s.children, got);
            }
        }
        walk(&run.body, &mut got);
        assert_eq!(
            got,
            [
                "ls_comp structure zabc_comp",
                "lv_name string",
                "lv_line string",
                "lv_flag c(1) zabc_flag",
                "ls_other named zdemo_row",
            ]
        );
        println!("missing: {:?}", l.missing);
    }

    #[test]
    fn failed_type_lookups_are_notes() {
        let class = "CLASS zcl_dd DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_dd IMPLEMENTATION.\n  METHOD run.\n    DATA lt_names TYPE string_table.\n    DATA lt_comps TYPE abap_compdescr_tab.\n    LOOP AT lt_names INTO DATA(lv_line).\n    ENDLOOP.\n    LOOP AT lt_comps INTO DATA(ls_comp).\n    ENDLOOP.\n  ENDMETHOD.\nENDCLASS.";
        let p = abap_source::FnProvider::new("test", move |r| match r.kind {
            ObjectKind::Clas if r.name == "ZCL_DD" && r.part.is_none() => {
                Ok(Some(class.to_string()))
            }
            ObjectKind::Ttyp | ObjectKind::Type => Err(SourceError::Http {
                status: 500,
                url: format!("/sap/bc/adt/ddic/{}", r.name.to_ascii_lowercase()),
            }),
            _ => Ok(None),
        });
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::class("ZCL_DD"), 1);
        // the analysis did not fail: the lookups only add types
        assert!(l.errors.is_empty(), "{:?}", l.errors);
        let notes: Vec<&String> = l
            .notes
            .iter()
            .filter(|n| n.contains("lookups failed"))
            .collect();
        assert_eq!(notes.len(), 2, "{:?}", l.notes);
        // abap_compdescr_tab is asked as a table type too, its type group failed
        assert!(notes[0].starts_with("table types: 2 lookups failed, their types stay names"));
        // the first by name
        assert!(notes[0].contains("(first: TTYP:ABAP_COMPDESCR_TAB: HTTP 500"));
        assert!(notes[1].starts_with(
            "type groups: 1 lookups failed, their types stay names (first: TYPE:ABAP: HTTP 500"
        ));
    }

    #[test]
    fn types_of_data_elements_domains_and_structures() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_DD"),
            "CLASS zcl_dd DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_dd IMPLEMENTATION.\n  METHOD run.\n    DATA ls_order TYPE zs_order.\n    DATA(ls_copy) = ls_order.\n    DATA(lv_id) = ls_order-id.\n    DATA(lv_created) = ls_order-created.\n    DATA(lv_amount) = ls_order-amount.\n    DATA(lv_text) = ls_order-text.\n    DATA(lv_kind) = VALUE zd_kind( ).\n    DATA(lo_x) = VALUE zd_ref( ).\n    DATA(lv_other) = VALUE zd_unknown( ).\n  ENDMETHOD.\nENDCLASS.",
        );
        // abapGit: a structure with an include, a column of a built-in type
        p.insert(
            SourceRef::table("ZS_ORDER"),
            "<abapGit><DD03P_TABLE>\
<DD03P><FIELDNAME>.INCLUDE</FIELDNAME><PRECFIELD>ZS_KEY</PRECFIELD></DD03P>\
<DD03P><FIELDNAME>AMOUNT</FIELDNAME><DATATYPE>CURR</DATATYPE><LENG>000015</LENG><DECIMALS>000002</DECIMALS></DD03P>\
<DD03P><FIELDNAME>TEXT</FIELDNAME><ROLLNAME>ZD_TEXT</ROLLNAME><COMPTYPE>E</COMPTYPE></DD03P>\
</DD03P_TABLE></abapGit>",
        );
        // ADT: the DDL source
        p.insert(
            SourceRef::table("ZS_KEY"),
            "define structure zs_key {\n  id      : zd_id;\n  created : abap.dats not null;\n}",
        );
        // abapGit keeps the type of a data element in its domain
        p.insert(
            SourceRef::data_element("ZD_ID"),
            "<DD04V><ROLLNAME>ZD_ID</ROLLNAME><DOMNAME>ZDOM_ID</DOMNAME><REFKIND>D</REFKIND></DD04V>",
        );
        p.insert(
            SourceRef::domain("ZDOM_ID"),
            "<DD01V><DOMNAME>ZDOM_ID</DOMNAME><DATATYPE>NUMC</DATATYPE><LENG>000010</LENG></DD01V>",
        );
        // ADT gives the type of the domain with the data element
        p.insert(
            SourceRef::data_element("ZD_TEXT"),
            "<dtel:dataElement><dtel:typeKind>domain</dtel:typeKind><dtel:typeName>ZDOM_TEXT</dtel:typeName><dtel:dataType>CHAR</dtel:dataType><dtel:dataTypeLength>000040</dtel:dataTypeLength><dtel:dataTypeDecimals>000000</dtel:dataTypeDecimals></dtel:dataElement>",
        );
        p.insert(
            SourceRef::data_element("ZD_KIND"),
            "<DD04V><ROLLNAME>ZD_KIND</ROLLNAME><DATATYPE>CHAR</DATATYPE><LENG>000002</LENG></DD04V>",
        );
        p.insert(
            SourceRef::data_element("ZD_REF"),
            "<DD04V><ROLLNAME>ZD_REF</ROLLNAME><DOMNAME>ZCL_X</DOMNAME><REFKIND>R</REFKIND><REFTYPE>C</REFTYPE></DD04V>",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::class("ZCL_DD"), 1);
        assert!(l.errors.is_empty(), "{:?}", l.errors);
        let got: Vec<String> = l.procedures[0]
            .body
            .iter()
            .flat_map(|s| s.writes.iter().filter(|w| w.declared))
            .map(|w| {
                let ty = w.data_type.as_ref().unwrap();
                let element = ty.data_element.as_deref().unwrap_or_default();
                format!("{} {} {element}", w.name, crate::types::tests::short(ty))
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert_eq!(
            got,
            [
                "ls_copy structure zs_order",
                "lv_id n(10) ZD_ID",
                "lv_created d",
                "lv_amount p(8,2)",
                "lv_text c(40) ZD_TEXT",
                "lv_kind c(2) ZD_KIND",
                "lo_x ref zcl_x",
                "lv_other named zd_unknown",
            ]
        );
    }

    #[test]
    fn dictionary_lookups_bounded() {
        let provider = || {
            let mut p = MemoryProvider::new();
            p.insert(
                SourceRef::class("ZCL_DD"),
                "CLASS zcl_dd DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS run.\nENDCLASS.\n\
CLASS zcl_dd IMPLEMENTATION.\n  METHOD run.\n    DATA(lv_a) = VALUE zd_a( ).\n    DATA(lv_b) = VALUE zd_b( ).\n  ENDMETHOD.\nENDCLASS.",
            );
            for name in ["ZD_A", "ZD_B"] {
                p.insert(
                    SourceRef::data_element(name),
                    "<DD04V><DATATYPE>CHAR</DATATYPE><LENG>000002</LENG></DD04V>",
                );
            }
            Box::new(p)
        };
        let types = |dictionary: Option<usize>| -> (Vec<String>, Vec<String>) {
            let ws = Workspace::new(provider()).with_follow(Follow {
                dictionary,
                ..Follow::default()
            });
            let l = ws.logic(&SourceRef::class("ZCL_DD"), 1);
            let types = l.procedures[0]
                .body
                .iter()
                .flat_map(|s| s.writes.iter().filter(|w| w.declared))
                .map(|w| crate::types::tests::short(w.data_type.as_ref().unwrap()))
                .collect();
            (types, l.notes)
        };
        let (all, notes) = types(None);
        assert_eq!(all, ["c(2)", "c(2)"]);
        assert!(notes.is_empty(), "{notes:?}");
        let (one, notes) = types(Some(1));
        assert_eq!(one, ["c(2)", "named zd_b"]);
        assert!(
            notes.len() == 1 && notes[0].starts_with("dictionary: limit of 1 lookups, "),
            "{notes:?}"
        );
        let (none, _) = types(Some(0));
        assert_eq!(none, ["named zd_a", "named zd_b"]);
    }

    #[test]
    fn inline_declarations_typed_by_function_module_parameters() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZCALLER"),
            "REPORT zcaller.\nSTART-OF-SELECTION.\n  CALL FUNCTION 'Z_GET'\n    EXPORTING\n      iv_key = 1\n    IMPORTING\n      ev_id    = DATA(lv_id)\n      et_rows  = DATA(lt_rows)\n      ev_count = DATA(lv_count)\n      ev_gone  = DATA(lv_gone).\n  CALL FUNCTION lv_name IMPORTING ev_id = DATA(lv_dynamic).",
        );
        p.insert(
            SourceRef::function_module("Z_GET"),
            "FUNCTION z_get.\n*\"----------------------------------------------------------------------\n*\"*\"Local Interface:\n*\"  IMPORTING\n*\"     VALUE(IV_KEY) TYPE I\n*\"  EXPORTING\n*\"     VALUE(EV_ID) TYPE ZD_ID\n*\"     VALUE(ET_ROWS) TYPE STRING_TABLE\n*\"     VALUE(EV_COUNT) TYPE I\n*\"----------------------------------------------------------------------\nENDFUNCTION.",
        );
        p.insert(
            SourceRef::data_element("ZD_ID"),
            "<DD04V><ROLLNAME>ZD_ID</ROLLNAME><DATATYPE>NUMC</DATATYPE><LENG>000008</LENG></DD04V>",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZCALLER"), 1);
        assert!(l.errors.is_empty(), "{:?}", l.errors);
        let mut got = Vec::new();
        fn walk(steps: &[m::Step], got: &mut Vec<String>) {
            for s in steps {
                for w in s.writes.iter().filter(|w| w.declared) {
                    let ty = w.data_type.as_ref().map(crate::types::tests::short);
                    got.push(
                        format!("{} {}", w.name, ty.unwrap_or_default())
                            .trim_end()
                            .to_string(),
                    );
                }
                walk(&s.children, got);
            }
        }
        for p in &l.procedures {
            walk(&p.body, &mut got);
        }
        assert_eq!(
            got,
            [
                "lv_id n(8)",
                "lt_rows named string_table",
                "lv_count i",
                "lv_gone",
                "lv_dynamic"
            ]
        );
    }

    #[test]
    fn signatures_from_function_group_xml() {
        let dir = std::env::temp_dir().join(format!("abap-ws-fugr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files = [
            (
                "zcaller.prog.abap",
                "REPORT zcaller.\nSTART-OF-SELECTION.\n  CALL FUNCTION 'Z_VIEW'\n    IMPORTING\n      ev_name  = DATA(lv_name)\n      ev_count = DATA(lv_count).",
            ),
            // generated code: no signature in the source
            ("zgrp.fugr.z_view.abap", "FUNCTION z_view.\n  ev_count = 1.\nENDFUNCTION."),
            ("zgrp.fugr.saplzgrp.abap", "FUNCTION-POOL zgrp."),
            (
                "zgrp.fugr.xml",
                "<abapGit><asx:abap><asx:values><FUNCTIONS><item><FUNCNAME>Z_VIEW</FUNCNAME>\
<EXPORT><RSEXP><PARAMETER>EV_NAME</PARAMETER><DBFIELD>ZS_ROW-NAME</DBFIELD></RSEXP>\
<RSEXP><PARAMETER>EV_COUNT</PARAMETER><TYP>I</TYP></RSEXP></EXPORT>\
</item></FUNCTIONS></asx:values></asx:abap></abapGit>",
            ),
            (
                "zs_row.tabl.xml",
                "<abapGit><DD03P_TABLE><DD03P><FIELDNAME>NAME</FIELDNAME><ROLLNAME>ZD_NAME</ROLLNAME></DD03P></DD03P_TABLE></abapGit>",
            ),
            (
                "zd_name.dtel.xml",
                "<abapGit><DD04V><ROLLNAME>ZD_NAME</ROLLNAME><DATATYPE>CHAR</DATATYPE><LENG>000030</LENG></DD04V></abapGit>",
            ),
        ];
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let ws = Workspace::new(Box::new(
            abap_source::FsProvider::new(vec![dir.clone()]).unwrap(),
        ));
        let fm = ws.object(&SourceRef::function_module("Z_VIEW")).unwrap();
        let params: Vec<&str> = fm.symbols.function_modules[0]
            .parameters
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(params, ["EV_NAME", "EV_COUNT"]);
        let l = ws.logic(&SourceRef::program("ZCALLER"), 1);
        let got: Vec<String> = l
            .procedures
            .iter()
            .flat_map(|p| &p.body)
            .flat_map(|s| s.writes.iter().filter(|w| w.declared))
            .map(|w| {
                let ty = w.data_type.as_ref().map(crate::types::tests::short);
                format!("{} {}", w.name, ty.unwrap_or_default())
            })
            .collect();
        assert_eq!(got, ["lv_name c(30)", "lv_count i"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screens_and_their_dialog_modules() {
        let dir = std::env::temp_dir().join(format!("abap-ws-dynpro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files = [
            (
                "zdialog.prog.abap",
                "REPORT zdialog.\nSELECTION-SCREEN BEGIN OF SCREEN 500.\nPARAMETERS p_x TYPE i.\nSELECTION-SCREEN END OF SCREEN 500.\n\
START-OF-SELECTION.\n  CALL SCREEN 100.\n\
MODULE status_0100 OUTPUT.\n  SET SCREEN 200.\nENDMODULE.\n\
MODULE user_command_0100 INPUT.\n  LEAVE TO SCREEN 0.\n  CALL SCREEN 300 STARTING AT 5 5.\n  LEAVE TO SCREEN 500.\n  CALL SCREEN 1000.\nENDMODULE.",
            ),
            // flow logic in the XML
            (
                "zdialog.prog.xml",
                "<abapGit><asx:abap><asx:values><DYNPROS><item><HEADER><PROGRAM>ZDIALOG</PROGRAM><SCREEN>0100</SCREEN></HEADER>\
<FLOW_LOGIC><RPY_DYFLOW><LINE>PROCESS BEFORE OUTPUT.</LINE></RPY_DYFLOW><RPY_DYFLOW><LINE> MODULE status_0100.</LINE></RPY_DYFLOW><RPY_DYFLOW/>\
<RPY_DYFLOW><LINE>PROCESS AFTER INPUT.</LINE></RPY_DYFLOW><RPY_DYFLOW><LINE> MODULE user_command_0100 AT EXIT-COMMAND.</LINE></RPY_DYFLOW></FLOW_LOGIC></item>\
<item><HEADER><PROGRAM>ZDIALOG</PROGRAM><SCREEN>0200</SCREEN></HEADER></item></DYNPROS></asx:values></asx:abap></abapGit>",
            ),
            // in a file of its own, as abapGit can write it
            (
                "zdialog.prog.screen_0200.abap",
                "PROCESS BEFORE OUTPUT.\n  MODULE status_0200.\nPROCESS AFTER INPUT.\n  FIELD gv_x MODULE check_x ON REQUEST.",
            ),
        ];
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let ws = Workspace::new(Box::new(
            abap_source::FsProvider::new(vec![dir.clone()]).unwrap(),
        ));
        let graph = ws.call_graph(&[SourceRef::program("ZDIALOG")], 1);
        let got: Vec<String> = graph
            .calls
            .iter()
            .filter(|c| matches!(c.kind, m::CallKind::Screen | m::CallKind::Module))
            .map(|c| {
                let from = c.from.as_ref().map(|b| format!("{} {}", b.kind, b.name));
                format!(
                    "{:?} {} from {} resolved {} [{}]",
                    c.kind,
                    c.name,
                    from.unwrap_or_default(),
                    c.resolved,
                    c.options.join(", ")
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                "Screen 0100 from event START-OF-SELECTION resolved true [CALL]",
                "Screen 0200 from module status_0100 resolved true [SET]",
                "Screen 0300 from module user_command_0100 resolved false [CALL, STARTING AT]",
                // a selection screen; PARAMETERS only in it: no screen 1000
                "Screen 0500 from module user_command_0100 resolved true [LEAVE]",
                "Screen 1000 from module user_command_0100 resolved false [CALL]",
                "Module status_0100 from screen 0100 resolved true [BEFORE OUTPUT]",
                "Module user_command_0100 from screen 0100 resolved true [AFTER INPUT, AT EXIT-COMMAND]",
                "Module status_0200 from screen 0200 resolved false [BEFORE OUTPUT]",
                "Module check_x from screen 0200 resolved false [AFTER INPUT, ON REQUEST]",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Records what is asked for; has the infotype tables of a system.
    struct Asked(MemoryProvider, Arc<Mutex<Vec<String>>>);

    impl SourceProvider for Asked {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            self.1.lock().unwrap().push(r.to_string());
            self.0.fetch(r)
        }
        fn infotype_tables(&self) -> abap_source::Result<Option<HashMap<String, InfotypeTables>>> {
            self.1.lock().unwrap().push("T777D".into());
            let row = |n: &str, table: &str, applicants: &str| {
                let some = |t: &str| (!t.is_empty()).then(|| t.to_string());
                let tables = InfotypeTables {
                    table: some(table),
                    applicants: some(applicants),
                };
                (n.to_string(), tables)
            };
            Ok(Some(HashMap::from([
                row("0002", "PA0002", "PB0002"),
                row("9061", "HRP9061", ""),
                row("9611", "ZCUSTOM", ""),
                row("1960", "/ABC/HRP1960", ""),
                row("4000", "", "PB4000"),
            ])))
        }
        fn describe(&self) -> String {
            "asked".into()
        }
    }

    fn asked(program: &str) -> (Workspace, Arc<Mutex<Vec<String>>>) {
        let mut p = MemoryProvider::new();
        p.insert(SourceRef::program("ZREP"), program);
        let asked = Arc::new(Mutex::new(Vec::new()));
        (Workspace::new(Box::new(Asked(p, asked.clone()))), asked)
    }

    /// The text of a call up to an arrow in its arguments is no class.
    #[test]
    fn arrows_in_arguments_name_no_class() {
        let (ws, asked) = asked(
            "REPORT zrep.\nDATA go TYPE REF TO zcl_buf.\nFORM f.\n  go->add( EXPORTING iv_a = ms-b iv_life = zif_buf=>gc_x ).\n  DATA(x) = go->get( iv_life = zif_buf=>gc_x )->b.\nENDFORM.",
        );
        ws.logic(&SourceRef::program("ZREP"), 1);
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|a| a == "CLAS:ZCL_BUF"), "{asked:?}");
        assert!(asked.iter().all(|a| !a.contains('(')), "{asked:?}");
    }

    #[test]
    fn infotype_tables_of_the_system() {
        let (ws, asked) = asked(
            "REPORT zrep.\nTABLES: pernr, objec.\nINFOTYPES: 0001, 9061, 9611, 1960, 4000.\nGET pernr.\n  CALL FUNCTION 'HR_READ_INFOTYPE' EXPORTING tclas = 'B' infty = '0002'.\n  CALL FUNCTION 'HR_READ_INFOTYPE' EXPORTING infty = '9611'.\nGET objec.\n  WRITE 'x'.",
        );
        let l = ws.logic(&SourceRef::program("ZREP"), 0);
        let tables = |name: &str| {
            let p = l.procedures.iter().find(|p| p.block.name == name).unwrap();
            let mut out: Vec<Vec<String>> = Vec::new();
            for s in &p.body {
                if !s.tables.is_empty() {
                    out.push(s.tables.iter().map(|t| t.name.clone()).collect());
                }
            }
            out
        };
        assert_eq!(
            tables("GET pernr"),
            [vec!["PA0001", "ZCUSTOM"], vec!["PB0002"], vec!["ZCUSTOM"]]
        );
        // a table of a name of its own is what reads it
        assert_eq!(
            tables("GET objec"),
            [vec!["HRP9061", "ZCUSTOM", "/ABC/HRP1960"]]
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.iter().filter(|a| *a == "T777D").count(), 1);
    }

    #[test]
    fn programs_without_infotypes_ask_for_no_tables() {
        let (ws, asked) = asked("REPORT zrep.\nSELECT * FROM t000 INTO TABLE lt.");
        ws.logic(&SourceRef::program("ZREP"), 0);
        assert!(asked.lock().unwrap().iter().all(|a| a != "T777D"));
    }

    /// The name of a classic BAdI need not be that of its interface.
    #[test]
    fn classic_badis_by_exit_name() {
        let mut p = MemoryProvider::new();
        p.insert_badi(Badi {
            name: "ZSTRUAUTH".into(),
            interface: Some("ZIF_EX_AUTHORITY".into()),
            implementations: vec!["ZCL_IM_AUTH".into()],
            fallback: None,
            classic: true,
        });
        p.insert(
            SourceRef::program("ZREP"),
            "REPORT zrep.\nCONSTANTS c_exit TYPE c LENGTH 20 VALUE 'ZSTRUAUTH'.\nDATA lo TYPE REF TO object.\nSTART-OF-SELECTION.\n  CALL METHOD cl_exithandler=>get_instance EXPORTING exit_name = 'ZSTRUAUTH' CHANGING instance = lo.\n  cl_exithandler=>get_instance( EXPORTING exit_name = c_exit CHANGING instance = lo ).\n  cl_exithandler=>get_instance( EXPORTING exit_name = lv CHANGING instance = lo ).",
        );
        let ws = Workspace::new(Box::new(p));
        assert_eq!(
            ws.exit_badi("zstruauth").unwrap().interface.as_deref(),
            Some("ZIF_EX_AUTHORITY")
        );
        assert_eq!(ws.exit_badi("ZIF_EX_AUTHORITY"), None);
        let g = ws.call_graph(&[SourceRef::program("ZREP")], 1);
        let found: Vec<(Option<&str>, usize)> = g
            .calls
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case("get_instance"))
            .map(|c| (c.badi.as_deref(), c.implementations.len()))
            .collect();
        assert_eq!(
            found,
            [(Some("ZSTRUAUTH"), 1), (Some("ZSTRUAUTH"), 1), (None, 0)]
        );
        let text = crate::text::call_graph(&g);
        assert!(
            text.contains("[BADI ZSTRUAUTH, runs ZCL_IM_AUTH]"),
            "{text}"
        );
    }

    /// The provider of an SAP system: CDS entities and SQL views by their
    /// data definition, and views of the ABAP Dictionary.
    struct Views {
        inner: MemoryProvider,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl SourceProvider for Views {
        fn fetch(&self, r: &SourceRef) -> abap_source::Result<Option<abap_source::Source>> {
            self.inner.fetch(r)
        }
        fn data_definitions(
            &self,
            entities: &[String],
        ) -> abap_source::Result<Option<HashMap<String, String>>> {
            let mut asked = self.asked.lock().unwrap();
            asked.push(format!("cds {}", entities.join(" ")));
            Ok(Some(
                entities
                    .iter()
                    .filter_map(|e| match e.as_str() {
                        "ZVITEM" => Some((e.clone(), "ZI_ITEM".to_string())),
                        _ => (e.starts_with("ZI_") || e.starts_with("ZTF_"))
                            .then(|| (e.clone(), e.clone())),
                    })
                    .collect(),
            ))
        }
        fn view_tables(
            &self,
            names: &[String],
        ) -> abap_source::Result<Option<HashMap<String, Vec<String>>>> {
            let mut asked = self.asked.lock().unwrap();
            asked.push(format!("dictionary {}", names.join(" ")));
            let view = |n: &&String| *n == "ZV_PART";
            Ok(Some(
                names
                    .iter()
                    .filter(view)
                    .map(|n| (n.clone(), vec!["ZPART".into(), "ZPARTT".into()]))
                    .collect(),
            ))
        }
        fn describe(&self) -> String {
            "views".into()
        }
    }

    fn views_provider(program: &str) -> (Views, Arc<Mutex<Vec<String>>>) {
        let mut p = MemoryProvider::new();
        p.insert(SourceRef::program("ZREP"), program);
        for (name, source) in [
            (
                "ZI_ORDER",
                "define view entity ZI_ORDER as select from zorder as o
  inner join ZI_Item as i on i.id = o.id
  association [0..1] to ZI_Status as _Status on _Status.id = o.status
  association [0..1] to ZI_Partner as _Partner on _Partner.id = o.partner
{ key o.id, _Status.name as StatusName, i._Part.name as PartName, i._Part as _ItemPart, _Partner }",
            ),
            (
                "ZI_ITEM",
                "@AbapCatalog.sqlViewName: 'ZVITEM'
define view ZI_Item as select from zitem association [0..1] to ZI_Part as _Part on _Part.id = zitem.part
{ key id, _Part }",
            ),
            ("ZI_PART", "define view entity ZI_Part as select from zv_part { key id, name }"),
            (
                "ZI_STATUS",
                "define view entity ZI_Status as select from zstatus { key id, name }
union select from zstatus_old { key id, name }",
            ),
            ("ZI_PARTNER", "define view entity ZI_Partner as select from ZTF_Partner { key id }"),
            (
                "ZTF_PARTNER",
                "define table function ZTF_Partner returns { id : abap.char(10); } implemented by method zcl_p=>get;",
            ),
        ] {
            p.insert(SourceRef::data_definition(name), source);
        }
        let asked = Arc::new(Mutex::new(Vec::new()));
        let provider = Views {
            inner: p,
            asked: asked.clone(),
        };
        (provider, asked)
    }

    fn view_lines(l: &m::FileLogic) -> Vec<String> {
        l.views
            .iter()
            .map(|v| {
                let entity = v.entity.as_deref().unwrap_or("-");
                format!(
                    "{} {entity} {} | {}",
                    v.name,
                    v.tables.join(","),
                    v.unknown.join(",")
                )
            })
            .collect()
    }

    #[test]
    fn tables_behind_views() {
        let (p, asked) = views_provider(
            "REPORT zrep.
SELECT * FROM zi_order INTO TABLE @DATA(a).
SELECT * FROM zvitem INTO TABLE @DATA(b).
SELECT * FROM zv_part INNER JOIN t100 ON t100~msgnr = zv_part~id INTO TABLE @DATA(c).",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZREP"), 1);
        assert_eq!(
            view_lines(&l),
            [
                // the association to the partner is only exposed; the name
                // of the part comes from the association of the item
                "ZI_ORDER - ZITEM,ZORDER,ZPART,ZPARTT,ZSTATUS,ZSTATUS_OLD | ",
                "ZVITEM ZI_ITEM ZITEM | ",
                "ZV_PART - ZPART,ZPARTT | ",
            ]
        );
        let asked = asked.lock().unwrap();
        // the program, what its views read, and the associations: no
        // query for a single table
        let cds: Vec<&String> = asked.iter().filter(|a| a.starts_with("cds")).collect();
        assert_eq!(cds[0], "cds T100 ZI_ORDER ZVITEM ZV_PART");
        assert_eq!(cds[1], "cds ZITEM ZI_ITEM ZORDER");
        let dictionary = asked.iter().filter(|a| a.starts_with("dictionary"));
        assert_eq!(dictionary.count(), 1);
        let text = crate::text::logic(&l);
        assert!(
            text.starts_with(
                "view ZI_ORDER reads ZITEM, ZORDER, ZPART, ZPARTT, ZSTATUS, ZSTATUS_OLD
view ZVITEM (CDS ZI_ITEM) reads ZITEM
view ZV_PART reads ZPART, ZPARTT
"
            ),
            "{text}"
        );
    }

    #[test]
    fn entities_read_through_path_expressions() {
        let (p, _) = views_provider(
            "REPORT zrep.
SELECT id, \\_status-name, \\_itempart-name AS p FROM zi_order INTO TABLE @DATA(a).
SELECT * FROM zi_order\\_partner AS p INTO TABLE @DATA(b).",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZREP"), 1);
        let reads: Vec<Vec<&str>> = l.procedures[0]
            .body
            .iter()
            .filter(|s| !s.tables.is_empty())
            .map(|s| s.tables.iter().map(|t| t.name.as_str()).collect())
            .collect();
        assert_eq!(
            reads,
            [
                vec!["ZI_ORDER", "ZI_STATUS", "ZI_PART"],
                vec!["ZI_ORDER", "ZI_PARTNER"]
            ]
        );
        assert!(view_lines(&l).contains(&"ZI_PARTNER -  | ZTF_PARTNER".to_string()));
    }

    #[test]
    fn views_not_loaded_are_named() {
        let program = "REPORT zrep.\nSELECT * FROM zi_order INTO TABLE @DATA(a).\nSELECT * FROM t100 INTO TABLE @DATA(b).";
        let (p, _) = views_provider(program);
        let follow = Follow {
            include: vec!["ZREP".into()],
            ..Follow::default()
        };
        let ws = Workspace::new(Box::new(p)).with_follow(follow);
        let l = ws.logic(&SourceRef::program("ZREP"), 1);
        assert_eq!(view_lines(&l), ["ZI_ORDER -  | ZI_ORDER"]);
        assert!(crate::text::logic(&l).starts_with("view ZI_ORDER: tables not known\n"));
        // no lookups allowed: nothing is said about views
        let (p, asked) = views_provider(program);
        let follow = Follow {
            dictionary: Some(0),
            ..Follow::default()
        };
        let ws = Workspace::new(Box::new(p)).with_follow(follow);
        let l = ws.logic(&SourceRef::program("ZREP"), 1);
        assert!(l.views.is_empty() && asked.lock().unwrap().is_empty());
    }
}
