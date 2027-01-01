//! The logic of procedures: statements as a tree along the control
//! structures, the conditions every statement runs under, a control flow
//! graph, and the data flow from writes to reads (reaching definitions).
//!
//! Calls are followed: what a called procedure reads and writes outside of
//! itself (attributes, global data, database tables) is added to the calling
//! statement before the data flow of the caller is computed. For one file
//! the procedures of that file are followed, through a [`Workspace`] also
//! those of other objects.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use abap_model as m;
use abap_source::SourceRef;
use abap_syntax::expr::{Access, Cond, CondKind, DataRef, Expr, ExprKind, Head, Item, Link};
use abap_syntax::operands::operands;
use abap_syntax::structure;
use abap_syntax::system::{self, SystemField};
use abap_syntax::{decl, join_tokens, File, Statement, StatementKind as K, Token, TokenKind};

use crate::args::{call_args, Actual, At, CallArgs};
use crate::calls::{includes_interface, span_of, type_info, CallExtractor, SymbolsResolver};
use crate::context::statement_blocks;
use crate::db::{db_access_with, literal_constants};
use crate::workspace::{Object, Workspace};

/// The logic of the procedures of an ABAP source.
pub fn logic(source: &str) -> m::FileLogic {
    logic_of(&abap_syntax::parse(source))
}

/// Like [`logic`], for a parsed file.
pub fn logic_of(file: &File) -> m::FileLogic {
    let symbols = Arc::new(crate::symbols_of(file));
    let resolver = SymbolsResolver {
        symbols: &symbols,
        fallback: None,
    };
    let calls = CallExtractor {
        file,
        symbols: &symbols,
        resolver: &resolver,
        program: crate::calls::main_program(&symbols),
        globals: &HashMap::new(),
    }
    .calls_of_program();
    let attributes = |class: &str| class_attributes(&symbols, None, class);
    let globals = Globals::of(&[file], &symbols, &attributes, None);
    let (procs, _) = build_unit(
        file,
        None,
        &symbols,
        &globals,
        &attributes,
        calls,
        None,
        &crate::hr::Tables::default(),
        &|_| Vec::new(),
        &|| false,
    );
    let mut engine = Engine::new(None, 0);
    engine.objects.push(ObjectLogic {
        reference: None,
        symbols: symbols.clone(),
        procs,
        depth: 0,
    });
    m::FileLogic {
        schema_version: m::SCHEMA_VERSION,
        object: None,
        procedures: engine.finish(0),
        missing: Vec::new(),
        skipped: Vec::new(),
        views: Vec::new(),
        errors: Vec::new(),
        notes: Vec::new(),
    }
}

impl Workspace {
    /// The logic of all sources of an object: class parts, includes,
    /// function modules. Data declared at program level in any of them, e.g.
    /// in the TOP include, has the scope `global`. Calls into other objects
    /// are followed up to `depth` hops, calls within the object always.
    pub fn logic(&self, root: &SourceRef, depth: u32) -> m::FileLogic {
        // the engine loads callees one by one: load them before, several at once
        self.add_roots(std::slice::from_ref(root));
        self.preload(std::slice::from_ref(root), depth);
        let mut engine = Engine::new(Some(self), depth);
        let procedures = match engine.load(root, 0) {
            Some(o) => engine.finish(o),
            None => Vec::new(),
        };
        let mut tables = BTreeSet::new();
        for p in &procedures {
            walk(&p.body, &mut |s| {
                // no stores, and no names known only at runtime
                let named = |t: &&m::TableAccess| t.store.is_none() && !t.name.starts_with('(');
                tables.extend(s.tables.iter().filter(named).map(|t| t.name.clone()));
            });
        }
        let views = self.views(tables);
        let mut notes = self.notes();
        if engine.not_analyzed > 0 {
            notes.push(format!(
                "cancelled: {} procedures were not analyzed",
                engine.not_analyzed
            ));
            notes.sort();
        }
        m::FileLogic {
            schema_version: m::SCHEMA_VERSION,
            object: Some(root.object().to_string()),
            procedures,
            missing: engine.missing.into_iter().collect(),
            skipped: self.skipped(),
            views,
            errors: self.errors(),
            notes,
        }
    }
}

// ----- following calls -------------------------------------------------------

/// Calls through an interface are followed into at most this many
/// implementations; with more, which one runs says too little.
pub(crate) const MAX_IMPLEMENTATIONS: usize = 10;

/// Subclasses looked at for redefinitions of a called method; with more,
/// a class is too general to tell which redefinition runs.
const MAX_SUBCLASSES: usize = 50;

/// What a written value depends on in the procedure writing it, in its names.
#[derive(Clone, Default)]
struct Deps {
    /// data outside of the procedure
    reads: Vec<(String, m::DataScope)>,
    /// parameters, so the arguments of a call
    formals: Vec<String>,
    tables: Vec<String>,
}

/// A parameter a procedure writes.
#[derive(Clone)]
struct ParamWrite {
    formal: String,
    deps: Deps,
    /// written through the reference it holds: the paths behind it, like
    /// `->*` or `->mv_x`
    through: Vec<String>,
    /// data outside of the procedure a reference parameter is bound to
    refs: Vec<(String, m::DataScope)>,
}

/// What a procedure reads and writes outside of itself, as its callers see it.
#[derive(Clone, Default)]
struct Summary {
    parameters: Vec<m::ProcedureParameter>,
    reads: Vec<(String, m::DataScope)>,
    writes: Vec<(String, m::DataScope, Deps)>,
    params: Vec<ParamWrite>,
    /// tables read, and tables written with what the rows depend on
    tables: Vec<(m::TableAccess, Option<Deps>)>,
}

/// A field symbol or reference bound by a step to data: (step, alias,
/// target, scope of the target).
type Binding = (u32, String, String, m::DataScope);

/// A call to follow.
struct PendingCall {
    step: u32,
    call: m::Call,
    args: Option<CallArgs>,
    /// data deciding which procedure runs: the operand of a dynamic call
    deciding: Vec<String>,
}

/// A procedure with the calls of its steps, before and after the data flow.
struct Proc {
    procedure: m::Procedure,
    /// calls with the step they are in and their arguments, until followed
    calls: Vec<PendingCall>,
    /// references bound through calls, e.g. `lr = get_ref( )`
    bindings: Vec<Binding>,
    summary: Option<Summary>,
    /// being analyzed: a call back to it is recursion
    running: bool,
    /// the procedures its calls were followed into
    followed: Vec<Target>,
    /// those of them whose effects it does not have: recursion, cancelled
    unfinished: Vec<Target>,
}

/// A procedure: its object and its place there.
type Target = (usize, usize);

/// What a call may run.
#[derive(Default)]
struct Callees {
    found: Vec<Target>,
    /// class and name of what was not found, and why
    open: Vec<(Option<String>, String, m::Unresolved)>,
}

impl Callees {
    fn open(&mut self, c: &m::Call, reason: m::Unresolved) {
        self.open.push((c.class.clone(), c.name.clone(), reason));
    }
}

struct ObjectLogic {
    reference: Option<SourceRef>,
    symbols: Arc<m::FileSymbols>,
    procs: Vec<Proc>,
    /// hops from the root object
    depth: u32,
}

struct Engine<'w> {
    workspace: Option<&'w Workspace>,
    max_depth: u32,
    objects: Vec<ObjectLogic>,
    loaded: HashMap<SourceRef, Option<usize>>,
    missing: BTreeSet<String>,
    /// procedures of the root object left out because the analysis was
    /// cancelled
    not_analyzed: usize,
}

/// Whose attributes a called method works on.
enum Receiver {
    /// the caller's own object or class
    Own,
    /// a static method of another class, lower case
    Class(String),
    /// a method of another object, the reference as written in lower case
    Object(String),
    /// e.g. a new object or a method chain
    Unknown,
}

impl<'w> Engine<'w> {
    fn new(workspace: Option<&'w Workspace>, max_depth: u32) -> Self {
        Engine {
            workspace,
            max_depth,
            objects: Vec::new(),
            loaded: HashMap::new(),
            missing: BTreeSet::new(),
            not_analyzed: 0,
        }
    }

    fn cancelled(&self) -> bool {
        self.workspace.is_some_and(Workspace::cancelled)
    }

    /// The procedures of an object, analyzed; once cancelled, those not
    /// analyzed yet are left out and counted.
    fn finish(&mut self, o: usize) -> Vec<m::Procedure> {
        for k in 0..self.objects[o].procs.len() {
            if self.cancelled() {
                break;
            }
            self.summary(o, k);
        }
        self.mark_incomplete(o);
        self.mark_constants(o);
        let procs = std::mem::take(&mut self.objects[o].procs);
        let total = procs.len();
        let out: Vec<m::Procedure> = procs
            .into_iter()
            .filter(|p| p.summary.is_some())
            .map(|p| p.procedure)
            .collect();
        self.not_analyzed += total - out.len();
        out
    }

    /// Notes in the procedures of an object which inputs of their effects are
    /// constants.
    fn mark_constants(&mut self, o: usize) {
        let ws = self.workspace;
        let object = &mut self.objects[o];
        for p in &mut object.procs {
            let p = &mut p.procedure;
            let inputs: BTreeSet<&String> = p.effects.iter().flat_map(|e| &e.inputs).collect();
            if inputs.is_empty() {
                continue;
            }
            let types = crate::types::Types::of_block(&object.symbols, &p.block)
                .with_classes(ws.map(|w| w as &dyn crate::types::Repository));
            p.constants = inputs
                .into_iter()
                .filter(|i| types.is_constant(i))
                .cloned()
                .collect();
        }
    }

    /// Notes in the procedures of an object which procedures they call have
    /// incomplete effects.
    fn mark_incomplete(&mut self, o: usize) {
        let mut callers: HashMap<Target, Vec<Target>> = HashMap::new();
        let mut open: Vec<Target> = Vec::new();
        // a procedure, and the one called back it has no effects of
        let mut cut: Vec<(Target, Target)> = Vec::new();
        for (i, object) in self.objects.iter().enumerate() {
            for (k, p) in object.procs.iter().enumerate() {
                for t in &p.followed {
                    callers.entry(*t).or_default().push((i, k));
                }
                if !p.procedure.not_followed.is_empty() {
                    open.push((i, k));
                }
                cut.extend(p.unfinished.iter().map(|t| ((i, k), *t)));
            }
        }
        let mut incomplete: BTreeSet<(Target, Target)> = BTreeSet::new();
        // `whole` has the effects its callees miss: its own
        let mut spread = |from: Vec<Target>, whole: Option<Target>| {
            let mut seen: HashSet<Target> = from.iter().copied().collect();
            let mut queue = from;
            while let Some(t) = queue.pop() {
                for c in callers.get(&t).into_iter().flatten() {
                    if Some(*c) == whole {
                        continue;
                    }
                    incomplete.insert((*c, t));
                    if seen.insert(*c) {
                        queue.push(*c);
                    }
                }
            }
        };
        spread(open, None);
        for (from, back) in &cut {
            spread(vec![*from], Some(*back));
        }
        incomplete.extend(cut);
        for (caller, t) in incomplete {
            if caller.0 == o && caller != t {
                let block = self.objects[t.0].procs[t.1].procedure.block.clone();
                let through = &mut self.objects[o].procs[caller.1].procedure.incomplete_through;
                if !through.contains(&block) {
                    through.push(block);
                }
            }
        }
    }

    /// An object loaded through the workspace, `depth` hops from the root.
    fn load(&mut self, r: &SourceRef, depth: u32) -> Option<usize> {
        let r = r.object();
        if let Some(o) = self.loaded.get(&r) {
            return *o;
        }
        let ws = self.workspace?;
        if depth > self.max_depth {
            return None;
        }
        let Some(object) = ws.object(&r) else {
            // not followed, beyond the limit or cancelled: in `skipped`;
            // failed: in `errors`
            if ws.skip_reason(&r).is_none() && !ws.failed(&r) {
                self.missing.insert(r.to_string());
            }
            self.loaded.insert(r, None);
            return None;
        };
        self.missing
            .extend(object.missing_includes.iter().map(|i| i.to_string()));
        let (symbols, procs, not_built) = build_object(ws, &object);
        if depth == 0 {
            self.not_analyzed += not_built;
        }
        self.objects.push(ObjectLogic {
            reference: Some(r.clone()),
            symbols,
            procs,
            depth,
        });
        let o = self.objects.len() - 1;
        self.loaded.insert(r, Some(o));
        Some(o)
    }

    /// Why an object `depth` hops from the root was not loaded.
    fn not_loaded(&self, r: &SourceRef, depth: u32) -> m::Unresolved {
        match self.workspace {
            Some(ws) if depth <= self.max_depth => match ws.skip_reason(r) {
                Some(why) => why,
                None if ws.failed(&r.object()) => m::Unresolved::LookupFailed,
                None => m::Unresolved::Missing,
            },
            _ => m::Unresolved::Depth,
        }
    }

    /// Why something that should be in a loaded object is not there; a
    /// single source may be a part of its object.
    fn absent(&self) -> m::Unresolved {
        match self.workspace {
            Some(_) => m::Unresolved::Missing,
            None => m::Unresolved::Depth,
        }
    }

    /// Why a class or one of its superclasses is not at hand; none when all
    /// of them are.
    fn hierarchy_gap(&mut self, o: usize, class: &str, depth: u32) -> Option<m::Unresolved> {
        let mut class = class.to_string();
        for level in 0..10 {
            if class.eq_ignore_ascii_case("object") {
                return None;
            }
            let Some(holder) = self.holder(o, &class, depth) else {
                let Some(ws) = self.workspace else {
                    return Some(m::Unresolved::Depth);
                };
                let why = match ws.type_object(&class) {
                    Some(object) => self.not_loaded(&object.reference, depth),
                    None => {
                        let refs = [SourceRef::class(&class), SourceRef::interface(&class)];
                        match refs.iter().find_map(|r| ws.skip_reason(r)) {
                            Some(why) => why,
                            None if refs.iter().any(|r| ws.failed(r)) => {
                                m::Unresolved::LookupFailed
                            }
                            None => m::Unresolved::Missing,
                        }
                    }
                };
                return Some(match why {
                    m::Unresolved::Missing if level > 0 => m::Unresolved::HierarchyIncomplete,
                    _ => why,
                });
            };
            class = type_info(&self.objects[holder].symbols, &class)?
                .superclass?
                .to_string();
        }
        None
    }

    fn find(&self, o: usize, kind: &str, class: Option<&str>, name: &str) -> Option<usize> {
        self.objects[o].procs.iter().position(|p| {
            let b = &p.procedure.block;
            b.kind == kind
                && b.name.eq_ignore_ascii_case(name)
                && class.is_none_or(|c| {
                    b.class
                        .as_deref()
                        .is_some_and(|x| x.eq_ignore_ascii_case(c))
                })
        })
    }

    /// Whether `program` is the object `o` itself.
    fn is_program(&self, o: usize, program: &str) -> bool {
        let object = &self.objects[o];
        object
            .reference
            .as_ref()
            .is_some_and(|r| r.name.eq_ignore_ascii_case(program))
            || object
                .symbols
                .program
                .as_ref()
                .is_some_and(|p| p.name.eq_ignore_ascii_case(program))
    }

    /// The object defining a class or interface: `o` itself or a loaded one.
    fn holder(&mut self, o: usize, class: &str, depth: u32) -> Option<usize> {
        if type_info(&self.objects[o].symbols, class).is_some() {
            return Some(o);
        }
        let r = self.workspace?.type_object(class)?.reference.clone();
        self.load(&r, depth)
    }

    /// A method of a class or of its superclasses, aliases resolved.
    fn method_in(
        &mut self,
        o: usize,
        class: &str,
        name: &str,
        depth: u32,
    ) -> Option<(usize, usize)> {
        let mut class = class.to_string();
        for _ in 0..10 {
            let holder = self.holder(o, &class, depth)?;
            if let Some(k) = self.find(holder, "method", Some(&class), name) {
                return Some((holder, k));
            }
            let info = type_info(&self.objects[holder].symbols, &class)?;
            let alias = info
                .aliases
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(name))
                .map(|a| a.component.clone());
            let superclass = info.superclass.map(str::to_string);
            if let Some(k) = alias.and_then(|a| self.find(holder, "method", Some(&class), &a)) {
                return Some((holder, k));
            }
            class = superclass?;
        }
        None
    }

    /// Classes implementing an interface, also through one that includes it:
    /// in the object `o` and, through the workspace, in the sources.
    fn implementations(&self, o: usize, interface: &str) -> Vec<String> {
        let symbols = &self.objects[o].symbols;
        let mut out: Vec<String> = symbols
            .classes
            .iter()
            .filter(|c| {
                let named: Vec<&str> = c.interfaces.iter().map(|i| i.name.as_str()).collect();
                // interfaces of other objects: the workspace lists their
                // classes
                includes_interface(symbols, &named, interface, &|_| Vec::new())
            })
            .map(|c| c.name.clone())
            .collect();
        if let Some(ws) = self.workspace {
            for c in ws.implementations(interface) {
                if !out.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                    out.push(c);
                }
            }
        }
        out
    }

    /// Classes inheriting directly from a class: in the object `o` and,
    /// through the workspace, in the sources.
    fn subclasses(&self, o: usize, class: &str) -> Vec<String> {
        let mut out: Vec<String> = self.objects[o]
            .symbols
            .classes
            .iter()
            .filter(|c| {
                c.superclass
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(class))
            })
            .map(|c| c.name.clone())
            .collect();
        if let Some(ws) = self.workspace {
            for c in ws.subclasses(class) {
                if !out.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                    out.push(c);
                }
            }
        }
        out
    }

    /// Redefinitions of a method in the subclasses of a class, at any
    /// depth; `None` when there are too many to tell which one runs.
    fn redefinitions(
        &mut self,
        o: usize,
        class: &str,
        name: &str,
        depth: u32,
    ) -> Option<Vec<Target>> {
        let mut out = Vec::new();
        let mut queue = vec![class.to_string()];
        let mut seen: Vec<String> = Vec::new();
        while let Some(cls) = queue.pop() {
            for sub in self.subclasses(o, &cls) {
                if seen.iter().any(|x| x.eq_ignore_ascii_case(&sub)) {
                    continue;
                }
                if seen.len() >= MAX_SUBCLASSES {
                    return None;
                }
                seen.push(sub.clone());
                if let Some(h) = self.holder(o, &sub, depth) {
                    let redefines = type_info(&self.objects[h].symbols, &sub).is_some_and(|i| {
                        i.methods
                            .iter()
                            .any(|m| m.is_redefinition && m.name.eq_ignore_ascii_case(name))
                    });
                    if redefines {
                        if let Some(k) = self.find(h, "method", Some(&sub), name) {
                            out.push((h, k));
                        }
                    }
                }
                queue.push(sub);
            }
        }
        (out.len() <= MAX_IMPLEMENTATIONS).then_some(out)
    }

    /// Adds a method of a class and, when `dispatched`, its redefinitions in
    /// subclasses: those of an abstract method are all there is to run.
    /// False when the class is at hand and nothing implements the method.
    fn add_method(
        &mut self,
        out: &mut Callees,
        o: usize,
        class: &str,
        name: &str,
        depth: u32,
        dispatched: bool,
    ) -> bool {
        let found = self.method_in(o, class, name, depth);
        out.found.extend(found);
        if found.is_none() {
            if let Some(why) = self.hierarchy_gap(o, class, depth) {
                out.open
                    .push((Some(class.to_string()), name.to_string(), why));
                return true;
            }
        }
        if !dispatched {
            return found.is_some();
        }
        match self.redefinitions(o, class, name, depth) {
            Some(more) => {
                let any = !more.is_empty();
                out.found.extend(more);
                found.is_some() || any
            }
            None => {
                out.open.push((
                    Some(class.to_string()),
                    name.to_string(),
                    m::Unresolved::TooMany,
                ));
                true
            }
        }
    }

    /// The procedures a call may run: one, or for a method of an interface
    /// its implementations; for an instance method also its redefinitions in
    /// subclasses. What is not in the sources followed is `open`.
    fn callees(&mut self, o: usize, c: &m::Call) -> Callees {
        let mut out = Callees::default();
        if c.dynamic {
            out.open(c, m::Unresolved::Dynamic);
            return out;
        }
        let depth = self.objects[o].depth + 1;
        match c.kind {
            m::CallKind::Form => {
                let target = match c.program.as_deref() {
                    Some(p) if !self.is_program(o, p) => {
                        let r = SourceRef::program(p);
                        let t = self.load(&r, depth);
                        t.ok_or_else(|| self.not_loaded(&r, depth))
                    }
                    _ => Ok(o),
                };
                match target.map(|t| (t, self.find(t, "form", None, &c.name))) {
                    Ok((t, Some(k))) => out.found.push((t, k)),
                    Ok((_, None)) => out.open(c, self.absent()),
                    Err(why) => out.open(c, why),
                }
            }
            m::CallKind::Submit => {
                let r = SourceRef::program(&c.name);
                match self.load(&r, depth) {
                    Some(t) => out.found.extend(
                        self.objects[t]
                            .procs
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| {
                                matches!(p.procedure.block.kind.as_str(), "event" | "program")
                            })
                            .map(|(k, _)| (t, k)),
                    ),
                    None => out.open(c, self.not_loaded(&r, depth)),
                }
            }
            // lock modules are generated; what they do is in the lock store
            m::CallKind::Function if crate::stores::lock_module(&c.name).is_some() => {}
            m::CallKind::Function => {
                if let Some(k) = self.find(o, "function_module", None, &c.name) {
                    out.found.push((o, k));
                    return out;
                }
                let r = SourceRef::function_module(&c.name);
                match self.load(&r, depth) {
                    Some(t) => match self.find(t, "function_module", None, &c.name) {
                        Some(k) => out.found.push((t, k)),
                        None => out.open(c, self.absent()),
                    },
                    None => out.open(c, self.not_loaded(&r, depth)),
                }
            }
            m::CallKind::Method | m::CallKind::Constructor => self.methods(o, c, depth, &mut out),
            m::CallKind::Transaction | m::CallKind::Transformation | m::CallKind::Screen => {
                out.open(c, m::Unresolved::NotLoaded)
            }
            // an include is a part of the source; dialog modules are called
            // from the flow logic, outside of the procedures
            m::CallKind::Include | m::CallKind::Module => {}
        }
        out
    }

    /// The methods a method call or the creation of an object may run.
    fn methods(&mut self, o: usize, c: &m::Call, depth: u32, out: &mut Callees) {
        let Some(class) = c.class.clone() else {
            return out.open(c, m::Unresolved::UnknownType);
        };
        let name = if c.kind == m::CallKind::Constructor {
            "constructor"
        } else {
            c.name.as_str()
        };
        // a method of an interface: any implementation may run
        let interface = self.holder(o, &class, depth).and_then(|holder| {
            self.objects[holder]
                .symbols
                .interfaces
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(&class))
        });
        let Some(interface) = interface else {
            // the object may be of a subclass redefining the method, unless
            // the call names the implementation: super->m( ), static
            // methods, constructors
            let dispatched = c.kind == m::CallKind::Method
                && !c.is_static
                && !c
                    .receiver
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case("super"));
            // a constructor that is not written does nothing
            let implicit = name.eq_ignore_ascii_case("constructor");
            if !self.add_method(out, o, &class, name, depth, dispatched) && !implicit {
                out.open(c, self.absent());
            }
            return;
        };
        // a method of an interface it includes is named with that one,
        // `lo->zif_inner~run( )`, or by an alias
        let method = match interface
            .aliases
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
        {
            Some(a) => a.component.clone(),
            None if name.contains('~') => name.to_string(),
            None => format!("{class}~{name}"),
        };
        // CALL BADI runs the active implementations of the BAdI
        let classes = match (&c.badi, self.workspace) {
            (Some(badi), Some(ws)) => ws
                .badi(badi)
                .map(|b| crate::workspace::badi_classes(&b))
                .unwrap_or_default(),
            _ => self.implementations(o, &class),
        };
        if classes.len() > MAX_IMPLEMENTATIONS {
            return out.open(c, m::Unresolved::TooMany);
        }
        // a BAdI without active implementations runs nothing
        if classes.is_empty() && c.badi.is_none() {
            return out.open(c, self.absent());
        }
        for cls in &classes {
            // nothing to run: the method is optional, or abstract without a
            // subclass
            self.add_method(out, o, cls, &method, depth, true);
        }
        out.found.dedup();
    }

    /// Analyzes a procedure after the procedures it calls.
    fn summary(&mut self, o: usize, k: usize) -> Summary {
        let p = &mut self.objects[o].procs[k];
        if let Some(s) = &p.summary {
            return s.clone();
        }
        if p.running {
            return Summary::default();
        }
        // cancelled: left without a summary, so not in the result
        if self.workspace.is_some_and(Workspace::cancelled) {
            return Summary::default();
        }
        let p = &mut self.objects[o].procs[k];
        p.running = true;
        let calls = std::mem::take(&mut p.calls);
        for c in &calls {
            let callees = self.callees(o, &c.call);
            let p = &mut self.objects[o].procs[k].procedure;
            for (class, name, reason) in callees.open {
                add_not_followed(&mut p.not_followed, c, class, name, reason);
            }
            for (o2, k2) in callees.found {
                if (o2, k2) == (o, k) {
                    continue;
                }
                self.apply(o, k, c, o2, k2);
                let done = self.objects[o2].procs[k2].summary.is_some();
                let p = &mut self.objects[o].procs[k];
                p.followed.push((o2, k2));
                if !done {
                    p.unfinished.push((o2, k2));
                }
            }
        }
        let p = &mut self.objects[o].procs[k];
        let parameters: HashSet<String> = p
            .procedure
            .parameters
            .iter()
            .map(|x| x.name.clone())
            .collect();
        let bound = aliases(
            &mut p.procedure.body,
            &p.procedure.flow,
            &p.bindings,
            &parameters,
        );
        data_flow(&mut p.procedure.body, &p.procedure.flow);
        guard_subrc(&mut p.procedure.body);
        p.procedure.effects = effects(&p.procedure.body);
        let s = summarize(&p.procedure, &bound);
        p.summary = Some(s.clone());
        p.running = false;
        s
    }

    /// A program run by SUBMIT: its own data ends with it, the tables it
    /// reads and writes are what the caller sees. What written rows depend
    /// on in its selection parameters comes from the values passed with
    /// `WITH`.
    fn apply_submit(&mut self, o: usize, k: usize, pending: &PendingCall, o2: usize, k2: usize) {
        let s = self.summary(o2, k2);
        let via = m::BlockRef {
            kind: "program".to_string(),
            name: pending.call.name.clone(),
            class: None,
        };
        let caller = &mut self.objects[o].procs[k].procedure;
        let Some(st) = find_step_mut(&mut caller.body, pending.step) else {
            return;
        };
        let passed = submit_parameters(&pending.call.text);
        let own_reads: Vec<String> = st
            .reads
            .iter()
            .filter(|r| r.via.is_none())
            .map(|r| r.name.clone())
            .collect();
        // the caller's data passed to a selection parameter of the program
        let values = |parameter: &str| -> Vec<String> {
            passed
                .iter()
                .filter(|(p, _)| p.is_empty() || p.eq_ignore_ascii_case(parameter))
                .flat_map(|(_, operands)| operands.iter())
                .filter(|o| own_reads.contains(o))
                .cloned()
                .collect()
        };
        for (t, deps) in &s.tables {
            let depends = deps.as_ref().map(|d| {
                let mut reads: Vec<String> = Vec::new();
                for (name, scope) in &d.reads {
                    if *scope != m::DataScope::Global {
                        continue;
                    }
                    for v in values(name) {
                        if !reads.contains(&v) {
                            reads.push(v);
                        }
                    }
                }
                m::Dependency {
                    reads,
                    arguments: false,
                    tables: d.tables.clone(),
                }
            });
            let t = m::TableAccess {
                via: Some(via.clone()),
                depends,
                ..t.clone()
            };
            if !st.tables.contains(&t) {
                st.tables.push(t);
            }
        }
    }

    /// Adds what the procedure `k2` of object `o2` reads and writes to the
    /// step of a call to it, and what the data passed to its parameters
    /// gets.
    fn apply(&mut self, o: usize, k: usize, pending: &PendingCall, o2: usize, k2: usize) {
        if pending.call.kind == m::CallKind::Submit {
            return self.apply_submit(o, k, pending, o2, k2);
        }
        let (step, call, args) = (pending.step, &pending.call, pending.args.as_ref());
        let s = self.summary(o2, k2);
        let via = self.objects[o2].procs[k2].procedure.block.clone();
        let other = (o2 != o)
            .then(|| self.objects[o2].reference.as_ref())
            .flatten()
            .map(|r| r.name.to_ascii_lowercase());
        let Proc {
            procedure: caller,
            bindings,
            ..
        } = &mut self.objects[o].procs[k];
        let receiver = receiver(call, caller.block.class.as_deref(), o2 != o);
        let Some(st) = find_step_mut(&mut caller.body, step) else {
            return;
        };
        let at = m::Position {
            row: call.span.start.row,
            col: call.span.start.col,
        };
        let map =
            |name: &str, scope: m::DataScope| map_name(name, scope, &receiver, other.as_deref());
        let bound: Vec<(String, &Actual)> = args.map(|a| a.bind(&s.parameters)).unwrap_or_default();
        // the caller's own reads: arguments and receiver
        let own_reads: Vec<(String, At)> = st
            .reads
            .iter()
            .filter(|r| r.via.is_none())
            .map(|r| (r.name.clone(), position_of(r)))
            .collect();
        let reads_for = |formals: &[String]| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for (name, p) in &own_reads {
                let passed = bound
                    .iter()
                    .any(|(f, a)| formals.contains(f) && a.contains(*p));
                let receiving = args.is_some_and(|a| a.in_receiver(*p));
                let deciding = pending.deciding.contains(name);
                if (passed || receiving || deciding) && !out.contains(name) {
                    out.push(name.clone());
                }
            }
            out
        };
        let dependency = |d: &Deps| {
            let mut reads: Vec<String> = d.reads.iter().filter_map(|(n, sc)| map(n, *sc)).collect();
            for n in reads_for(&d.formals) {
                if !reads.contains(&n) {
                    reads.push(n);
                }
            }
            m::Dependency {
                reads,
                arguments: args.is_none() && !d.formals.is_empty(),
                tables: d.tables.clone(),
            }
        };
        let access = |name: String, scope, access, depends| m::DataAccess {
            path: name.clone(),
            name,
            access,
            scope,
            whole: false,
            declared: false,
            implicit: false,
            data_type: None,
            sources: Vec::new(),
            from_entry: false,
            via: Some(via.clone()),
            through: None,
            depends,
            position: at,
        };
        for (name, scope) in &s.reads {
            if let Some(name) = map(name, *scope) {
                if !st
                    .reads
                    .iter()
                    .any(|a| a.name == name && a.via.as_ref() == Some(&via))
                {
                    st.reads
                        .push(access(name, *scope, m::AccessKind::Read, None));
                }
            }
        }
        for (name, scope, deps) in &s.writes {
            if let Some(name) = map(name, *scope) {
                if !st
                    .writes
                    .iter()
                    .any(|a| a.name == name && a.via.as_ref() == Some(&via))
                {
                    let d = Some(dependency(deps));
                    st.writes
                        .push(access(name, *scope, m::AccessKind::Write, d));
                }
            }
        }
        for (t, deps) in &s.tables {
            let t = m::TableAccess {
                via: Some(via.clone()),
                depends: deps.as_ref().map(dependency),
                ..t.clone()
            };
            if !st.tables.contains(&t) {
                st.tables.push(t);
            }
        }

        // the data passed to the parameters it writes
        let Some(args) = args else { return };
        let returning = s
            .parameters
            .iter()
            .find(|p| p.direction == m::Direction::Returning)
            .map(|p| p.name.as_str());
        let mut added = Vec::new();
        for pw in &s.params {
            let mut dep = dependency(&pw.deps);
            let actuals: Vec<&Actual> = bound
                .iter()
                .filter(|(f, _)| *f == pw.formal)
                .map(|(_, a)| *a)
                .collect();
            // `x = m( )`: the result goes to what the statement writes
            // outside of the call, and the other operands count too
            let receiving = returning == Some(pw.formal.as_str()) && actuals.is_empty();
            if receiving {
                for (name, p) in &own_reads {
                    if !args.in_range(*p) && !dep.reads.contains(name) {
                        dep.reads.push(name.clone());
                    }
                }
            }
            let mut written = false;
            for w in st.writes.iter_mut().filter(|w| w.via.is_none()) {
                let p = position_of(w);
                let target =
                    actuals.iter().any(|a| a.contains(p)) || (receiving && !args.in_range(p));
                if !target {
                    continue;
                }
                written = true;
                w.depends = Some(match w.depends.take() {
                    Some(old) => merge(old, &dep),
                    None => dep.clone(),
                });
                for (t, sc) in &pw.refs {
                    if let Some(t) = map(t, *sc) {
                        bindings.push((step, w.name.clone(), t, *sc));
                    }
                }
            }
            if written {
                continue;
            }
            // passed by reference without being written by the statement:
            // a reference written through, a FORM parameter
            let direction = s
                .parameters
                .iter()
                .find(|p| p.name == pw.formal)
                .map(|p| p.direction);
            let by_reference = matches!(
                direction,
                Some(m::Direction::Using | m::Direction::Changing | m::Direction::Tables)
            );
            if pw.through.is_empty() && !by_reference {
                continue;
            }
            for a in &actuals {
                let first = st
                    .reads
                    .iter()
                    .filter(|r| r.via.is_none() && a.contains(position_of(r)))
                    .min_by(by_position);
                let Some(r) = first else { continue };
                // what is written: the data passed, or behind the reference
                let mut targets: Vec<(String, String, m::DataScope)> = Vec::new();
                if pw.through.is_empty() {
                    targets.push((r.name.clone(), r.path.clone(), r.scope));
                }
                for suffix in &pw.through {
                    let path = format!("{}{suffix}", r.name);
                    match suffix.strip_prefix("->").filter(|x| !x.starts_with('*')) {
                        // an attribute of the object passed
                        Some(attr) => {
                            let attr = attr.split('-').next().unwrap_or(attr);
                            targets.push((
                                format!("{}->{attr}", r.name),
                                path,
                                m::DataScope::Attribute,
                            ));
                        }
                        None => targets.push((r.name.clone(), path, r.scope)),
                    }
                }
                for (name, path, scope) in targets {
                    added.push(m::DataAccess {
                        name,
                        path,
                        access: m::AccessKind::Change,
                        scope,
                        whole: false,
                        declared: false,
                        implicit: false,
                        data_type: None,
                        sources: Vec::new(),
                        from_entry: false,
                        via: Some(via.clone()),
                        through: None,
                        depends: Some(dep.clone()),
                        position: r.position,
                    });
                }
            }
        }
        st.writes.extend(added);
    }
}

/// Adds a call not followed, together with the other calls of its target.
fn add_not_followed(
    list: &mut Vec<m::UnfollowedCall>,
    pending: &PendingCall,
    class: Option<String>,
    name: String,
    reason: m::Unresolved,
) {
    let c = &pending.call;
    let new = m::UnfollowedCall {
        kind: c.kind,
        name,
        receiver: c.receiver.clone().filter(|_| class.is_none()),
        class,
        program: c.program.clone(),
        is_static: c.is_static,
        reason,
        statements: vec![pending.step],
    };
    let same = list.iter_mut().find(|x| {
        let names = |x: &m::UnfollowedCall| {
            [
                Some(&x.name),
                x.class.as_ref(),
                x.program.as_ref(),
                x.receiver.as_ref(),
            ]
            .map(|n| n.map(|n| n.to_ascii_lowercase()))
        };
        x.kind == new.kind && x.reason == new.reason && names(x) == names(&new)
    });
    match same {
        Some(x) if x.statements.contains(&pending.step) => {}
        Some(x) => x.statements.push(pending.step),
        None => list.push(new),
    }
}

fn position_of(a: &m::DataAccess) -> At {
    (a.position.row, a.position.col)
}

fn merge(mut a: m::Dependency, b: &m::Dependency) -> m::Dependency {
    for r in &b.reads {
        if !a.reads.contains(r) {
            a.reads.push(r.clone());
        }
    }
    for t in &b.tables {
        if !a.tables.contains(t) {
            a.tables.push(t.clone());
        }
    }
    a.arguments |= b.arguments;
    a
}

fn receiver(c: &m::Call, caller_class: Option<&str>, other_object: bool) -> Receiver {
    if !matches!(c.kind, m::CallKind::Method | m::CallKind::Constructor) {
        // forms and function modules of another program have no access to
        // the attributes of the caller
        return if other_object {
            Receiver::Unknown
        } else {
            Receiver::Own
        };
    }
    let r = c.receiver.as_deref().map(|r| r.trim().to_ascii_lowercase());
    match r.as_deref() {
        None if c.kind == m::CallKind::Constructor => Receiver::Unknown,
        None | Some("me") | Some("super") => Receiver::Own,
        Some(r) if c.is_static => {
            if caller_class.is_some_and(|k| k.eq_ignore_ascii_case(r)) {
                Receiver::Own
            } else {
                Receiver::Class(r.to_string())
            }
        }
        Some(r) => {
            let r = r.strip_prefix("me->").unwrap_or(r);
            let simple = !r.is_empty()
                && r.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "_-/<>=~".contains(ch));
            if simple {
                Receiver::Object(r.to_string())
            } else {
                Receiver::Unknown
            }
        }
    }
}

/// The name in the caller of data a called procedure accesses.
fn map_name(
    name: &str,
    scope: m::DataScope,
    receiver: &Receiver,
    other_object: Option<&str>,
) -> Option<String> {
    match scope {
        m::DataScope::Global => Some(match other_object {
            Some(object) if !name.starts_with('(') => format!("({object}){name}"),
            _ => name.to_string(),
        }),
        m::DataScope::Other => Some(name.to_string()),
        m::DataScope::Attribute if name.contains("=>") => Some(name.to_string()),
        m::DataScope::Attribute => match receiver {
            Receiver::Own => Some(name.to_string()),
            Receiver::Class(c) => Some(format!("{c}=>{name}")),
            Receiver::Object(r) => Some(format!("{r}->{name}")),
            Receiver::Unknown => None,
        },
        _ => None,
    }
}

/// What callers see of a procedure: data outside of it that it reads from
/// before the call or writes, with what the written values depend on, the
/// parameters it writes, and the database tables it accesses.
/// The selection parameters a SUBMIT fills and the operands of the values,
/// lower case: `WITH p_id = lv_id` gives (`p_id`, [`lv_id`]); `WITH
/// SELECTION-TABLE lt_sel` fills any parameter, the name is empty then.
fn submit_parameters(text: &str) -> Vec<(String, Vec<String>)> {
    const ENDS: &[&str] = &[
        "WITH",
        "AND",
        "VIA",
        "USING",
        "TO",
        "EXPORTING",
        "LINE-SIZE",
        "LINE-COUNT",
        "KEEP",
        "USER",
        "SPOOL",
        "IMMEDIATELY",
        "WITHOUT",
        "LIST",
        "NEW",
        "DATASET",
    ];
    let words: Vec<String> = text
        .replace(['.', ',', '(', ')'], " ")
        .split_whitespace()
        .map(|w| w.trim_start_matches('@').to_ascii_lowercase())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        if !words[i].eq_ignore_ascii_case("with") {
            i += 1;
            continue;
        }
        let Some(first) = words.get(i + 1) else { break };
        let (name, mut j) = match first.as_str() {
            "selection-table" | "free" => (String::new(), i + 2),
            _ => (first.clone(), i + 2),
        };
        let mut operands = Vec::new();
        while j < words.len() {
            let w = &words[j];
            // BETWEEN a AND b: the AND belongs to the clause
            let between = w == "and" && words[..j].iter().rev().take(3).any(|x| x == "between");
            if ENDS.iter().any(|e| e.eq_ignore_ascii_case(w)) && !between {
                break;
            }
            operands.push(w.clone());
            j += 1;
        }
        out.push((name, operands));
        i = j;
    }
    out
}

fn summarize(p: &m::Procedure, bound: &Aliases) -> Summary {
    let own: HashSet<&str> = p
        .locals
        .iter()
        .map(String::as_str)
        .chain(p.parameters.iter().map(|x| x.name.as_str()))
        .collect();
    let visible = |name: &str, scope: m::DataScope| match scope {
        m::DataScope::Global => true,
        m::DataScope::Other => name.contains("=>"),
        // `lo->x` or `ls-ref->x` with a local or parameter `lo`, `ls` means
        // nothing to callers
        m::DataScope::Attribute => {
            let root = name.split(['-', '=', '~']).next().unwrap_or_default();
            name.contains("=>") || !own.contains(root)
        }
        _ => false,
    };
    let own_parameters: HashSet<&str> = p.parameters.iter().map(|x| x.name.as_str()).collect();
    let mut s = Summary {
        parameters: p.parameters.clone(),
        ..Summary::default()
    };
    let mut scopes: HashMap<&str, m::DataScope> = HashMap::new();
    // paths written behind reference parameters: `->*`, `->mv_x`
    let mut through: HashMap<String, Vec<String>> = HashMap::new();
    walk(&p.body, &mut |st| {
        for r in &st.reads {
            scopes.entry(r.name.as_str()).or_insert(r.scope);
            if r.from_entry
                && visible(&r.name, r.scope)
                && !s.reads.iter().any(|(n, _)| *n == r.name)
            {
                s.reads.push((r.name.clone(), r.scope));
            }
        }
        for w in &st.writes {
            let Some(root) = w.through.as_deref().filter(|r| own_parameters.contains(r)) else {
                continue;
            };
            let suffix = if w.name == root {
                let path = w.path.to_ascii_lowercase();
                path.strip_prefix(root).unwrap_or("->*").to_string()
            } else {
                match w.name.strip_prefix(root) {
                    Some(rest) => rest.to_string(),
                    None => continue,
                }
            };
            let paths = through.entry(root.to_string()).or_default();
            if !paths.contains(&suffix) {
                paths.push(suffix);
            }
        }
        for t in &st.tables {
            if t.access == m::AccessKind::Read {
                let t = m::TableAccess {
                    via: None,
                    depends: None,
                    ..t.clone()
                };
                if !s.tables.iter().any(|(x, _)| *x == t) {
                    s.tables.push((t, None));
                }
            }
        }
    });
    // the effects tell what the written values depend on
    for e in &p.effects {
        let mut deps = Deps {
            tables: e.tables.clone(),
            ..Deps::default()
        };
        for i in &e.inputs {
            match scopes.get(i.as_str()).copied() {
                Some(m::DataScope::Parameter) => deps.formals.push(i.clone()),
                Some(scope) if visible(i, scope) => deps.reads.push((i.clone(), scope)),
                _ => {}
            }
        }
        match e.scope {
            m::DataScope::Database | m::DataScope::External => {
                let mut operations: Vec<(m::DbOperation, Option<m::Store>)> = Vec::new();
                walk(&p.body, &mut |st| {
                    for t in &st.tables {
                        if t.name == e.name
                            && t.access == m::AccessKind::Write
                            && !operations.contains(&(t.operation, t.store))
                        {
                            operations.push((t.operation, t.store));
                        }
                    }
                });
                for (operation, store) in operations {
                    let t = m::TableAccess {
                        name: e.name.clone(),
                        access: m::AccessKind::Write,
                        operation,
                        store,
                        via: None,
                        depends: None,
                    };
                    s.tables.push((t, Some(deps.clone())));
                }
            }
            _ if e
                .name
                .split_once("->")
                .is_some_and(|(r, _)| own_parameters.contains(r)) =>
            {
                let formal = e.name.split("->").next().unwrap_or_default();
                add_param(&mut s.params, formal, deps, &through, Vec::new());
            }
            m::DataScope::Parameter => {
                let refs = bound
                    .get(&e.name)
                    .map(|(_, targets)| {
                        targets
                            .iter()
                            .filter(|(t, sc)| visible(t, *sc))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                add_param(&mut s.params, &e.name, deps, &through, refs);
            }
            scope if visible(&e.name, scope) => s.writes.push((e.name.clone(), scope, deps)),
            _ => {}
        }
    }
    s
}

/// Adds a written parameter, merged with what is known of it already.
fn add_param(
    params: &mut Vec<ParamWrite>,
    formal: &str,
    deps: Deps,
    through: &HashMap<String, Vec<String>>,
    refs: Vec<(String, m::DataScope)>,
) {
    let paths = through.get(formal).cloned().unwrap_or_default();
    match params.iter_mut().find(|p| p.formal == formal) {
        Some(p) => {
            for r in deps.reads {
                if !p.deps.reads.contains(&r) {
                    p.deps.reads.push(r);
                }
            }
            for f in deps.formals {
                if !p.deps.formals.contains(&f) {
                    p.deps.formals.push(f);
                }
            }
            for t in deps.tables {
                if !p.deps.tables.contains(&t) {
                    p.deps.tables.push(t);
                }
            }
            for r in refs {
                if !p.refs.contains(&r) {
                    p.refs.push(r);
                }
            }
        }
        None => params.push(ParamWrite {
            formal: formal.to_string(),
            deps,
            through: paths,
            refs,
        }),
    }
}

fn find_step_mut(steps: &mut [m::Step], id: u32) -> Option<&mut m::Step> {
    for s in steps {
        if s.id == id {
            return Some(s);
        }
        if let Some(found) = find_step_mut(&mut s.children, id) {
            return Some(found);
        }
    }
    None
}

// ----- building --------------------------------------------------------------

/// Data declared at program level, lower case.
fn globals_of(symbols: &m::FileSymbols) -> HashSet<String> {
    use m::DeclarationKind as D;
    symbols
        .declarations
        .iter()
        .filter(|d| !matches!(d.kind, D::Type | D::Include | D::EnumValue))
        .map(|d| d.name.to_ascii_lowercase())
        .collect()
}

/// The global data of a program: what is declared at program level, in
/// event blocks and dialog modules, inline too, by lower case name.
struct Globals {
    names: HashSet<String>,
    /// the types of those declared inline
    inline: HashMap<String, m::DataType>,
}

impl Globals {
    fn of(
        files: &[&File],
        symbols: &m::FileSymbols,
        attributes: &dyn Fn(&str) -> HashSet<String>,
        classes: Option<&dyn crate::types::Repository>,
    ) -> Self {
        let mut out = Globals {
            names: globals_of(symbols),
            inline: HashMap::new(),
        };
        for file in files {
            let blocks = statement_blocks(file);
            let names = crate::context::inline_globals(file, &blocks);
            if names.is_empty() {
                continue;
            }
            out.names.extend(names.iter().cloned());
            // a block types its own data; only others need the types here
            let mut all = blocks.iter().flatten();
            let first = all.next();
            if files.len() == 1 && all.all(|b| Some(b) == first) {
                continue;
            }
            for (block, statements) in groups(blocks) {
                if crate::context::has_local_data(&block) {
                    continue;
                }
                let found: Vec<(String, m::DataType)> = {
                    let ctx = Ctx::new(file, symbols, &out, attributes, &block, classes);
                    tree(&ctx, &statements);
                    names
                        .iter()
                        .filter_map(|n| Some((n.clone(), ctx.types.declared_inline(n)?)))
                        .collect()
                };
                for (name, ty) in found {
                    out.inline.entry(name).or_insert(ty);
                }
            }
        }
        out
    }
}

/// Consecutive statements of the same processing block.
fn groups(blocks: Vec<Option<m::BlockRef>>) -> Vec<(m::BlockRef, Vec<usize>)> {
    let mut groups: Vec<(m::BlockRef, Vec<usize>)> = Vec::new();
    for (i, b) in blocks.into_iter().enumerate() {
        let Some(b) = b else { continue };
        match groups.last_mut() {
            Some((r, v)) if *r == b => v.push(i),
            _ => groups.push((b, vec![i])),
        }
    }
    groups
}

/// Attributes of a class and its superclasses, lower case; superclasses in
/// other objects are looked up through the workspace.
fn class_attributes(
    symbols: &m::FileSymbols,
    workspace: Option<&Workspace>,
    class: &str,
) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut class = class.to_string();
    for _ in 0..10 {
        let object;
        let holder = if type_info(symbols, &class).is_some() {
            symbols
        } else {
            match workspace.and_then(|w| w.type_object(&class)) {
                Some(o) => {
                    object = o;
                    &object.symbols
                }
                None => break,
            }
        };
        let Some(info) = type_info(holder, &class) else {
            break;
        };
        out.extend(info.attributes.iter().map(|a| a.name.to_ascii_lowercase()));
        match info.superclass {
            Some(s) => class = s.to_string(),
            None => break,
        }
    }
    out
}

/// The procedures of all sources of an object, and how many were not
/// built because the analysis was cancelled.
fn build_object(ws: &Workspace, object: &Object) -> (Arc<m::FileSymbols>, Vec<Proc>, usize) {
    let symbols = Arc::new(object.symbols.clone());
    let calls = ws.object_calls(object);
    let attributes = |class: &str| class_attributes(&symbols, Some(ws), class);
    let files: Vec<&File> = object.units.iter().map(|u| &u.file).collect();
    let globals = Globals::of(&files, &symbols, &attributes, Some(ws));
    let mut procs = Vec::new();
    let mut not_built = 0;
    for u in &object.units {
        let unit = u.reference.to_string();
        let unit_calls = calls
            .iter()
            .filter(|c| c.unit.as_deref() == Some(unit.as_str()))
            .cloned()
            .collect();
        let (built, left) = build_unit(
            &u.file,
            Some(&unit),
            &symbols,
            &globals,
            &attributes,
            unit_calls,
            Some(ws),
            &crate::hr::Tables(Some(ws)),
            &|a| ws.path_entities(a),
            &|| ws.cancelled(),
        );
        procs.extend(built);
        not_built += left;
    }
    (symbols, procs, not_built)
}

/// The procedures of one source with their steps, conditions and control
/// flow, the database tables of the steps and the calls to follow; once
/// `cancelled`, no more procedures are built, and how many were not is the
/// second value.
// the parts of the object the procedures need
#[allow(clippy::too_many_arguments)]
fn build_unit<'a>(
    file: &'a File,
    unit: Option<&str>,
    symbols: &'a m::FileSymbols,
    globals: &'a Globals,
    attributes: &dyn Fn(&str) -> HashSet<String>,
    calls: Vec<m::Call>,
    // classes outside the source, for the types of their members
    classes: Option<&'a dyn crate::types::Repository>,
    infotype_tables: &crate::hr::Tables,
    // the entities a database access reads through associations
    path_entities: &dyn Fn(&m::DbAccess) -> Vec<String>,
    cancelled: &dyn Fn() -> bool,
) -> (Vec<Proc>, usize) {
    let mut not_built = 0;
    let mut procs: Vec<Proc> = groups(statement_blocks(file))
        .into_iter()
        .filter_map(|(block, statements)| {
            if cancelled() {
                // declarations of the program are no procedure
                let declarations = block.kind == "program"
                    && statements
                        .iter()
                        .all(|i| is_declarative(file.statements[*i].kind));
                not_built += usize::from(!declarations);
                return None;
            }
            procedure(
                file,
                symbols,
                globals,
                attributes,
                block,
                &statements,
                classes,
            )
        })
        .map(|mut procedure| {
            procedure.unit = unit.map(str::to_string);
            Proc {
                procedure,
                calls: Vec::new(),
                bindings: Vec::new(),
                summary: None,
                running: false,
                followed: Vec::new(),
                unfinished: Vec::new(),
            }
        })
        .collect();
    let constants = literal_constants(symbols);
    for mut a in db_access_with(file, symbols) {
        let Some((k, id)) = locate(&procs, &a.span.start) else {
            continue;
        };
        resolve_tables(&procs[k].procedure, id, &mut a, &constants);
        if let Some(s) = find_step_mut(&mut procs[k].procedure.body, id) {
            let through_paths = path_entities(&a).into_iter().map(|name| m::TableAccess {
                name,
                access: m::AccessKind::Read,
                operation: a.operation,
                store: None,
                via: None,
                depends: None,
            });
            for t in table_accesses(&a).into_iter().chain(through_paths) {
                if !s.tables.contains(&t) {
                    s.tables.push(t);
                }
            }
        }
    }
    // data kept outside the program: memory, parameters, files, locks;
    // infotype tables of HR
    let infotypes = crate::hr::infotypes(symbols);
    for st in &file.statements {
        let mut found = crate::stores::store_accesses(file, st, &constants);
        found.extend(crate::hr::infotype_accesses(
            file,
            st,
            &constants,
            &infotypes,
            infotype_tables,
        ));
        if found.is_empty() {
            continue;
        }
        let start = file.lexed.tokens[st.tokens[0]].start;
        let at = m::Position {
            row: start.row,
            col: start.col,
        };
        let Some((k, id)) = locate(&procs, &at) else {
            continue;
        };
        if let Some(s) = find_step_mut(&mut procs[k].procedure.body, id) {
            for t in found {
                if !s.tables.contains(&t) {
                    s.tables.push(t);
                }
            }
        }
    }
    // GET node: the logical database fills the node and, at GET PERNR or
    // GET OBJEC, the tables of the infotypes
    for st in &file.statements {
        let Some(node) = crate::hr::get_node(file, st) else {
            continue;
        };
        let at = span_of(file, st).start;
        let Some((k, id)) = locate(&procs, &at) else {
            continue;
        };
        let Some(s) = find_step_mut(&mut procs[k].procedure.body, id) else {
            continue;
        };
        // each with the table it comes from
        let mut filled = vec![(node.clone(), Vec::new())];
        filled.extend(
            crate::hr::filled(&node, &infotypes, infotype_tables)
                .into_iter()
                .map(|(t, db)| (t.table.clone(), vec![db])),
        );
        for (name, tables) in filled {
            let scope = if globals.names.contains(&name) {
                m::DataScope::Global
            } else {
                m::DataScope::Other
            };
            s.writes.push(m::DataAccess {
                scope,
                depends: Some(m::Dependency {
                    reads: Vec::new(),
                    arguments: false,
                    tables,
                }),
                ..implicit(&name, at, true)
            });
        }
    }
    // calls with their arguments; dynamic ones with the names they can have
    let mut seen: HashMap<(u32, String), usize> = HashMap::new();
    for c in calls {
        let Some((k, id)) = locate(&procs, &c.span.start) else {
            continue;
        };
        let (resolved, deciding, unknown) = if c.dynamic {
            let (resolved, deciding, complete) =
                resolve_dynamic(&procs[k].procedure, id, &c, &constants);
            (resolved, deciding, (!complete).then_some(c))
        } else {
            (vec![c], Vec::new(), None)
        };
        if let Some(whole) = resolved
            .iter()
            .filter_map(|c| call_sets_subrc(c.kind))
            .max()
        {
            if let Some(s) = find_step_mut(&mut procs[k].procedure.body, id) {
                match s
                    .writes
                    .iter_mut()
                    .find(|w| w.implicit && w.name == "sy-subrc")
                {
                    Some(w) => w.whole |= whole,
                    None => s.writes.push(implicit("sy-subrc", s.span.start, whole)),
                }
            }
        }
        for c in resolved {
            let n = seen
                .entry((id, format!("{:?} {}", c.kind, c.name.to_ascii_lowercase())))
                .or_insert(0);
            let args = file
                .statements
                .get(id as usize)
                .and_then(|s| call_args(file, s, &c, *n));
            *n += 1;
            procs[k].calls.push(PendingCall {
                step: id,
                call: c,
                args,
                deciding: deciding.clone(),
            });
        }
        // it may run something else too
        if let Some(call) = unknown {
            procs[k].calls.push(PendingCall {
                step: id,
                call,
                args: None,
                deciding: Vec::new(),
            });
        }
    }
    (procs, not_built)
}

/// The procedure and step a position is in: the last step starting before.
fn locate(procs: &[Proc], pos: &m::Position) -> Option<(usize, u32)> {
    let key = |p: &m::Position| (p.row, p.col);
    let k = procs.iter().position(|p| {
        let span = &p.procedure.span;
        key(&span.start) <= key(pos) && key(pos) <= key(&span.end)
    })?;
    let mut best: Option<((u32, u32), u32)> = None;
    walk(&procs[k].procedure.body, &mut |s| {
        let start = key(&s.span.start);
        if start <= key(pos) && best.is_none_or(|(b, _)| start >= b) {
            best = Some((start, s.id));
        }
    });
    best.map(|(_, id)| (k, id))
}

/// The tables of a database access: the changed table is written, the
/// others are read.
fn table_accesses(a: &m::DbAccess) -> Vec<m::TableAccess> {
    use m::DbOperation as Op;
    let changes = matches!(
        a.operation,
        Op::Insert | Op::Update | Op::Modify | Op::Delete | Op::Merge
    );
    let mut out: Vec<m::TableAccess> = Vec::new();
    for t in &a.tables {
        if matches!(t.role, m::DbTableRole::InternalTable | m::DbTableRole::Cte) {
            continue;
        }
        let name = match &t.resolved {
            Some(r) => r.to_ascii_uppercase(),
            None if t.dynamic => format!("({})", t.name),
            None => t.name.to_ascii_uppercase(),
        };
        let access = if changes && t.role == m::DbTableRole::Main {
            m::AccessKind::Write
        } else {
            m::AccessKind::Read
        };
        let t = m::TableAccess {
            name,
            access,
            operation: a.operation,
            store: None,
            via: None,
            depends: None,
        };
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// A dynamic call is followed into at most this many names.
const MAX_DYNAMIC: usize = 10;

/// The calls a dynamic call can be: the names its operand has on the way to
/// the call, from literals assigned to it and from constants; with the
/// variables deciding which one runs, and whether these are all names it can
/// have.
fn resolve_dynamic(
    p: &m::Procedure,
    step: u32,
    c: &m::Call,
    constants: &HashMap<String, String>,
) -> (Vec<m::Call>, Vec<String>, bool) {
    let complete = std::cell::Cell::new(true);
    let deciding = std::cell::RefCell::new(Vec::<String>::new());
    // `x` of `(x)` at the end of a name, or the name itself
    let inner = |text: &str| -> String {
        let t = text.trim();
        match (t.rfind('('), t.ends_with(')')) {
            (Some(open), true) => t[open + 1..t.len() - 1].trim().to_string(),
            _ => t.to_string(),
        }
    };
    let values = |operand: &str| -> Vec<String> {
        if let Some(v) = literal_value(operand) {
            return vec![v];
        }
        let var = operand.to_ascii_lowercase();
        if !constants.contains_key(&var) {
            deciding.borrow_mut().push(var.clone());
        }
        let (values, all) = reaching_values(p, step, &var, constants);
        complete.set(complete.get() && all);
        values
    };
    let mut out: Vec<m::Call> = Vec::new();
    let mut add = |name: String, class: Option<String>| {
        if out.len() < MAX_DYNAMIC {
            let mut x = c.clone();
            x.dynamic = false;
            x.name = name;
            x.class = class;
            out.push(x);
        } else {
            complete.set(false);
        }
    };
    match c.kind {
        m::CallKind::Function => {
            for v in values(&c.name) {
                add(v.to_ascii_uppercase(), None);
            }
        }
        m::CallKind::Form if c.program.as_deref().is_none_or(|p| !p.starts_with('(')) => {
            for v in values(&inner(&c.name)) {
                add(v.to_ascii_lowercase(), None);
            }
        }
        m::CallKind::Constructor => {
            if let Some(class) = c.class.as_deref().filter(|k| k.starts_with('(')) {
                for v in values(&inner(class)) {
                    add("constructor".to_string(), Some(v.to_ascii_lowercase()));
                }
            }
        }
        m::CallKind::Method => {
            let classes = match c.class.as_deref() {
                Some(k) if k.starts_with('(') => values(&inner(k)),
                Some(k) => vec![k.to_string()],
                None if c.receiver.is_none() => p.block.class.clone().into_iter().collect(),
                None => Vec::new(),
            };
            let method = c.name.rsplit('>').next().unwrap_or(&c.name);
            let methods = if method.trim().starts_with('(') {
                values(&inner(method))
            } else {
                vec![method.to_string()]
            };
            for k in &classes {
                for name in &methods {
                    add(name.to_ascii_lowercase(), Some(k.to_ascii_lowercase()));
                }
            }
        }
        _ => {}
    }
    let complete = complete.get() && !out.is_empty();
    (out, deciding.into_inner(), complete)
}

/// The values `var` can have at `step`: the literals and constants assigned
/// to it on the way there, and its constant value when it is one; and
/// whether it can have no other value.
fn reaching_values(
    p: &m::Procedure,
    step: u32,
    var: &str,
    constants: &HashMap<String, String>,
) -> (Vec<String>, bool) {
    let mut defs: HashMap<u32, Vec<String>> = HashMap::new();
    let mut steps: HashMap<u32, &m::Step> = HashMap::new();
    walk(&p.body, &mut |s| {
        steps.insert(s.id, s);
        if s.writes.iter().any(|w| w.name == var) {
            defs.insert(s.id, vec![var.to_string()]);
        }
    });
    let uses = HashMap::from([(step, vec![var.to_string()])]);
    let reach = reaching(&p.body, &p.flow, &defs, &uses);
    let mut out: Vec<String> = Vec::new();
    let Some((sources, entry)) = reach.get(&(step, var.to_string())) else {
        return (out, false);
    };
    let assigned = sources
        .iter()
        .map(|s| steps.get(s).and_then(|s| assigned_value(s, var, constants)));
    let constant = entry.then(|| constants.get(var).cloned());
    let mut complete = true;
    for v in assigned.chain(constant) {
        match v {
            Some(v) if !out.contains(&v) => out.push(v),
            Some(_) => {}
            None => complete = false,
        }
    }
    (out, complete)
}

/// Dynamic tables of `a` without a constant: the literals assigned to their
/// operand on the way to the statement, each a table name or a whole FROM
/// clause; at most [`MAX_DYNAMIC`] values.
fn resolve_tables(
    p: &m::Procedure,
    step: u32,
    a: &mut m::DbAccess,
    constants: &HashMap<String, String>,
) {
    let mut added = Vec::new();
    for t in a
        .tables
        .iter_mut()
        .filter(|t| t.dynamic && t.resolved.is_none())
    {
        let var = t.name.trim().to_ascii_lowercase();
        let mut values = reaching_values(p, step, &var, constants)
            .0
            .into_iter()
            .take(MAX_DYNAMIC);
        let unresolved = t.clone();
        if let Some(v) = values.next() {
            added.extend(crate::db::resolve_table(t, v));
        }
        for v in values {
            let mut other = unresolved.clone();
            let joined = crate::db::resolve_table(&mut other, v);
            added.push(other);
            added.extend(joined);
        }
    }
    a.tables.extend(added);
}

/// The literal or constant a step assigns to `var`: `var = 'X'`,
/// `var = 'A' && 'B'`, `MOVE 'X' TO var`, `DATA var TYPE t VALUE 'X'`,
/// `CONCATENATE 'A' 'B' INTO var SEPARATED BY space`.
fn assigned_value(s: &m::Step, var: &str, constants: &HashMap<String, String>) -> Option<String> {
    let text = s.text.trim().trim_end_matches(['.', ',']).trim();
    let upper = text.to_ascii_uppercase();
    let is_var = |lhs: &str| {
        let lhs = lhs.trim().to_ascii_lowercase();
        lhs == var || lhs.ends_with(&format!("({var})"))
    };
    // a literal or constant; a text literal without its trailing blanks, as
    // `&&` and CONCATENATE take it
    let value = |w: &str, keep: bool| -> Option<String> {
        let v = literal_value(w).or_else(|| constants.get(&w.to_ascii_lowercase()).cloned())?;
        Some(if w.starts_with('\'') && !keep {
            v.trim_end().to_string()
        } else {
            v
        })
    };
    let concat = |words: &[&str]| -> Option<String> {
        let mut out = String::new();
        for (n, w) in words.iter().enumerate() {
            match (n % 2, *w) {
                (1, "&&") => {}
                (0, w) => out.push_str(&value(w, false)?),
                _ => return None,
            }
        }
        (words.len() % 2 == 1).then_some(out)
    };
    match kind_of(s) {
        K::Move if upper.starts_with("MOVE ") => {
            let w = words(text);
            (w.len() == 4 && w[2].eq_ignore_ascii_case("TO") && is_var(w[3]))
                .then(|| value(w[1], true))
                .flatten()
        }
        K::Move => {
            let (lhs, rhs) = text.split_once(" = ")?;
            if !is_var(lhs) {
                return None;
            }
            let w = words(rhs);
            if w.len() == 1 {
                value(w[0], true)
            } else {
                concat(&w)
            }
        }
        K::Data | K::Static | K::Constant => value(text[upper.find(" VALUE ")? + 7..].trim(), true),
        K::Concatenate => {
            let w = words(text);
            let up = |n: usize| w.get(n).map(|x| x.to_ascii_uppercase());
            let into = w.iter().position(|x| x.eq_ignore_ascii_case("INTO"))?;
            if !w.get(into + 1).is_some_and(|x| is_var(x)) || up(1).as_deref() == Some("LINES") {
                return None;
            }
            let mut separator = String::new();
            let mut keep = false;
            let mut n = into + 2;
            while n < w.len() {
                match up(n).as_deref() {
                    Some("SEPARATED") if up(n + 1).as_deref() == Some("BY") => {
                        let sep = w.get(n + 2)?;
                        separator = if sep.eq_ignore_ascii_case("space") {
                            " ".to_string()
                        } else {
                            value(sep, true)?
                        };
                        n += 3;
                    }
                    Some("RESPECTING") if up(n + 1).as_deref() == Some("BLANKS") => {
                        keep = true;
                        n += 2;
                    }
                    _ => return None,
                }
            }
            let parts = w[1..into]
                .iter()
                .map(|x| value(x, keep))
                .collect::<Option<Vec<_>>>()?;
            Some(parts.join(&separator))
        }
        _ => None,
    }
}

/// Words of a statement text, a literal or template one word.
fn words(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c.is_whitespace() => {
                if let Some(s) = start.take() {
                    out.push(&text[s..i]);
                }
            }
            None => {
                start.get_or_insert(i);
                if matches!(c, '\'' | '`' | '|') {
                    quote = Some(c);
                }
            }
        }
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    out
}

// ----- statement kinds -------------------------------------------------------

/// Statements that are no steps: the frame of the procedure, comments, macros.
fn is_frame(kind: K) -> bool {
    matches!(
        kind,
        K::Comment
            | K::Empty
            | K::MacroCall
            | K::MacroContent
            | K::Define
            | K::EndOfDefinition
            | K::MethodImplementation
            | K::EndMethod
            | K::Form
            | K::EndForm
            | K::FunctionModule
            | K::EndFunction
            | K::Module
            | K::EndModule
            | K::StartOfSelection
            | K::EndOfSelection
            | K::Initialization
            | K::TopOfPage
            | K::EndOfPage
            | K::LoadOfProgram
            | K::AtSelectionScreen
            | K::AtLineSelection
            | K::AtUserCommand
            | K::AtPF
    )
}

/// Declarations and program frame statements, which do nothing at runtime.
fn is_declarative(kind: K) -> bool {
    matches!(
        kind,
        K::Data
            | K::DataBegin
            | K::DataEnd
            | K::ClassData
            | K::ClassDataBegin
            | K::ClassDataEnd
            | K::Static
            | K::StaticBegin
            | K::StaticEnd
            | K::Type
            | K::TypeBegin
            | K::TypeEnd
            | K::TypeEnumBegin
            | K::TypeEnumEnd
            | K::TypeEnum
            | K::TypeMesh
            | K::TypeMeshBegin
            | K::TypeMeshEnd
            | K::Constant
            | K::ConstantBegin
            | K::ConstantEnd
            | K::FieldSymbol
            | K::Ranges
            | K::Tables
            | K::Nodes
            | K::Infotypes
            | K::Parameter
            | K::SelectOption
            | K::SelectionScreen
            | K::FieldGroup
            | K::Controls
            | K::Local
            | K::Contexts
            | K::Report
            | K::Program
            | K::FunctionPool
            | K::ClassPool
            | K::InterfacePool
            | K::TypePool
            | K::TypePools
            | K::Include
            | K::IncludeType
            | K::ClassDefinition
            | K::ClassImplementation
            | K::ClassDeferred
            | K::ClassDefinitionLoad
            | K::ClassLocalFriends
            | K::EndClass
            | K::Interface
            | K::InterfaceDeferred
            | K::InterfaceLoad
            | K::EndInterface
            | K::InterfaceDef
            | K::Public
            | K::Protected
            | K::Private
            | K::Package
            | K::MethodDef
            | K::Events
            | K::Aliases
            | K::FormDefinition
    ) || is_frame(kind)
}

/// Statements opening a block of steps.
fn opens(kind: K) -> bool {
    structure::closer(kind).is_some()
        && !is_declarative(kind)
        && !matches!(kind, K::ExecSQL | K::Chain)
}

fn closers() -> &'static HashSet<K> {
    static SET: OnceLock<HashSet<K>> = OnceLock::new();
    SET.get_or_init(|| {
        K::ALL
            .iter()
            .filter_map(|k| structure::closer(*k))
            .collect()
    })
}

/// Whether the end statement `end` closes a block opened by `open`.
fn closes(end: K, open: K) -> bool {
    match end {
        K::EndIf => matches!(open, K::If | K::ElseIf | K::Else),
        K::EndTry => matches!(open, K::Try | K::Catch | K::Cleanup),
        _ => structure::closer(open) == Some(end),
    }
}

fn is_loop(kind: K) -> bool {
    matches!(
        kind,
        K::Loop
            | K::Do
            | K::While
            | K::SelectLoop
            | K::WithLoop
            | K::LoopAtScreen
            | K::LoopExtract
            | K::DynproLoop
            | K::Provide
    )
}

/// Steps after which the statements of the same block do not run.
fn is_jump(kind: K) -> bool {
    matches!(
        kind,
        K::Return | K::Exit | K::Continue | K::Raise | K::Leave | K::Stop | K::Reject
    )
}

/// Whether the statements after a step in the same block do not run.
fn leaves(step: &m::Step) -> bool {
    // LEAVE TO LIST-PROCESSING only sets what runs after the screen
    let kind = kind_of(step);
    is_jump(kind)
        && !(kind == K::Leave
            && has_word(&step.text, &["LIST-PROCESSING", "LIST-PROCESSING."])
            && has_word(&step.text, &["TO"]))
}

fn kind_of(step: &m::Step) -> K {
    let kind = step.kind.parse().unwrap_or(K::Unknown);
    // RP-SET-DATA-INTERVAL ends the event like CHECK when the period is
    // empty; its condition is the step's
    if kind == K::MacroCall && step.condition.is_some() {
        return K::Check;
    }
    kind
}

// ----- procedures ------------------------------------------------------------

/// What the steps are built from.
struct Ctx<'a> {
    file: &'a File,
    locals: HashSet<String>,
    parameters: HashSet<String>,
    attributes: HashSet<String>,
    globals: &'a HashSet<String>,
    /// data declared in the block when it is global data of the program: in
    /// most event blocks, dialog modules and at program level
    more_globals: HashSet<String>,
    /// what the data of the procedure is declared as
    types: crate::types::Types<'a>,
}

impl<'a> Ctx<'a> {
    fn new(
        file: &'a File,
        symbols: &'a m::FileSymbols,
        globals: &'a Globals,
        attributes: &dyn Fn(&str) -> HashSet<String>,
        block: &m::BlockRef,
        classes: Option<&'a dyn crate::types::Repository>,
    ) -> Self {
        let parameters = parameters_of(symbols, block);
        Ctx {
            file,
            locals: HashSet::new(),
            parameters: parameters.iter().map(|p| p.name.clone()).collect(),
            attributes: block.class.as_deref().map(attributes).unwrap_or_default(),
            globals: &globals.names,
            more_globals: HashSet::new(),
            types: crate::types::Types::of_block(symbols, block)
                .with_classes(classes)
                .with_globals(&globals.inline),
        }
    }
}

/// A procedure with its steps, guards and control flow; the data flow and
/// the effects follow once its calls are followed.
fn procedure<'a>(
    file: &'a File,
    symbols: &'a m::FileSymbols,
    globals: &'a Globals,
    attributes: &dyn Fn(&str) -> HashSet<String>,
    block: m::BlockRef,
    statements: &[usize],
    classes: Option<&'a dyn crate::types::Repository>,
) -> Option<m::Procedure> {
    let kinds = |i: &usize| file.statements[*i].kind;
    if block.kind == "program" && statements.iter().all(|i| is_declarative(kinds(i))) {
        return None;
    }
    let first = *statements.first()?;
    let last = *statements.last()?;
    let span = m::Span {
        start: span_of(file, &file.statements[first]).start,
        end: span_of(file, &file.statements[last]).end,
    };

    let routine = crate::context::has_local_data(&block);
    let parameters = parameters_of(symbols, &block);
    let mut ctx = Ctx::new(file, symbols, globals, attributes, &block, classes);
    for i in statements {
        let s = &file.statements[*i];
        if matches!(
            s.kind,
            K::Data | K::Static | K::Constant | K::FieldSymbol | K::Ranges | K::DataBegin
        ) {
            if let Some(v) = decl::variable(file, s) {
                let name = v.name.to_ascii_lowercase();
                if routine {
                    ctx.locals.insert(name);
                } else {
                    ctx.more_globals.insert(name);
                }
            }
        }
    }

    let mut body = tree(&ctx, statements);
    // inline declarations too; variables of FOR and LET are local anywhere
    walk(&body, &mut |s| {
        for w in s.writes.iter().filter(|w| w.declared) {
            if routine || !(declares_inline(w) || ctx.more_globals.contains(&w.name)) {
                ctx.locals.insert(w.name.clone());
            } else {
                ctx.more_globals.insert(w.name.clone());
            }
        }
    });
    walk_mut(&mut body, &mut |s| {
        for a in s.reads.iter_mut().chain(s.writes.iter_mut()) {
            a.scope = ctx.scope(&a.name, a.scope);
        }
    });
    case_conditions(&mut body);
    let hidden: HashSet<String> = ctx.locals.union(&ctx.parameters).cloned().collect();
    let names = fixed_constants(symbols, &block, &hidden);
    if !names.is_empty() {
        walk_mut(&mut body, &mut |s| {
            if let Some(c) = &mut s.condition {
                evaluate(c, &names);
            }
        });
    }
    guards(&mut body, &[]);
    let flow = flow(&body);

    let mut locals: Vec<String> = ctx.locals.into_iter().collect();
    locals.sort();
    Some(m::Procedure {
        block,
        unit: None,
        span,
        parameters,
        locals,
        body,
        flow,
        effects: Vec::new(),
        constants: Vec::new(),
        not_followed: Vec::new(),
        incomplete_through: Vec::new(),
    })
}

/// Whether an access is written `DATA(x)`, `FINAL(x)` or
/// `FIELD-SYMBOL(<x>)`.
fn declares_inline(w: &m::DataAccess) -> bool {
    let p = w.path.to_ascii_uppercase();
    w.declared
        && (p.starts_with("DATA(") || p.starts_with("FINAL(") || p.starts_with("FIELD-SYMBOL("))
}

impl Ctx<'_> {
    fn scope(&self, name: &str, found: m::DataScope) -> m::DataScope {
        if found == m::DataScope::System {
            m::DataScope::System
        } else if self.locals.contains(name) {
            m::DataScope::Local
        } else if self.parameters.contains(name) {
            m::DataScope::Parameter
        } else if found == m::DataScope::Attribute || self.attributes.contains(name) {
            m::DataScope::Attribute
        } else if self.globals.contains(name) || self.more_globals.contains(name) {
            m::DataScope::Global
        } else {
            m::DataScope::Other
        }
    }
}

fn parameters_of(symbols: &m::FileSymbols, block: &m::BlockRef) -> Vec<m::ProcedureParameter> {
    let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let params: Option<&Vec<m::Parameter>> = match block.kind.as_str() {
        "method" => {
            let class = block.class.as_deref().unwrap_or_default();
            match block.name.split_once('~') {
                Some((intf, method)) => symbols
                    .interfaces
                    .iter()
                    .find(|i| eq(&i.name, intf))
                    .and_then(|i| i.methods.iter().find(|m| eq(&m.name, method)))
                    .map(|m| &m.parameters),
                None => symbols
                    .classes
                    .iter()
                    .find(|c| eq(&c.name, class))
                    .and_then(|c| c.methods.iter().find(|m| eq(&m.name, &block.name)))
                    .map(|m| &m.parameters),
            }
        }
        "form" => symbols
            .forms
            .iter()
            .find(|f| eq(&f.name, &block.name))
            .map(|f| &f.parameters),
        "function_module" => symbols
            .function_modules
            .iter()
            .find(|f| eq(&f.name, &block.name))
            .map(|f| &f.parameters),
        _ => None,
    };
    params
        .into_iter()
        .flatten()
        .map(|p| m::ProcedureParameter {
            name: p.name.trim_start_matches('!').to_ascii_lowercase(),
            direction: p.direction,
        })
        .collect()
}

fn walk<'a>(steps: &'a [m::Step], f: &mut impl FnMut(&'a m::Step)) {
    for s in steps {
        f(s);
        walk(&s.children, f);
    }
}

fn walk_mut(steps: &mut [m::Step], f: &mut impl FnMut(&mut m::Step)) {
    for s in steps {
        f(s);
        walk_mut(&mut s.children, f);
    }
}

// ----- steps -----------------------------------------------------------------

/// The statement tokens, for the texts of expressions.
fn tokens<'a>(file: &'a File, s: &Statement) -> Vec<&'a Token> {
    s.tokens.iter().map(|t| &file.tokens()[*t]).collect()
}

fn text(toks: &[&Token], first: usize, last: usize) -> String {
    let last = last.min(toks.len().saturating_sub(1));
    if first > last {
        return String::new();
    }
    join_tokens(toks[first..=last].iter().copied())
}

fn step(ctx: &Ctx, i: usize) -> m::Step {
    let file = ctx.file;
    let s = &file.statements[i];
    let toks = tokens(file, s);
    let ops = operands(file, s);

    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for r in ops.refs() {
        let a = access(&toks, &r);
        match r.access {
            Access::Read => reads.push(a),
            Access::Write => writes.push(a),
            Access::Change => {
                reads.push(a.clone());
                writes.push(a);
            }
        }
    }
    if let Some((name, used)) = abap_syntax::sap_macro(file, s) {
        macro_accesses(file, s, name, used, &mut reads, &mut writes);
    }
    // inline declarations first: later steps and this one read their type;
    // FOR and LET variables of constructor expressions, then DATA(x)
    for item in &ops.items {
        match item {
            abap_syntax::operands::Operand::Expr { expr, .. } => declare_locals(ctx, &toks, expr),
            abap_syntax::operands::Operand::Cond(c) => declare_cond(ctx, &toks, c),
        }
    }
    for w in writes.iter().filter(|w| declares_inline(w)) {
        // DATA( name ): the keyword two tokens before the name
        let at = toks
            .iter()
            .position(|t| t.start.row == w.position.row && t.start.col == w.position.col)
            .map(|i| i.saturating_sub(2))
            .unwrap_or(0);
        if let Some(ty) = inline_type(ctx, s, &toks, &ops, at) {
            ctx.types.declare(&w.name, ty);
        }
    }
    for a in reads.iter_mut().chain(writes.iter_mut()) {
        if a.data_type.is_none() {
            // DATA(x) is written as declared, x is the data
            let path = if a.declared { &a.name } else { &a.path };
            a.data_type = ctx.types.of_path(path);
        }
    }
    let conditions: Vec<m::Condition> = ops.conds().map(|c| condition(&toks, c)).collect();
    for (field, whole) in sets_fields(file, s, &conditions) {
        writes.push(implicit(field, start_of(&toks), whole));
    }
    // the start value of `DATA x TYPE i VALUE 1`
    if matches!(s.kind, K::Data | K::Constant) && toks.iter().any(|t| t.is("VALUE")) {
        if let Some(v) = decl::variable(file, s) {
            let t = &file.tokens()[v.token];
            writes.push(m::DataAccess {
                name: v.name.to_ascii_lowercase(),
                path: v.name.clone(),
                access: m::AccessKind::Write,
                scope: m::DataScope::Local,
                whole: true,
                declared: true,
                implicit: false,
                data_type: ctx
                    .types
                    .declared_at(&v.name, t.start.row)
                    .or_else(|| ctx.types.of_path(&v.name)),
                sources: Vec::new(),
                from_entry: false,
                via: None,
                through: None,
                depends: None,
                position: m::Position {
                    row: t.start.row,
                    col: t.start.col,
                },
            });
        }
    }

    let condition = match s.kind {
        K::Catch => {
            let classes = decl::text_after(file, s, 1);
            let classes = classes
                .split(" INTO ")
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            Some(m::Condition {
                kind: m::ConditionKind::Catch,
                text: classes,
                children: Vec::new(),
                left: None,
                operator: None,
                right: None,
                high: None,
                values: Vec::new(),
                negated: false,
                constant: None,
            })
        }
        K::MacroCall => interval_check(file, s),
        _ => ops.conds().next().map(|c| condition(&toks, c)),
    };

    m::Step {
        id: i as u32,
        kind: s.kind.as_str().to_string(),
        text: file.statement_text(s),
        span: span_of(file, s),
        condition,
        guards: Vec::new(),
        reads,
        writes,
        tables: Vec::new(),
        children: Vec::new(),
    }
}

fn access(toks: &[&Token], r: &DataRef) -> m::DataAccess {
    let path = text(toks, r.start, r.last);
    let field = system_field(&path);
    let known = field.as_ref().and_then(|(_, f)| *f);
    let field = field.map(|(name, _)| name);
    let name = if r.attribute {
        let full = text(toks, r.start, r.pos).to_ascii_lowercase();
        full.strip_prefix("me->")
            .map(str::to_string)
            .unwrap_or(full)
    } else if let Some(f) = &field {
        f.clone()
    } else {
        toks[r.pos].text.to_ascii_lowercase()
    };
    let t = toks[r.pos];
    // `sy-subrc = 4` replaces the system field
    let whole = r.whole
        || field
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&path));
    m::DataAccess {
        name: name.trim_start_matches('!').to_string(),
        path,
        access: match r.access {
            Access::Read => m::AccessKind::Read,
            Access::Write => m::AccessKind::Write,
            Access::Change => m::AccessKind::Change,
        },
        scope: if r.attribute {
            m::DataScope::Attribute
        } else if known.is_some() {
            m::DataScope::System
        } else {
            m::DataScope::Other
        },
        whole: r.access == Access::Write && whole,
        declared: r.declared,
        implicit: false,
        data_type: known.map(data_type),
        sources: Vec::new(),
        from_entry: false,
        via: None,
        through: None,
        depends: None,
        position: m::Position {
            row: t.start.row,
            col: t.start.col,
        },
    }
}

/// A system field accessed as `sy-subrc` or `syst-subrc`: its name
/// `sy-subrc`, lower case, and the field of SYST, unless no field has the
/// name. Each is its own data object, not a component of `sy`.
fn system_field(path: &str) -> Option<(String, Option<&'static SystemField>)> {
    let lower = path.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("sy-")
        .or_else(|| lower.strip_prefix("syst-"))?;
    let field: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!field.is_empty()).then(|| (format!("sy-{field}"), system::system_field(&field)))
}

fn data_type(f: &SystemField) -> m::DataType {
    crate::types::system(f)
}

/// Where `GROUP BY` of a LOOP starts.
fn group_by(toks: &[&Token]) -> Option<usize> {
    toks.windows(2)
        .position(|w| w[0].is("GROUP") && w[1].is("BY"))
}

/// The line type of the table a LOOP or READ TABLE reads, or changes
/// through REFERENCE INTO and ASSIGNING.
fn loop_line(
    ctx: &Ctx,
    toks: &[&Token],
    ops: &abap_syntax::operands::Operands,
) -> Option<m::DataType> {
    use abap_syntax::operands::Operand;
    let table = ops.items.iter().find_map(|i| match i {
        Operand::Expr { expr, access } if *access != Access::Write => Some(expr),
        _ => None,
    })?;
    // a table, or an expression like CAST zcl( ... )->components
    expr_type(ctx, toks, table).and_then(|t| ctx.types.line_of(&t))
}

/// The type of a group key starting at `start`: of the expression, or a
/// structure of `( name = expr ... )`, whose components are declared as
/// `group-name`; `GROUP SIZE` and `GROUP INDEX` components are `i`.
fn group_key(
    ctx: &Ctx,
    toks: &[&Token],
    ops: &abap_syntax::operands::Operands,
    start: usize,
    group: &str,
) -> Option<m::DataType> {
    use crate::types;
    use abap_syntax::operands::Operand;
    let at = |first: usize| {
        ops.items.iter().find_map(|i| match i {
            Operand::Expr { expr, .. } if expr.first == first => expr_type(ctx, toks, expr),
            _ => None,
        })
    };
    if toks.get(start)?.kind != TokenKind::ParenLeft {
        return at(start);
    }
    let mut depth = 0;
    let mut i = start;
    while i < toks.len() {
        match toks[i].kind {
            TokenKind::ParenLeft => depth += 1,
            TokenKind::ParenRight => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ if depth == 1 && toks.get(i + 1).is_some_and(|t| t.text == "=") => {
                let counted = toks.get(i + 2).is_some_and(|t| t.is("GROUP"))
                    && toks
                        .get(i + 3)
                        .is_some_and(|t| t.is("SIZE") || t.is("INDEX"));
                let ty = if counted {
                    Some(types::builtin("i", None, None))
                } else {
                    at(i + 2)
                };
                if let Some(ty) = ty {
                    ctx.types.declare(&format!("{group}-{}", toks[i].text), ty);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(types::structure())
}

/// The type of an inline declaration, from what the statement puts there:
/// the value assigned, the line of the table read, the rows selected, the
/// exception caught.
fn inline_type(
    ctx: &Ctx,
    s: &Statement,
    toks: &[&Token],
    ops: &abap_syntax::operands::Operands,
    inline_at: usize,
) -> Option<m::DataType> {
    use crate::types;
    use abap_syntax::operands::Operand;
    let first_read = || {
        ops.items.iter().find_map(|i| match i {
            Operand::Expr { expr, access } if *access == Access::Read => Some(expr),
            _ => None,
        })
    };
    let before = |word: &str| inline_at > 0 && toks[inline_at - 1].is(word);
    // the table of APPEND ... TO itab, INSERT ... INTO TABLE itab
    let changed_table = || {
        ops.items.iter().rev().find_map(|i| match i {
            Operand::Expr { expr, access }
                if *access == Access::Change && expr.first < inline_at =>
            {
                Some(expr)
            }
            _ => None,
        })
    };
    // the last keyword before the declaration, like RESULTS or COUNT
    let keyword = |words: &[&str]| {
        toks[..inline_at]
            .iter()
            .rev()
            .find(|t| words.iter().any(|w| t.is(w)))
            .map(|t| t.text.to_ascii_uppercase())
    };
    let has = |a: &str, b: &str| toks.windows(2).any(|w| w[0].is(a) && w[1].is(b));
    match s.kind {
        // DATA(x) = ..., not DATA(y) in an argument on its right side
        K::Move if inline_at == 0 => expr_type(ctx, toks, first_read()?),
        K::Move => None,
        // ASSIGN x TO FIELD-SYMBOL(<fs>) [CASTING TYPE t]
        K::Assign => match toks
            .windows(3)
            .find(|w| w[0].is("CASTING") && w[1].is("TYPE"))
        {
            Some(w) => Some(ctx.types.type_of_name(&w[2].text)),
            None => expr_type(ctx, toks, first_read()?),
        },
        // SPLIT ... INTO DATA(a) DATA(b), INTO TABLE DATA(t): strings, or
        // byte strings IN BYTE MODE
        K::Split => {
            let text = if has("BYTE", "MODE") {
                "xstring"
            } else {
                "string"
            };
            let ty = types::builtin(text, None, None);
            Some(if before("TABLE") {
                types::table(ty)
            } else {
                ty
            })
        }
        // APPEND ... TO itab ASSIGNING FIELD-SYMBOL(<x>) | REFERENCE INTO DATA(r)
        K::Append | K::InsertInternal | K::Collect => {
            let table = changed_table()?;
            let line = expr_type(ctx, toks, table).and_then(|t| ctx.types.line_of(&t));
            if inline_at > 1 && toks[inline_at - 2].is("REFERENCE") {
                return Some(m::DataType {
                    line: line.map(Box::new),
                    ..types::reference("data")
                });
            }
            line
        }
        // LOOP ... GROUP BY key INTO DATA(group): the group key, its
        // members the lines of the table
        K::Loop if group_by(toks).is_some_and(|by| by < inline_at) => {
            let by = group_by(toks)?;
            let name = &toks.get(inline_at + 2)?.text;
            if let Some(line) = loop_line(ctx, toks, ops) {
                ctx.types.declare_members(name, line);
            }
            let key = group_key(ctx, toks, ops, by + 2, name)?;
            if inline_at > 1 && toks[inline_at - 2].is("REFERENCE") {
                return Some(m::DataType {
                    line: Some(Box::new(key)),
                    ..types::reference("data")
                });
            }
            Some(key)
        }
        K::Loop | K::ReadTable => {
            // LOOP AT GROUP group: the members of the group
            let members = (s.kind == K::Loop && toks.get(2).is_some_and(|t| t.is("GROUP")))
                .then(|| toks.get(3).and_then(|g| ctx.types.members(&g.text)))
                .flatten();
            let line = match members {
                Some(line) => Some(line),
                None => loop_line(ctx, toks, ops),
            };
            // without a group target, the line is the representative of its group
            if let (K::Loop, Some(by), Some(line), Some(name)) =
                (s.kind, group_by(toks), &line, toks.get(inline_at + 2))
            {
                let target = toks[by..].iter().any(|t| t.is("INTO") || t.is("ASSIGNING"));
                if !target {
                    ctx.types.declare_members(&name.text, line.clone());
                }
            }
            // REFERENCE INTO DATA(r)
            if inline_at > 1 && toks[inline_at - 2].is("REFERENCE") {
                return Some(m::DataType {
                    line: line.map(Box::new),
                    ..types::reference("data")
                });
            }
            line
        }
        K::Select | K::SelectLoop | K::With | K::WithLoop => {
            let a = abap_sql::parse_statement(ctx.file, s)?;
            let target = a.target.as_ref()?;
            let role = |r: m::DbTableRole| a.tables.iter().filter(move |t| t.role == r);
            let db: Vec<&m::DbTable> = role(m::DbTableRole::Main)
                .chain(role(m::DbTableRole::Join))
                .collect();
            let itabs: Vec<&m::DbTable> = role(m::DbTableRole::InternalTable).collect();
            // the single data source: a database table, or FROM @itab
            let only = match (db.as_slice(), itabs.as_slice()) {
                ([t], _) if !t.dynamic => Some(t.name.as_str()),
                ([], [t]) => Some(t.name.as_str()),
                _ => None,
            };
            let itab = |name: &str| itabs.iter().any(|t| t.name.eq_ignore_ascii_case(name));
            // the line of an internal table, or the database table
            let row_of = |name: &str| {
                if itab(name) {
                    ctx.types.of_path(name).and_then(|t| ctx.types.line_of(&t))
                } else {
                    Some(types::named(name))
                }
            };
            let column = |f: &m::DbField| match f {
                f if f.aggregate.as_deref() == Some("count") => {
                    Some(types::builtin("int8", None, None))
                }
                f if f.aggregate.is_none() && f.columns.len() == 1 => {
                    let c = &f.columns[0];
                    let table = c.table.as_deref().or(only)?;
                    if itab(table) {
                        row_of(table).and_then(|l| ctx.types.component_of(&l, &c.name))
                    } else {
                        Some(types::named(&format!("{table}-{}", c.name)))
                    }
                }
                _ => None,
            };
            let name = toks.get(inline_at + 2).map(|t| t.text.as_str());
            let ty = if target.kind == m::DbTargetKind::List {
                // INTO (@a, @DATA(b)): the column at the place of b
                let at = target.targets.iter().position(|t| {
                    let t = t.to_ascii_lowercase();
                    name.is_some_and(|n| t.contains(&format!("({})", n.to_ascii_lowercase())))
                })?;
                column(a.fields.get(at)?)?
            } else {
                let row = match a.fields.as_slice() {
                    [] => only.and_then(row_of),
                    [f] if f.text == "*" => only.and_then(row_of),
                    [f] if f.aggregate.as_deref() == Some("count") || f.columns.len() == 1 => {
                        column(f).or_else(|| Some(types::structure()))
                    }
                    _ => Some(types::structure()),
                }?;
                if target.kind == m::DbTargetKind::Table {
                    types::table(row)
                } else {
                    row
                }
            };
            // NEW @DATA(dref): a reference to an anonymous data object
            Some(
                if before("@") && inline_at > 1 && toks[inline_at - 2].is("NEW") {
                    m::DataType {
                        line: Some(Box::new(ty)),
                        ..types::reference("data")
                    }
                } else {
                    ty
                },
            )
        }
        // CASE TYPE OF ... WHEN TYPE zcl INTO DATA(lo)
        K::WhenType => toks
            .iter()
            .position(|t| t.is("TYPE"))
            .and_then(|i| toks.get(i + 1))
            .map(|t| types::reference(&t.text)),
        // CATCH cx_a cx_b INTO DATA(lx): the first class
        K::Catch => toks
            .get(1)
            .filter(|t| !t.is("BEFORE"))
            .map(|t| types::reference(&t.text)),
        // as SAP documents each: GET BIT ... INTO DATA(b) and GET RUN TIME
        // FIELD DATA(t) i, GET TIME FIELD DATA(t) t, GET TIME STAMP FIELD
        // DATA(ts) the dictionary type TIMESTAMP, p of length 8
        // CALL FUNCTION 'NAME' ... IMPORTING p = DATA(x): the type of p
        K::CallFunction => {
            let name = toks.get(2).filter(|t| t.text.starts_with('\''))?;
            if inline_at < 2 || toks[inline_at - 1].text != "=" {
                return None;
            }
            ctx.types
                .function_parameter(name.text.trim_matches('\''), &toks[inline_at - 2].text)
        }
        K::GetBit | K::GetRunTime => Some(types::builtin("i", None, None)),
        K::GetTime if has("TIME", "STAMP") => Some(m::DataType {
            name: Some("timestamp".to_string()),
            ..types::builtin("p", Some(8), None)
        }),
        K::GetTime => Some(types::builtin("t", None, None)),
        // FIND ... MATCH COUNT DATA(n), RESULTS DATA(r), SUBMATCHES DATA(s)
        K::Find | K::Replace => {
            match keyword(&["COUNT", "OFFSET", "LENGTH", "LINE", "RESULTS", "SUBMATCHES"])?.as_str()
            {
                "COUNT" | "OFFSET" | "LENGTH" | "LINE" => Some(types::builtin("i", None, None)),
                // of the dictionary: a table with ALL OCCURRENCES
                "RESULTS" if s.kind == K::Find => {
                    Some(types::named(if has("ALL", "OCCURRENCES") {
                        "match_result_tab"
                    } else {
                        "match_result"
                    }))
                }
                "SUBMATCHES" => Some(types::builtin("string", None, None)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Declares the local names of constructor expressions: `FOR ls IN itab`
/// the line of the table, `FOR i = 0` and `LET x = ...` the type of the
/// value, `INDEX INTO i` an integer.
fn declare_locals(ctx: &Ctx, toks: &[&Token], e: &Expr) {
    match &e.kind {
        ExprKind::Constructor(c) => declare_items(ctx, toks, &c.items, Some(c)),
        ExprKind::Paren(inner) | ExprKind::Unary { operand: inner, .. } => {
            declare_locals(ctx, toks, inner)
        }
        ExprKind::Binary { left, right, .. } => {
            declare_locals(ctx, toks, left);
            declare_locals(ctx, toks, right);
        }
        ExprKind::Template(parts) => parts.iter().for_each(|p| declare_locals(ctx, toks, p)),
        // arguments of calls: write( VALUE text( LET it = ... ) ), and
        // inline declarations there: get( IMPORTING ev = DATA(x) )
        ExprKind::Chain(chain) => {
            if let Head::Constructor(c) = &chain.head {
                declare_items(ctx, toks, &c.items, Some(c));
            }
            chain_type(ctx, toks, chain, &mut |class, method, args| {
                declare_arguments(ctx, toks, class, method, args)
            });
        }
        _ => {}
    }
}

/// Declares the local names of the constructor expressions in the
/// operands of a condition, like `ASSERT REDUCE i( ... FOR ... ) > 0`.
fn declare_cond(ctx: &Ctx, toks: &[&Token], c: &Cond) {
    match &c.kind {
        CondKind::And(cs) | CondKind::Or(cs) | CondKind::Equiv(cs) => {
            cs.iter().for_each(|c| declare_cond(ctx, toks, c))
        }
        CondKind::Not(c) | CondKind::Paren(c) => declare_cond(ctx, toks, c),
        CondKind::Compare { left, right, .. } => {
            declare_locals(ctx, toks, left);
            declare_locals(ctx, toks, right);
        }
        CondKind::Is { operand, .. } | CondKind::Predicate(operand) => {
            declare_locals(ctx, toks, operand)
        }
        CondKind::In {
            operand, values, ..
        } => {
            declare_locals(ctx, toks, operand);
            values.iter().for_each(|v| declare_locals(ctx, toks, v));
        }
        CondKind::Between {
            operand, low, high, ..
        } => {
            for e in [operand, low, high] {
                declare_locals(ctx, toks, e);
            }
        }
    }
}

/// Declares the inline declarations among the arguments of a call of a
/// method of `class`, known or not, by the parameters they are passed to.
fn declare_arguments(
    ctx: &Ctx,
    toks: &[&Token],
    class: Option<&str>,
    method: &str,
    args: &abap_syntax::expr::Args,
) {
    use abap_syntax::expr::{Section, Value};
    for a in &args.items {
        let v = match &a.value {
            Value::Expr(v) => v,
            Value::Cond(c) => {
                declare_cond(ctx, toks, c);
                continue;
            }
        };
        if let (ExprKind::Chain(c), Some(class)) = (&v.kind, class) {
            if let (Head::Inline(name), []) = (&c.head, c.links.as_slice()) {
                let ty = match (a.section, a.name) {
                    (Section::Receiving, _) => ctx.types.returning(Some(class), method),
                    (Section::Importing | Section::Changing, Some(p)) => {
                        ctx.types.parameter(Some(class), method, &toks[p].text)
                    }
                    _ => None,
                };
                if let Some(ty) = ty {
                    ctx.types.declare(&toks[*name].text, ty);
                }
                continue;
            }
        }
        declare_locals(ctx, toks, v);
    }
}

/// Where a chain is, link by link: a class before `=>`, or a value.
enum Cursor {
    Class(String),
    Value(m::DataType),
}

/// The type of a chain of data, attributes and calls, link by link, like
/// `CAST zcl_x( lo )->get( )-id`; `call` sees each call with the class of
/// its method, `None` when not known.
fn chain_type(
    ctx: &Ctx,
    toks: &[&Token],
    chain: &abap_syntax::expr::Chain,
    call: &mut dyn FnMut(Option<&str>, &str, &abap_syntax::expr::Args),
) -> Option<m::DataType> {
    use crate::types;
    // a class, not a data reference
    let class_of = |c: &Option<Cursor>| match c {
        Some(Cursor::Class(n)) => Some(n.clone()),
        Some(Cursor::Value(t)) if t.kind == "ref" && t.line.is_none() => {
            t.name.clone().filter(|n| n != "data" && n != "object")
        }
        _ => None,
    };
    let mut cur: Option<Cursor> = match &chain.head {
        Head::Name(p) => {
            let name = &toks[*p].text;
            if name.eq_ignore_ascii_case("me") {
                ctx.types
                    .own_class()
                    .map(|c| Cursor::Value(types::reference(c)))
            } else {
                ctx.types.of_path(name).map(Cursor::Value)
            }
        }
        Head::Class(p) => Some(Cursor::Class(toks[*p].text.to_ascii_lowercase())),
        // a built-in function or a method of the own class
        Head::Call { name, args } => {
            let name = &toks[*name].text;
            let own = ctx.types.own_class().map(str::to_string);
            call(own.as_deref(), name, args);
            // abs( x ) ...: of the type of the argument
            let numeric = || match args.items.as_slice() {
                [abap_syntax::expr::Arg {
                    name: None,
                    value: abap_syntax::expr::Value::Expr(arg),
                    ..
                }] => types::numeric_function(name, &expr_type(ctx, toks, arg)?),
                _ => None,
            };
            // ipow( base = x exp = 2 ), nmax( val1 = a val2 = b ), sqrt( x )
            let named = || {
                let args: Vec<(Option<&str>, Option<m::DataType>)> = args
                    .items
                    .iter()
                    .map(|a| {
                        let ty = match &a.value {
                            abap_syntax::expr::Value::Expr(v) => expr_type(ctx, toks, v),
                            abap_syntax::expr::Value::Cond(_) => None,
                        };
                        (a.name.map(|p| toks[p].text.as_str()), ty)
                    })
                    .collect();
                types::numeric_function_of(name, &args)
            };
            types::builtin_function(name)
                .or_else(numeric)
                .or_else(named)
                .or_else(|| ctx.types.returning(None, name))
                .map(Cursor::Value)
        }
        Head::Constructor(c) => constructor_type(ctx, toks, c).map(Cursor::Value),
        _ => None,
    };
    for link in &chain.links {
        cur = match link {
            Link::Component(p) => match cur {
                Some(Cursor::Value(t)) => ctx.types.component_of(&t, &toks[*p].text),
                _ => None,
            }
            .map(Cursor::Value),
            Link::Attribute { name, .. } => match &cur {
                // lo->attr, or lr->comp of the data referred to
                Some(Cursor::Value(t)) => ctx.types.through(t, &toks[*name].text),
                Some(Cursor::Class(c)) => ctx.types.attribute(c, &toks[*name].text),
                None => None,
            }
            .map(Cursor::Value),
            Link::Method { name, args, .. } => {
                let class = class_of(&cur);
                let name = &toks[*name].text;
                call(class.as_deref(), name, args);
                class
                    .and_then(|c| ctx.types.returning(Some(&c), name))
                    .map(Cursor::Value)
            }
            // lt[ 1 ], lr->*: the line, what is referred to
            Link::Table(_) | Link::Deref => match cur {
                Some(Cursor::Value(t)) => ctx.types.line_of(&t).map(Cursor::Value),
                _ => None,
            },
            // lt[], lv+1(2): the same type
            Link::Body | Link::Substring(_) => cur,
            Link::Dynamic(_) => None,
        };
    }
    match cur {
        Some(Cursor::Value(t)) => Some(t),
        _ => None,
    }
}

/// The type of a constructor expression: of its type, or with `#` where
/// the expression tells it.
fn constructor_type(
    ctx: &Ctx,
    toks: &[&Token],
    c: &abap_syntax::expr::Constructor,
) -> Option<m::DataType> {
    use crate::types;
    let name = &toks[c.type_name..=c.type_end]
        .iter()
        .map(|t| t.text.as_str())
        .collect::<String>();
    let first_value = || {
        c.items.iter().find_map(|i| match i {
            Item::Value(v) => expr_type(ctx, toks, v),
            _ => None,
        })
    };
    match c.keyword.as_str() {
        // REF #( x ): a reference to x
        "REF" => Some(m::DataType {
            line: first_value().map(Box::new),
            ..types::reference("data")
        }),
        // FILTER #( itab ... ): the type of the table
        "FILTER" if name == "#" => first_value(),
        // VALUE #( itab[ ... ] OPTIONAL | DEFAULT x ): the line read
        "VALUE"
            if name == "#"
                && c.items.iter().any(|i| {
                    matches!(i, Item::Value(v) if toks
                        .get(v.last + 1)
                        .is_some_and(|t| t.is("OPTIONAL") || t.is("DEFAULT")))
                }) =>
        {
            first_value()
        }
        // COND #( WHEN ... THEN x ), SWITCH #: the type of the first result
        "COND" | "SWITCH" if name == "#" => c.items.iter().find_map(|i| match i {
            Item::Value(v) if v.first > 0 && toks[v.first - 1].is("THEN") => {
                expr_type(ctx, toks, v)
            }
            _ => None,
        }),
        _ if name == "#" => None,
        "NEW" | "CAST" => Some(types::reference(name)),
        _ => Some(ctx.types.type_of_name(name)),
    }
}

/// Declares the local names of a constructor expression `owner`: LET,
/// INIT and FOR variables, the groups of FOR GROUPS.
fn declare_items(
    ctx: &Ctx,
    toks: &[&Token],
    items: &[Item],
    owner: Option<&abap_syntax::expr::Constructor>,
) {
    use crate::types;
    let before = |pos: usize| (pos > 0).then(|| toks[pos - 1]);
    let word_before = |pos: usize, word: &str| before(pos).is_some_and(|t| t.is(word));
    // FOR GROUPS [group] OF wa IN itab GROUP BY key: the group, or the
    // representative wa when it has no name
    let mut groups: Vec<(String, usize)> = Vec::new();
    // FOR m IN GROUP group: typed once the groups are
    let mut members: Vec<(String, String)> = Vec::new();
    for (k, item) in items.iter().enumerate() {
        match item {
            Item::Define { name, value } => {
                let this = text(toks, name.first, name.last);
                // FOR x IN itab: the table follows as a value; FOR m IN
                // GROUP group: the members of the group
                let (table, group) = match (value, items.get(k + 1)) {
                    (None, Some(Item::Value(v))) if word_before(v.first, "IN") => (Some(v), None),
                    (None, Some(Item::Value(v))) if word_before(v.first, "GROUP") => {
                        (None, Some(text(toks, v.first, v.last)))
                    }
                    _ => (None, None),
                };
                let of_groups = word_before(name.first, "OF")
                    && name.first >= 2
                    && toks[name.first - 2].is("GROUPS");
                if word_before(name.first, "GROUPS") || of_groups {
                    groups.push((this.clone(), k));
                }
                let init =
                    word_before(name.first, "INIT") && owner.is_some_and(|o| o.keyword == "REDUCE");
                let ty = match (value, table) {
                    (_, Some(t)) => expr_type(ctx, toks, t).and_then(|t| ctx.types.line_of(&t)),
                    // INIT x = VALUE #( ): the type of the REDUCE
                    (Some(v), _) if init => expr_type(ctx, toks, v)
                        .or_else(|| owner.and_then(|o| constructor_type(ctx, toks, o))),
                    (Some(v), _) => expr_type(ctx, toks, v),
                    (None, None) if group.is_some() => {
                        members.push((this.clone(), group.clone().unwrap_or_default()));
                        None
                    }
                    // INDEX INTO i
                    (None, None) if before(name.first).is_some_and(|t| t.is("INTO")) => {
                        Some(types::builtin("i", None, None))
                    }
                    (None, None) => None,
                };
                if let Some(ty) = ty {
                    ctx.types.declare(&text(toks, name.first, name.last), ty);
                }
                if let Some(v) = value {
                    declare_locals(ctx, toks, v);
                }
            }
            Item::Value(v) => declare_locals(ctx, toks, v),
            Item::Named {
                value: abap_syntax::expr::Value::Expr(v),
                ..
            } => declare_locals(ctx, toks, v),
            Item::Named {
                value: abap_syntax::expr::Value::Cond(c),
                ..
            }
            | Item::Cond(c) => declare_cond(ctx, toks, c),
            Item::Row(row) => declare_items(ctx, toks, row, None),
        }
    }
    for (group, k) in groups {
        group_of_items(ctx, toks, items, &group, k);
    }
    for (name, group) in members {
        if let Some(line) = ctx.types.members(&group) {
            ctx.types.declare(&name, line);
        }
    }
}

/// The group of FOR GROUPS declared as item `k`: its key from GROUP BY,
/// its members the lines of the table after IN. A group without a name,
/// `FOR GROUPS OF wa`, is the representative `wa`: its type stays the line.
fn group_of_items(ctx: &Ctx, toks: &[&Token], items: &[Item], group: &str, k: usize) {
    use crate::types;
    let before = |pos: usize, word: &str| pos > 0 && toks[pos - 1].is(word);
    let named = matches!(&items[k], Item::Define { name, .. } if before(name.first, "GROUPS"));
    let table = items[k..].iter().find_map(|i| match i {
        Item::Value(v) if before(v.first, "IN") => Some(v),
        _ => None,
    });
    if let Some(line) = table
        .and_then(|t| expr_type(ctx, toks, t))
        .and_then(|t| ctx.types.line_of(&t))
    {
        ctx.types.declare_members(group, line);
    }
    if !named {
        return;
    }
    let Some(by) = toks
        .windows(2)
        .enumerate()
        .skip(table.map_or(0, |t| t.last))
        .find(|(_, w)| w[0].is("GROUP") && w[1].is("BY"))
        .map(|(i, _)| i + 2)
    else {
        return;
    };
    let key = items.iter().find_map(|i| match i {
        Item::Value(v) if v.first == by => expr_type(ctx, toks, v),
        _ => None,
    });
    let key = match key {
        Some(k) => k,
        None if toks.get(by).is_some_and(|t| t.kind == TokenKind::ParenLeft) => {
            for i in items {
                if let Item::Named {
                    name,
                    value: abap_syntax::expr::Value::Expr(v),
                } = i
                {
                    if *name > by {
                        if let Some(ty) = expr_type(ctx, toks, v) {
                            ctx.types
                                .declare(&format!("{group}-{}", toks[*name].text), ty);
                        }
                    }
                }
            }
            types::structure()
        }
        None => return,
    };
    ctx.types.declare(group, key);
}

/// The operands of an arithmetic expression, through its operators and
/// parentheses; `power` when it uses `**`.
fn arithmetic_operands<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>, power: &mut bool) {
    match &e.kind {
        ExprKind::Binary { op, left, right }
            if matches!(op.as_str(), "+" | "-" | "*" | "/" | "**" | "DIV" | "MOD") =>
        {
            *power |= op == "**";
            arithmetic_operands(left, out, power);
            arithmetic_operands(right, out, power);
        }
        ExprKind::Paren(inner) => arithmetic_operands(inner, out, power),
        ExprKind::Unary { op, operand } if op == "-" || op == "+" => {
            arithmetic_operands(operand, out, power)
        }
        _ => out.push(e),
    }
}

/// The type of an expression, when the sources tell it.
fn expr_type(ctx: &Ctx, toks: &[&Token], e: &Expr) -> Option<m::DataType> {
    use crate::types;
    match &e.kind {
        ExprKind::Literal => {
            let t = &toks[e.first].text;
            if let Some(inner) = t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
                let length = inner.replace("''", "'").chars().count().max(1) as u32;
                Some(types::builtin("c", Some(length), None))
            } else if t.starts_with('`') || t.starts_with('|') {
                Some(types::builtin("string", None, None))
            } else if t.bytes().all(|b| b.is_ascii_digit()) {
                Some(types::builtin("i", None, None))
            } else {
                None
            }
        }
        ExprKind::Template(_) => Some(types::builtin("string", None, None)),
        ExprKind::Paren(inner) => expr_type(ctx, toks, inner),
        // -1, +x: the operand's type
        ExprKind::Unary { op, operand } if op == "-" || op == "+" => expr_type(ctx, toks, operand),
        ExprKind::Binary { op, .. } if op == "&&" => Some(types::builtin("string", None, None)),
        ExprKind::Binary { op, .. }
            if matches!(op.as_str(), "+" | "-" | "*" | "/" | "**" | "DIV" | "MOD") =>
        {
            // the calculation type of all operands of the expression
            let mut operands = Vec::new();
            let mut power = false;
            arithmetic_operands(e, &mut operands, &mut power);
            let types: Option<Vec<m::DataType>> =
                operands.iter().map(|o| expr_type(ctx, toks, o)).collect();
            types::calculation_type(&types?, power)
        }
        ExprKind::Constructor(c) => constructor_type(ctx, toks, c),
        ExprKind::Chain(chain) => {
            // data, its components, table expressions: the path keeps the
            // declarations of local structures
            let data = matches!(chain.head, Head::Name(_))
                && chain
                    .links
                    .iter()
                    .all(|l| matches!(l, Link::Component(_) | Link::Substring(_) | Link::Table(_)));
            if data {
                if let Some(t) = ctx.types.of_path(&text(toks, e.first, e.last)) {
                    return Some(t);
                }
            }
            chain_type(ctx, toks, chain, &mut |_, _, _| {})
        }
        _ => None,
    }
}

fn start_of(toks: &[&Token]) -> m::Position {
    m::Position {
        row: toks[0].start.row,
        col: toks[0].start.col,
    }
}

/// Data a statement writes without naming it, like `sy-subrc`; `whole`
/// when it always does.
fn implicit(name: &str, at: m::Position, whole: bool) -> m::DataAccess {
    let field = system_field(name).and_then(|(_, f)| f);
    m::DataAccess {
        name: name.to_string(),
        path: name.to_string(),
        access: m::AccessKind::Write,
        scope: match field {
            Some(_) => m::DataScope::System,
            None => m::DataScope::Other,
        },
        whole,
        declared: false,
        implicit: true,
        data_type: field.map(data_type),
        sources: Vec::new(),
        from_entry: false,
        via: None,
        through: None,
        depends: None,
        position: at,
    }
}

/// Whether a statement sets `sy-subrc`: `Some(true)` when it always does,
/// as SAP documents for each statement, `Some(false)` when it may. Calls
/// of methods and forms are added with the calls of the step, see
/// [`call_sets_subrc`].
fn sets_subrc(file: &File, s: &Statement) -> Option<bool> {
    match s.kind {
        K::ReadTable
        | K::Loop
        | K::InsertInternal
        | K::ModifyInternal
        | K::DeleteInternal
        | K::Select
        | K::SelectLoop
        | K::With
        | K::WithLoop
        | K::InsertDatabase
        | K::UpdateDatabase
        | K::ModifyDatabase
        | K::DeleteDatabase
        | K::FetchNextCursor
        | K::CallFunction
        | K::CreateObject
        | K::AuthorityCheck
        | K::Find
        | K::Replace
        | K::Search
        | K::Split
        | K::Concatenate
        | K::Overlay
        | K::Import
        | K::DeleteCluster
        | K::GetParameter
        | K::OpenDataset
        | K::ReadDataset
        | K::DeleteDataset
        | K::CallSelectionScreen
        | K::ReadLine
        | K::ReadReport
        | K::InsertReport
        | K::GenerateSubroutine
        | K::Convert
        | K::GetBit
        | K::SetBit
        | K::Commit
        // ENDEXEC sets it, for the block
        | K::ExecSQL => Some(true),
        // only a dynamic assignment or one of a table expression
        K::Assign => {
            let toks = tokens(file, s);
            let to = toks.iter().position(|t| t.is("TO")).unwrap_or(toks.len());
            toks[..to]
                .iter()
                .any(|t| {
                    matches!(t.kind, TokenKind::ParenLeft | TokenKind::BracketLeft)
                        || t.is("COMPONENT")
                })
                .then_some(true)
        }
        // with USING the result of the batch input
        K::CallTransaction => Some(false),
        _ => None,
    }
}

/// The system fields a statement sets, as SAP documents for each, and
/// whether it always does: `sy-subrc` (see [`sets_subrc`]), `sy-tabix`,
/// `sy-index` in loops, `sy-dbcnt`, `sy-fdpos`, `sy-tfill` and `sy-tleng`,
/// the message fields. Loops set theirs in each pass, which is what their
/// statements read; after the loop the value is again the one from before,
/// which this does not tell.
fn sets_fields(
    file: &File,
    s: &Statement,
    conditions: &[m::Condition],
) -> Vec<(&'static str, bool)> {
    let mut out: Vec<(&'static str, bool)> = sets_subrc(file, s)
        .map(|whole| ("sy-subrc", whole))
        .into_iter()
        .collect();
    let describe_table = || tokens(file, s).get(1).is_some_and(|t| t.is("TABLE"));
    out.extend_from_slice(match s.kind {
        K::ReadTable | K::Append | K::Collect | K::Loop => &[("sy-tabix", true)],
        K::Do | K::While => &[("sy-index", true)],
        K::Select
        | K::SelectLoop
        | K::With
        | K::WithLoop
        | K::InsertDatabase
        | K::UpdateDatabase
        | K::ModifyDatabase
        | K::DeleteDatabase
        | K::FetchNextCursor
        | K::ExecSQL => &[("sy-dbcnt", true)],
        // only when it finds the pattern
        K::Search => &[("sy-fdpos", false)],
        K::Describe if describe_table() => &[("sy-tfill", true), ("sy-tleng", true)],
        K::Message => &[
            ("sy-msgid", true),
            ("sy-msgty", true),
            ("sy-msgno", true),
            ("sy-msgv1", true),
            ("sy-msgv2", true),
            ("sy-msgv3", true),
            ("sy-msgv4", true),
        ],
        K::MacroCall => abap_syntax::sap_macro(file, s)
            .and_then(|(name, _)| crate::hr::macro_access(name))
            .map_or(&[], |m| m.system),
        // output statements set the position in the list being created
        K::Write
        | K::Uline
        | K::Skip
        | K::NewLine
        | K::NewPage
        | K::Position
        | K::Reserve
        | K::Back => LIST_POSITION,
        // the selected line, and the list fields as after a list event
        K::ReadLine => &[
            ("sy-lisel", false),
            ("sy-pagno", false),
            ("sy-linno", false),
            ("sy-colno", false),
        ],
        K::SetTitlebar => &[("sy-title", true)],
        K::SetMargin => &[("sy-macol", true), ("sy-marow", true)],
        _ => &[],
    });
    let toks = tokens(file, s);
    let has = |word: &str| toks.iter().any(|t| t.is(word));
    match s.kind {
        // LOOP AT itab fills them, not LOOP AT SCREEN or LOOP AT GROUP
        K::Loop if !toks.get(2).is_some_and(|t| t.is("SCREEN") || t.is("GROUP")) => {
            out.extend_from_slice(&[("sy-tfill", true), ("sy-tleng", true)]);
        }
        K::NewPage => {
            // hyphenated words are several tokens
            let text = file.statement_text(s).to_ascii_uppercase();
            let words: Vec<&str> = text.split_whitespace().collect();
            if words.contains(&"LINE-SIZE") {
                out.push(("sy-linsz", true));
            }
            if words.contains(&"LINE-COUNT") {
                out.push(("sy-linct", true));
            }
        }
        // MESSAGE ... RAISING in the called procedure sets the message
        // fields in the caller that handles the exception
        K::CallFunction | K::Call if has("EXCEPTIONS") => {
            out.extend_from_slice(&[
                ("sy-msgid", false),
                ("sy-msgty", false),
                ("sy-msgno", false),
                ("sy-msgv1", false),
                ("sy-msgv2", false),
                ("sy-msgv3", false),
                ("sy-msgv4", false),
            ]);
        }
        _ => {}
    }
    // CO, CN, CA, NA, CS, NS, CP and NP set sy-fdpos, true or not
    fn compares_strings(c: &m::Condition) -> bool {
        c.operator
            .as_deref()
            .is_some_and(|o| matches!(o, "CO" | "CN" | "CA" | "NA" | "CS" | "NS" | "CP" | "NP"))
            || c.children.iter().any(compares_strings)
    }
    if conditions.iter().any(compares_strings) && !out.iter().any(|(f, _)| *f == "sy-fdpos") {
        out.push(("sy-fdpos", true));
    }
    out
}

/// The position in the list being created, which output statements set.
const LIST_POSITION: &[(&str, bool)] = &[
    ("sy-colno", false),
    ("sy-linno", false),
    ("sy-pagno", false),
];

/// Whether a call sets `sy-subrc`: every method call sets it to 0 when the
/// method is called, the method may change it then; a form may set it.
fn call_sets_subrc(kind: m::CallKind) -> Option<bool> {
    match kind {
        m::CallKind::Method | m::CallKind::Constructor => Some(true),
        m::CallKind::Form => Some(false),
        _ => None,
    }
}

/// `RP-SET-DATA-INTERVAL infty begda endda` runs `CHECK begda <= endda`
/// (DBPNPMAC on the SAP_BASIS 7.50 system): the condition of its step.
fn interval_check(file: &File, s: &abap_syntax::Statement) -> Option<m::Condition> {
    let (name, used) = abap_syntax::sap_macro(file, s)?;
    if name != "RP-SET-DATA-INTERVAL" {
        return None;
    }
    let args = crate::hr::arguments(file, s, used);
    let operand = |arg: &[&abap_syntax::Token]| {
        let text = crate::hr::join(arg);
        let data = crate::hr::is_data(arg);
        m::Operand {
            kind: if data {
                m::OperandKind::Data
            } else {
                m::OperandKind::Literal
            },
            value: (!data).then(|| text.trim_matches(|c| c == '\'' || c == '`').to_string()),
            text,
        }
    };
    let (begda, endda) = (args.get(1)?, args.get(2)?);
    let (left, right) = (operand(begda), operand(endda));
    Some(m::Condition {
        kind: m::ConditionKind::Compare,
        text: format!("{} <= {}", left.text, right.text),
        children: Vec::new(),
        left: Some(left),
        operator: Some("<=".to_string()),
        right: Some(right),
        high: None,
        values: Vec::new(),
        negated: false,
        constant: None,
    })
}

/// What a macro of SAP reads and writes, see [`crate::hr::macro_access`].
fn macro_accesses(
    file: &File,
    s: &Statement,
    name: &str,
    used: usize,
    reads: &mut Vec<m::DataAccess>,
    writes: &mut Vec<m::DataAccess>,
) {
    use crate::hr;
    let Some(effect) = hr::macro_access(name) else {
        return;
    };
    let args = crate::hr::arguments(file, s, used);
    let access = |i: usize, kind: m::AccessKind, whole: bool| {
        let arg = args.get(i).filter(|a| hr::is_data(a))?;
        let path = hr::join(arg);
        let field = system_field(&path);
        let known = field.as_ref().and_then(|(_, f)| *f);
        Some(m::DataAccess {
            name: field
                .map(|(name, _)| name)
                .unwrap_or_else(|| arg[0].text.to_ascii_lowercase()),
            path,
            access: kind,
            scope: match known {
                Some(_) => m::DataScope::System,
                None => m::DataScope::Other,
            },
            whole,
            declared: false,
            implicit: false,
            data_type: known.map(data_type),
            sources: Vec::new(),
            from_entry: false,
            via: None,
            through: None,
            depends: None,
            position: m::Position {
                row: arg[0].start.row,
                col: arg[0].start.col,
            },
        })
    };
    reads.extend(
        effect
            .reads
            .iter()
            .filter_map(|i| access(*i, m::AccessKind::Read, false)),
    );
    writes.extend(
        effect
            .writes
            .iter()
            .filter_map(|(i, whole)| access(*i, m::AccessKind::Write, *whole)),
    );
    let at = start_of(&tokens(file, s));
    for set in effect.sets {
        // like `pnp-sw-found`, a field of the structure `pnp`
        let root = set.split('-').next().unwrap_or(set);
        let field = m::DataAccess {
            path: set.to_string(),
            ..implicit(root, at, false)
        };
        reads.push(m::DataAccess {
            access: m::AccessKind::Read,
            ..field.clone()
        });
        writes.push(field);
    }
}

fn operand(toks: &[&Token], e: &Expr) -> m::Operand {
    let text = text(toks, e.first, e.last);
    let mut value = None;
    let kind = match &e.kind {
        ExprKind::Literal => {
            value = literal_value(&text);
            m::OperandKind::Literal
        }
        ExprKind::Template(_) => m::OperandKind::Template,
        ExprKind::Chain(c) => {
            let call = matches!(c.links.last(), Some(Link::Method { .. }))
                || (c.links.is_empty() && matches!(c.head, Head::Call { .. }));
            if call {
                m::OperandKind::Call
            } else {
                m::OperandKind::Data
            }
        }
        ExprKind::Constructor(_) => m::OperandKind::Constructor,
        ExprKind::Unary { operand, .. } if matches!(operand.kind, ExprKind::Literal) => {
            value = Some(text.replace(' ', ""));
            m::OperandKind::Literal
        }
        ExprKind::Binary { .. } | ExprKind::Unary { .. } | ExprKind::Paren(_) => {
            m::OperandKind::Arithmetic
        }
        ExprKind::Component => m::OperandKind::Component,
    };
    m::Operand { kind, text, value }
}

fn literal_value(text: &str) -> Option<String> {
    let quoted = |q: char| {
        let inner = text.strip_prefix(q)?;
        let end = inner.rfind(q)?;
        Some(inner[..end].replace(&format!("{q}{q}"), &q.to_string()))
    };
    if text.starts_with('\'') {
        quoted('\'')
    } else if text.starts_with('`') {
        quoted('`')
    } else if text.starts_with('|') && text.ends_with('|') && text.len() >= 2 && !text.contains('{')
    {
        Some(text[1..text.len() - 1].to_string())
    } else if text.bytes().all(|b| b.is_ascii_digit()) {
        Some(text.to_string())
    } else {
        None
    }
}

fn condition(toks: &[&Token], c: &Cond) -> m::Condition {
    let mut out = m::Condition {
        kind: m::ConditionKind::Predicate,
        text: text(toks, c.first, c.last),
        children: Vec::new(),
        left: None,
        operator: None,
        right: None,
        high: None,
        values: Vec::new(),
        negated: false,
        constant: None,
    };
    match &c.kind {
        CondKind::And(all) | CondKind::Or(all) | CondKind::Equiv(all) => {
            out.kind = match c.kind {
                CondKind::And(_) => m::ConditionKind::And,
                CondKind::Or(_) => m::ConditionKind::Or,
                _ => m::ConditionKind::Equiv,
            };
            out.children = all.iter().map(|c| condition(toks, c)).collect();
        }
        CondKind::Not(inner) => {
            out.kind = m::ConditionKind::Not;
            out.children = vec![condition(toks, inner)];
        }
        CondKind::Paren(inner) => return condition(toks, inner),
        CondKind::Compare { left, op, right } => {
            out.kind = m::ConditionKind::Compare;
            out.left = Some(operand(toks, left));
            out.operator = Some(op.clone());
            out.right = Some(operand(toks, right));
        }
        CondKind::Is {
            operand: o,
            negated,
            predicate,
            class,
        } => {
            out.kind = m::ConditionKind::Is;
            out.left = Some(operand(toks, o));
            out.operator = Some(predicate.clone());
            out.negated = *negated;
            out.right = class.map(|p| m::Operand {
                kind: m::OperandKind::Data,
                text: text(toks, p, p),
                value: None,
            });
        }
        CondKind::In {
            operand: o,
            negated,
            values,
        } => {
            out.kind = m::ConditionKind::In;
            out.left = Some(operand(toks, o));
            out.operator = Some("IN".into());
            out.negated = *negated;
            out.values = values.iter().map(|v| operand(toks, v)).collect();
        }
        CondKind::Between {
            operand: o,
            negated,
            low,
            high,
        } => {
            out.kind = m::ConditionKind::Between;
            out.left = Some(operand(toks, o));
            out.operator = Some("BETWEEN".into());
            out.negated = *negated;
            out.right = Some(operand(toks, low));
            out.high = Some(operand(toks, high));
        }
        CondKind::Predicate(o) => {
            out.left = Some(operand(toks, o));
        }
    }
    out.constant = constant(&out, &HashMap::new());
    out
}

/// The value of a condition that reads no data: comparisons of literals and
/// of the constants `abap_true`, `abap_false` and `space`, and AND, OR, NOT
/// and EQUIV of such parts. Text literals are compared only for equality,
/// numbers also by size.
fn constant(c: &m::Condition, names: &HashMap<String, Fixed>) -> Option<bool> {
    use m::ConditionKind as C;
    let children = || c.children.iter().map(|c| c.constant);
    match c.kind {
        C::And if children().any(|v| v == Some(false)) => Some(false),
        C::And => children().all(|v| v == Some(true)).then_some(true),
        C::Or if children().any(|v| v == Some(true)) => Some(true),
        C::Or => children().all(|v| v == Some(false)).then_some(false),
        C::Not => c.children.first()?.constant.map(|v| !v),
        C::Equiv => {
            let mut values = children();
            let (a, b) = (values.next()??, values.next()??);
            Some(a == b)
        }
        C::Compare => {
            let (left, right) = (
                fixed_value(c.left.as_ref()?, names)?,
                fixed_value(c.right.as_ref()?, names)?,
            );
            let operator = c.operator.as_deref()?;
            let order = match (&left, &right) {
                (Fixed::Number(a), Fixed::Number(b)) => a.cmp(b),
                (Fixed::Text(a), Fixed::Text(b)) => {
                    // type c ignores trailing blanks
                    let equal = a.trim_end() == b.trim_end();
                    return match operator {
                        "=" | "EQ" => Some(equal),
                        "<>" | "NE" => Some(!equal),
                        _ => None,
                    };
                }
                _ => return None,
            };
            use std::cmp::Ordering::*;
            Some(match operator {
                "=" | "EQ" => order == Equal,
                "<>" | "NE" | "><" => order != Equal,
                "<" | "LT" => order == Less,
                ">" | "GT" => order == Greater,
                "<=" | "LE" | "=<" => order != Greater,
                ">=" | "GE" | "=>" => order != Less,
                _ => return None,
            })
        }
        C::Is if c.operator.as_deref() == Some("INITIAL") => {
            let initial = match fixed_value(c.left.as_ref()?, names)? {
                Fixed::Number(n) => n == 0,
                Fixed::Text(t) => t.trim_end().is_empty(),
                Fixed::Initial => true,
            };
            Some(initial != c.negated)
        }
        _ => None,
    }
}

/// Sets `constant` of `c` and its parts with the constants `names` too.
fn evaluate(c: &mut m::Condition, names: &HashMap<String, Fixed>) {
    for child in &mut c.children {
        evaluate(child, names);
    }
    c.constant = constant(c, names);
}

#[derive(Clone)]
enum Fixed {
    Number(i128),
    Text(String),
    /// `VALUE IS INITIAL`, of a type not known
    Initial,
}

/// The value of an operand that is fixed in the code: an integer or a text
/// literal of type c, one of the constants of type group ABAP, or one of the
/// constants `names` (`c_x`, `me->c_x`, `lcl=>c_x`).
fn fixed_value(o: &m::Operand, names: &HashMap<String, Fixed>) -> Option<Fixed> {
    match o.kind {
        m::OperandKind::Literal => {
            let value = o.value.as_deref()?;
            if o.text.starts_with('\'') {
                Some(Fixed::Text(value.to_string()))
            } else {
                value.parse().ok().map(Fixed::Number)
            }
        }
        m::OperandKind::Data => {
            let name = o.text.to_ascii_lowercase();
            match name.as_str() {
                "abap_true" => Some(Fixed::Text("X".into())),
                "abap_false" | "space" => Some(Fixed::Text(String::new())),
                _ => names
                    .get(name.strip_prefix("me->").unwrap_or(&name))
                    .cloned(),
            }
        }
        _ => None,
    }
}

/// The constants a procedure sees with a value fixed in the code, by lower
/// case name: those of the program, of its classes and interfaces
/// (`lcl=>c_x`, and plain in the methods of the class) and its own; data of
/// the procedure with the same name hides them.
fn fixed_constants(
    symbols: &m::FileSymbols,
    block: &m::BlockRef,
    hidden: &HashSet<String>,
) -> HashMap<String, Fixed> {
    let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    fn add<'d>(
        raw: &mut Vec<(String, &'d str)>,
        prefix: Option<&str>,
        decls: &'d [m::Declaration],
    ) {
        for d in decls
            .iter()
            .filter(|d| d.kind == m::DeclarationKind::Constant)
        {
            if let Some(v) = d.value.as_deref() {
                let name = d.name.to_ascii_lowercase();
                let key = match prefix {
                    Some(p) => format!("{}=>{name}", p.to_ascii_lowercase()),
                    None => name,
                };
                raw.push((key, v));
            }
        }
    }
    let mut raw: Vec<(String, &str)> = Vec::new();
    add(&mut raw, None, &symbols.declarations);
    let class = block.class.as_deref();
    for c in &symbols.classes {
        add(&mut raw, Some(&c.name), &c.attributes);
        if class.is_some_and(|k| eq(k, &c.name)) {
            add(&mut raw, None, &c.attributes);
        }
    }
    for i in &symbols.interfaces {
        add(&mut raw, Some(&i.name), &i.attributes);
    }
    raw.retain(|(k, _)| !hidden.contains(k));
    let routines = match block.kind.as_str() {
        "form" => &symbols.forms,
        "function_module" => &symbols.function_modules,
        _ => &Vec::new(),
    };
    let methods = symbols
        .classes
        .iter()
        .filter(|c| class.is_some_and(|k| eq(k, &c.name)))
        .filter_map(|c| c.implementation.as_ref())
        .flat_map(|i| &i.methods)
        .chain(
            symbols
                .orphan_implementations
                .iter()
                .filter(|o| class.is_some_and(|k| eq(k, &o.class)))
                .flat_map(|o| &o.implementation.methods),
        );
    let locals = routines
        .iter()
        .filter(|r| block.kind != "method" && eq(&r.name, &block.name))
        .map(|r| &r.locals)
        .chain(
            methods
                .filter(|mi| block.kind == "method" && eq(&mi.name, &block.name))
                .map(|mi| &mi.locals),
        );
    for l in locals {
        add(&mut raw, None, l);
    }
    let mut out: HashMap<String, Fixed> = HashMap::new();
    // a constant with the value of another one comes after it
    for _ in 0..2 {
        for (key, value) in &raw {
            let value = value.trim();
            let operand = m::Operand {
                kind: if literal_value(value).is_some() {
                    m::OperandKind::Literal
                } else {
                    m::OperandKind::Data
                },
                text: value.to_string(),
                value: literal_value(value),
            };
            let fixed = if value.eq_ignore_ascii_case("IS INITIAL") {
                Some(Fixed::Initial)
            } else {
                fixed_value(&operand, &out)
            };
            if let Some(f) = fixed {
                out.insert(key.clone(), f);
            }
        }
    }
    out
}

/// The steps of a procedure nested along its control structures.
fn tree(ctx: &Ctx, statements: &[usize]) -> Vec<m::Step> {
    let file = ctx.file;
    let mut root: Vec<m::Step> = Vec::new();
    let mut stack: Vec<(K, m::Step)> = Vec::new();

    fn attach(stack: &mut [(K, m::Step)], root: &mut Vec<m::Step>, step: m::Step) {
        match stack.last_mut() {
            Some((_, parent)) => parent.children.push(step),
            None => root.push(step),
        }
    }
    // closes the blocks from `pos` upwards
    fn close(stack: &mut Vec<(K, m::Step)>, root: &mut Vec<m::Step>, pos: usize) {
        while stack.len() > pos {
            let (_, step) = stack.pop().unwrap();
            attach(stack, root, step);
        }
    }

    for &i in statements {
        let kind = file.statements[i].kind;
        // the macros of SAP have no definition here: their call is the step
        if is_frame(kind) && abap_syntax::sap_macro(file, &file.statements[i]).is_none() {
            continue;
        }
        if closers().contains(&kind) {
            if let Some(pos) = stack.iter().rposition(|(k, _)| closes(kind, *k)) {
                close(&mut stack, &mut root, pos);
            }
            continue;
        }
        let step = step(ctx, i);
        match kind {
            K::ElseIf | K::Else | K::Catch | K::Cleanup => {
                let opener = |k: &K| match kind {
                    K::ElseIf | K::Else => matches!(k, K::If | K::ElseIf),
                    _ => matches!(k, K::Try | K::Catch | K::Cleanup),
                };
                if let Some(pos) = stack.iter().rposition(|(k, _)| opener(k)) {
                    close(&mut stack, &mut root, pos);
                }
                stack.push((kind, step));
            }
            K::When | K::WhenOthers | K::WhenType => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|(k, _)| matches!(k, K::Case | K::CaseType))
                {
                    close(&mut stack, &mut root, pos + 1);
                }
                stack.push((kind, step));
            }
            _ if opens(kind) => stack.push((kind, step)),
            _ => attach(&mut stack, &mut root, step),
        }
    }
    close(&mut stack, &mut root, 0);
    root
}

/// The conditions of WHEN: the CASE operand compared to the WHEN values.
fn case_conditions(steps: &mut [m::Step]) {
    for s in steps.iter_mut() {
        if kind_of(s) == K::Case {
            let operand = s
                .text
                .trim_end_matches(['.', ','])
                .split_once(' ')
                .map(|x| x.1);
            let operand = operand.unwrap_or_default().trim().to_string();
            for w in s.children.iter_mut().filter(|w| kind_of(w) == K::When) {
                let values = w.text.trim_end_matches(['.', ',']);
                let values = values.split_once(' ').map(|x| x.1).unwrap_or_default();
                let compares: Vec<m::Condition> = split_or(values)
                    .into_iter()
                    .map(|v| m::Condition {
                        kind: m::ConditionKind::Compare,
                        text: format!("{operand} = {v}"),
                        children: Vec::new(),
                        left: Some(m::Operand {
                            kind: m::OperandKind::Data,
                            text: operand.clone(),
                            value: None,
                        }),
                        operator: Some("=".into()),
                        right: Some(m::Operand {
                            kind: if literal_value(&v).is_some() {
                                m::OperandKind::Literal
                            } else {
                                m::OperandKind::Data
                            },
                            value: literal_value(&v),
                            text: v,
                        }),
                        high: None,
                        values: Vec::new(),
                        negated: false,
                        constant: None,
                    })
                    .collect();
                w.condition = match compares.len() {
                    0 => None,
                    1 => compares.into_iter().next(),
                    _ => Some(m::Condition {
                        kind: m::ConditionKind::Or,
                        text: compares
                            .iter()
                            .map(|c| c.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" OR "),
                        children: compares,
                        left: None,
                        operator: None,
                        right: None,
                        high: None,
                        values: Vec::new(),
                        negated: false,
                        constant: None,
                    }),
                };
            }
        }
        case_conditions(&mut s.children);
    }
}

/// `a OR 'b c' OR d` split at the OR outside of literals.
fn split_or(values: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let words: Vec<&str> = values.split(' ').collect();
    for w in words {
        if quote.is_none() && w.eq_ignore_ascii_case("OR") {
            out.push(std::mem::take(&mut current));
            continue;
        }
        for ch in w.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                None if ch == '\'' || ch == '`' => quote = Some(ch),
                _ => {}
            }
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(w);
    }
    out.push(current);
    out.retain(|v| !v.is_empty());
    out
}

// ----- field symbols and references ------------------------------------------

fn by_position(a: &&m::DataAccess, b: &&m::DataAccess) -> std::cmp::Ordering {
    (a.position.row, a.position.col).cmp(&(b.position.row, b.position.col))
}

/// The field symbol or data reference a step binds, and the data it binds
/// it to: `LOOP AT itab ASSIGNING <fs>`, `READ TABLE itab REFERENCE INTO lr`,
/// `ASSIGN x TO <fs>`, `GET REFERENCE OF x INTO lr`, `lr = REF #( x )`.
fn binding(s: &m::Step) -> Option<(&m::DataAccess, &m::DataAccess)> {
    let upper = s.text.to_ascii_uppercase();
    let own_reads = || {
        s.reads
            .iter()
            .filter(|r| r.via.is_none() && r.through.is_none())
    };
    let first_read = || own_reads().min_by(by_position);
    let assigning = upper.contains(" ASSIGNING ");
    match kind_of(s) {
        K::Loop | K::ReadTable | K::InsertInternal | K::Append | K::ModifyInternal | K::Collect
            if assigning || upper.contains(" REFERENCE INTO ") =>
        {
            let alias = s
                .writes
                .iter()
                .filter(|w| {
                    w.via.is_none()
                        && if assigning {
                            w.name.starts_with('<')
                        } else {
                            w.access == m::AccessKind::Write
                        }
                })
                .max_by(by_position)?;
            // the table: changed by INSERT and APPEND, read by READ TABLE
            let table = own_reads()
                .filter(|r| r.access == m::AccessKind::Change)
                .min_by(by_position)
                .or_else(first_read)?;
            Some((alias, table))
        }
        K::Assign if !upper.starts_with("ASSIGN (") => {
            let alias = s.writes.iter().find(|w| w.name.starts_with('<'))?;
            let target = match upper.find(" OF STRUCTURE ") {
                Some(i) => {
                    let word = upper[i + 14..].split_whitespace().next()?;
                    let root = word.split('-').next().unwrap_or(word);
                    own_reads().find(|r| r.name.eq_ignore_ascii_case(root))
                }
                None => first_read(),
            }?;
            Some((alias, target))
        }
        K::GetReference => Some((s.writes.first()?, first_read()?)),
        K::Move
            if upper
                .split_once('=')
                .is_some_and(|(_, r)| r.trim_start().starts_with("REF ")) =>
        {
            Some((s.writes.first()?, first_read()?))
        }
        _ => None,
    }
}

/// Field symbols and references with their scope.
type AliasScopes = HashMap<String, m::DataScope>;

/// Field symbols and references with what they may point to anywhere in a
/// procedure, for its callers.
type Aliases = HashMap<String, (m::DataScope, Vec<(String, m::DataScope)>)>;

/// Writes and reads of a name: where definitions of it reach.
type Reach = HashMap<(u32, String), (Vec<u32>, bool)>;

/// The field symbol or reference an access goes through, and whether it
/// dereferences a reference (`lr->x`, `lr->*`).
fn alias_of(a: &m::DataAccess, aliases: &AliasScopes) -> Option<(String, bool)> {
    if a.name.starts_with('<') && aliases.contains_key(&a.name) {
        return Some((a.name.clone(), false));
    }
    deref_root(a)
        .filter(|root| aliases.contains_key(root))
        .map(|root| (root, true))
}

/// `lr` of `lr->x` or `lr->*`.
fn deref_root(a: &m::DataAccess) -> Option<String> {
    if let Some((root, _)) = a.name.split_once("->") {
        return Some(root.to_string());
    }
    a.path
        .to_ascii_lowercase()
        .strip_prefix(a.name.as_str())
        .is_some_and(|rest| rest.starts_with("->"))
        .then(|| a.name.clone())
}

/// Reaching definitions of some names only: `defs` are the steps
/// defining a name, `uses` the steps asking where it comes from.
fn reaching(
    body: &[m::Step],
    flow: &[m::FlowEdge],
    defs: &HashMap<u32, Vec<String>>,
    uses: &HashMap<u32, Vec<String>>,
) -> Reach {
    let plain = |name: &String, access: m::AccessKind| m::DataAccess {
        name: name.clone(),
        path: name.clone(),
        access,
        scope: m::DataScope::Local,
        whole: access == m::AccessKind::Write,
        declared: false,
        implicit: false,
        data_type: None,
        sources: Vec::new(),
        from_entry: false,
        via: None,
        through: None,
        depends: None,
        position: m::Position { row: 0, col: 0 },
    };
    fn skeleton(
        steps: &[m::Step],
        f: &dyn Fn(u32) -> (Vec<m::DataAccess>, Vec<m::DataAccess>),
    ) -> Vec<m::Step> {
        steps
            .iter()
            .map(|s| {
                let (reads, writes) = f(s.id);
                m::Step {
                    id: s.id,
                    kind: s.kind.clone(),
                    text: String::new(),
                    span: s.span,
                    condition: None,
                    guards: Vec::new(),
                    reads,
                    writes,
                    tables: Vec::new(),
                    children: skeleton(&s.children, f),
                }
            })
            .collect()
    }
    let accesses = |id: u32| {
        let reads = uses
            .get(&id)
            .into_iter()
            .flatten()
            .map(|n| plain(n, m::AccessKind::Read))
            .collect();
        let writes = defs
            .get(&id)
            .into_iter()
            .flatten()
            .map(|n| plain(n, m::AccessKind::Write))
            .collect();
        (reads, writes)
    };
    let mut sk = skeleton(body, &accesses);
    data_flow(&mut sk, flow);
    let mut out = Reach::new();
    walk(&sk, &mut |s| {
        for r in &s.reads {
            out.insert((s.id, r.name.clone()), (r.sources.clone(), r.from_entry));
        }
    });
    out
}

/// Bindings of the steps: (alias, target, scope of the target).
type Bindings = HashMap<u32, Vec<(String, String, m::DataScope)>>;

/// What an alias points to at a step: the targets of the bindings reaching it.
fn resolve_at(
    alias: &str,
    step: u32,
    reach: &Reach,
    bindings: &Bindings,
    scopes: &AliasScopes,
    depth: u32,
) -> Vec<(String, m::DataScope)> {
    let Some((sources, _)) = reach.get(&(step, alias.to_string())) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for b in sources {
        for (a, t, ts) in bindings.get(b).into_iter().flatten() {
            if a != alias {
                continue;
            }
            let more = if scopes.contains_key(t) {
                if depth < 5 {
                    resolve_at(t, *b, reach, bindings, scopes, depth + 1)
                } else {
                    Vec::new()
                }
            } else {
                vec![(t.clone(), *ts)]
            };
            for x in more {
                if !out.contains(&x) {
                    out.push(x);
                }
            }
        }
    }
    out
}

/// Writes and reads through field symbols and data references become
/// accesses of the data they point to, as bound on the way to the step.
/// Binding a table to a field symbol does not change it. A write through a
/// reference parameter is a write of the parameter. Returns what each alias
/// may point to, for the callers.
fn aliases(
    body: &mut [m::Step],
    flow: &[m::FlowEdge],
    extra: &[Binding],
    parameters: &HashSet<String>,
) -> Aliases {
    let mut bindings: Bindings = HashMap::new();
    let mut scopes: AliasScopes = HashMap::new();
    walk(body, &mut |s| {
        if let Some((alias, target)) = binding(s) {
            bindings.entry(s.id).or_default().push((
                alias.name.clone(),
                target.name.clone(),
                target.scope,
            ));
            scopes.entry(alias.name.clone()).or_insert(alias.scope);
        }
        for (step, alias, target, scope) in extra.iter().filter(|b| b.0 == s.id) {
            let own = s.writes.iter().find(|w| w.name == *alias).map(|w| w.scope);
            scopes
                .entry(alias.clone())
                .or_insert(own.unwrap_or(m::DataScope::Local));
            bindings
                .entry(*step)
                .or_default()
                .push((alias.clone(), target.clone(), *scope));
        }
    });

    let reach = if scopes.is_empty() {
        Reach::new()
    } else {
        let defs: HashMap<u32, Vec<String>> = bindings
            .iter()
            .map(|(s, b)| (*s, b.iter().map(|x| x.0.clone()).collect()))
            .collect();
        let mut uses: HashMap<u32, Vec<String>> = HashMap::new();
        walk(body, &mut |s| {
            let u = uses.entry(s.id).or_default();
            for a in s.reads.iter().chain(&s.writes) {
                if let Some((alias, _)) = alias_of(a, &scopes) {
                    if !u.contains(&alias) {
                        u.push(alias);
                    }
                }
            }
            for (_, t, _) in bindings.get(&s.id).into_iter().flatten() {
                if scopes.contains_key(t) && !u.contains(t) {
                    u.push(t.clone());
                }
            }
        });
        reaching(body, flow, &defs, &uses)
    };

    let mut union: Aliases = HashMap::new();
    walk_mut(body, &mut |s| {
        let bound: Vec<(String, String, m::DataScope)> =
            bindings.get(&s.id).cloned().unwrap_or_default();
        for (a, t, ts) in &bound {
            // for the callers: what it points to after this step
            let targets = if scopes.contains_key(t) {
                resolve_at(t, s.id, &reach, &bindings, &scopes, 1)
            } else {
                vec![(t.clone(), *ts)]
            };
            let e = union.entry(a.clone()).or_insert_with(|| {
                (
                    scopes.get(a).copied().unwrap_or(m::DataScope::Local),
                    Vec::new(),
                )
            });
            for x in targets {
                if !e.1.contains(&x) {
                    e.1.push(x);
                }
            }
        }
        if let Some((_, table, _)) = bound.first() {
            if matches!(kind_of(s), K::Loop | K::ReadTable) {
                s.writes
                    .retain(|w| w.name != *table || w.access != m::AccessKind::Change);
                for r in s.reads.iter_mut().filter(|r| r.name == *table) {
                    r.access = m::AccessKind::Read;
                }
            }
        }
        let id = s.id;
        let through =
            |a: &m::DataAccess, alias: &str, (name, scope): (String, m::DataScope)| m::DataAccess {
                name,
                scope,
                path: a.path.clone(),
                access: a.access,
                whole: false,
                declared: false,
                implicit: false,
                data_type: a.data_type.clone(),
                sources: Vec::new(),
                from_entry: false,
                via: a.via.clone(),
                through: Some(alias.to_string()),
                depends: a.depends.clone(),
                position: a.position,
            };
        let root = |a: &m::DataAccess, alias: &str| m::DataAccess {
            name: alias.to_string(),
            scope: scopes.get(alias).copied().unwrap_or(m::DataScope::Local),
            path: alias.to_string(),
            access: m::AccessKind::Read,
            whole: false,
            declared: false,
            implicit: false,
            data_type: None,
            sources: Vec::new(),
            from_entry: false,
            via: None,
            through: None,
            depends: None,
            position: a.position,
        };
        let targets = |alias: &str| resolve_at(alias, id, &reach, &bindings, &scopes, 0);
        // through a reference parameter: `ir->*` is the parameter, `io->x`
        // the attribute of the object passed
        let parameter = |a: &m::DataAccess| {
            deref_root(a)
                .filter(|r| parameters.contains(r))
                .map(|r| m::DataAccess {
                    scope: if a.name == r {
                        m::DataScope::Parameter
                    } else {
                        a.scope
                    },
                    whole: false,
                    through: Some(r),
                    ..a.clone()
                })
        };
        let mut writes = Vec::new();
        let mut reads = Vec::new();
        for w in std::mem::take(&mut s.writes) {
            let Some((alias, deref)) = alias_of(&w, &scopes) else {
                if let Some(p) = parameter(&w) {
                    writes.push(p);
                } else if w.path.contains("->") && !w.name.contains("->") {
                    // `lr->* = x` with an unknown target does not replace `lr`
                    writes.push(m::DataAccess { whole: false, ..w });
                } else {
                    writes.push(w);
                }
                continue;
            };
            if !deref && bound.iter().any(|(a, _, _)| *a == alias) {
                // the binding itself
                writes.push(w);
                continue;
            }
            for t in targets(&alias) {
                writes.push(through(&w, &alias, t));
            }
            if deref {
                reads.push(root(&w, &alias));
            } else {
                writes.push(w);
            }
        }
        for r in std::mem::take(&mut s.reads) {
            let Some((alias, deref)) = alias_of(&r, &scopes) else {
                reads.push(parameter(&r).unwrap_or(r));
                continue;
            };
            for t in targets(&alias) {
                reads.push(through(&r, &alias, t));
            }
            reads.push(if deref { root(&r, &alias) } else { r });
        }
        dedup_accesses(&mut writes);
        dedup_accesses(&mut reads);
        s.writes = writes;
        s.reads = reads;
    });
    union
}

/// Keeps the first of the accesses to the same operand: `ls-a` and `ls-b`
/// are two, `ls-a` and `LS-A` one.
fn dedup_accesses(list: &mut Vec<m::DataAccess>) {
    let mut seen = HashSet::new();
    list.retain(|a| {
        seen.insert((
            a.name.clone(),
            a.path.to_ascii_lowercase(),
            a.through.clone(),
            a.access,
        ))
    });
}

// ----- guards ----------------------------------------------------------------

fn guard_of(step: &m::Step, negated: bool) -> Option<m::Guard> {
    step.condition.as_ref().map(|c| m::Guard {
        statement: step.id,
        negated,
        text: c.text.clone(),
        any: Vec::new(),
        subrc: Vec::new(),
        constant: c.constant.map(|v| v != negated),
    })
}

/// Fills `subrc` of the guards checking `sy-subrc`: the statements whose
/// value the condition reads, after the data flow. A WHEN reads it through
/// its CASE.
fn guard_subrc(body: &mut [m::Step]) {
    let mut set_by: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut case_of: HashMap<u32, u32> = HashMap::new();
    walk(body, &mut |s| {
        let sources: BTreeSet<u32> = s
            .reads
            .iter()
            .filter(|r| r.name == "sy-subrc")
            .flat_map(|r| r.sources.iter().copied())
            .collect();
        if !sources.is_empty() {
            set_by.insert(s.id, sources.into_iter().collect());
        }
        if matches!(kind_of(s), K::Case) {
            for w in &s.children {
                case_of.insert(w.id, s.id);
            }
        }
    });
    if set_by.is_empty() {
        return;
    }
    walk_mut(body, &mut |s| {
        let guards = s.guards.iter_mut();
        for g in guards.flat_map(|g| {
            if g.any.is_empty() {
                std::slice::from_mut(g)
            } else {
                &mut g.any[..]
            }
        }) {
            let checked = set_by
                .get(&g.statement)
                .or_else(|| case_of.get(&g.statement).and_then(|c| set_by.get(c)));
            if let Some(ids) = checked {
                g.subrc = ids.clone();
            }
        }
    });
}

/// A branch of an IF, CASE or the like.
struct Branch {
    /// holds when the branch runs and none before it did; none for ELSE and
    /// WHEN OTHERS, or where the condition is not known
    condition: Option<m::Guard>,
    /// ELSE or WHEN OTHERS
    otherwise: bool,
    /// what holds when the branch reaches its end; none when it never does
    end: Option<Vec<m::Guard>>,
}

/// At least one of the conditions holds.
fn any_of(statement: u32, mut any: Vec<m::Guard>) -> m::Guard {
    if any.len() == 1 {
        return any.remove(0);
    }
    let constant = if any.iter().any(|g| g.constant == Some(true)) {
        Some(true)
    } else if any.iter().all(|g| g.constant == Some(false)) {
        Some(false)
    } else {
        None
    };
    let texts: Vec<String> = any
        .iter()
        .map(|g| {
            if g.negated {
                format!("NOT ( {} )", g.text)
            } else if has_word(&g.text, &["AND", "EQUIV"]) {
                format!("( {} )", g.text)
            } else {
                g.text.clone()
            }
        })
        .collect();
    m::Guard {
        statement,
        negated: false,
        text: texts.join(" OR "),
        any,
        subrc: Vec::new(),
        constant,
    }
}

/// Whether a condition has one of the words outside of its literals.
pub(crate) fn has_word(text: &str, words: &[&str]) -> bool {
    let mut quote: Option<char> = None;
    text.split_whitespace().any(|w| {
        let outside = quote.is_none();
        for ch in w.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                None if matches!(ch, '\'' | '`') => quote = Some(ch),
                _ => {}
            }
        }
        outside && words.iter().any(|x| w.eq_ignore_ascii_case(x))
    })
}

/// What holds after an IF, CASE or the like, given its branches; none when
/// each of them leaves the block. `exclusive`: at most one of the conditions
/// can hold, as with the values of a CASE.
fn after_branches(statement: u32, branches: Vec<Branch>, exclusive: bool) -> Option<Vec<m::Guard>> {
    if branches.iter().all(|b| b.end.is_none()) && branches.iter().any(|b| b.otherwise) {
        return None;
    }
    // the only branch that may go on is the one that ran
    let only = branches.iter().any(|b| b.otherwise)
        && branches.iter().filter(|b| b.end.is_some()).count() == 1;
    // the conditions of the branches so far that may go on; none when one of
    // them is not known. A branch that left needs no mention: that its
    // condition was false is a guard of its own
    let mut staying: Option<Vec<m::Guard>> = Some(Vec::new());
    let mut left: Vec<m::Guard> = Vec::new();
    let mut inner: Vec<m::Guard> = Vec::new();
    for b in branches {
        // one of these holds unless the branch ran
        let not_run: Option<Vec<m::Guard>> = match &b.condition {
            _ if only && b.end.is_some() => Some(Vec::new()),
            _ if b.otherwise => staying.clone(),
            None => None,
            Some(c) => {
                let mut not = c.clone();
                not.negated = !not.negated;
                not.constant = not.constant.map(|v| !v);
                if exclusive {
                    Some(vec![not])
                } else {
                    staying.clone().map(|mut s| {
                        s.push(not);
                        s
                    })
                }
            }
        };
        match (&b.end, not_run) {
            (None, Some(any)) => {
                // one of the other values: says more than which it is not
                if exclusive && b.otherwise {
                    left.clear();
                }
                left.push(any_of(statement, any));
            }
            (Some(end), Some(any)) => {
                for g in end {
                    let mut any = any.clone();
                    if g.any.is_empty() {
                        any.push(g.clone());
                    } else {
                        any.extend(g.any.iter().cloned());
                    }
                    inner.push(any_of(statement, any));
                }
            }
            (_, None) => {}
        }
        if b.end.is_some() {
            staying = match (staying, b.condition) {
                (Some(mut s), Some(c)) => {
                    s.push(c);
                    Some(s)
                }
                _ => None,
            };
        }
    }
    left.extend(inner);
    Some(left)
}

/// Fills the guards of the steps, given the guards of their block; returns
/// what else holds when the end of the block is reached, none when it never
/// is.
fn guards(steps: &mut [m::Step], outer: &[m::Guard]) -> Option<Vec<m::Guard>> {
    // guards from CHECK and early exits for the following steps
    let mut pending: Vec<m::Guard> = Vec::new();
    let mut reached = true;
    let mut i = 0;
    while i < steps.len() {
        let base: Vec<m::Guard> = outer.iter().chain(&pending).cloned().collect();
        let kind = kind_of(&steps[i]);
        let id = steps[i].id;
        let mut end = i + 1;
        let after = match kind {
            K::If => {
                while end < steps.len() && matches!(kind_of(&steps[end]), K::ElseIf | K::Else) {
                    end += 1;
                }
                let branches = branches(&mut steps[i..end], &base);
                after_branches(id, branches, false)
            }
            K::Case | K::CaseType => {
                steps[i].guards = base.clone();
                let branches = branches(&mut steps[i].children, &base);
                after_branches(id, branches, kind == K::Case)
            }
            K::Try => {
                steps[i].guards = base.clone();
                let body = guards(&mut steps[i].children, &base);
                // what holds after each CATCH that goes on
                let mut caught: Vec<Vec<m::Guard>> = Vec::new();
                while end < steps.len() && matches!(kind_of(&steps[end]), K::Catch | K::Cleanup) {
                    let s = &mut steps[end];
                    s.guards = base.clone();
                    let catch = kind_of(s) == K::Catch;
                    let condition = guard_of(s, false).filter(|_| catch);
                    let mut inner = base.clone();
                    inner.extend(condition.clone());
                    if let Some(after) = guards(&mut s.children, &inner).filter(|_| catch) {
                        caught.push(condition.into_iter().chain(after).collect());
                    }
                    end += 1;
                }
                match (body, caught.len()) {
                    (body, 0) => body,
                    (None, 1) => caught.pop(),
                    // the TRY block may have ended anywhere
                    _ => Some(Vec::new()),
                }
            }
            // the body may run
            K::At | K::OnChange => {
                let branches = branches(&mut steps[i..end], &base);
                after_branches(id, branches, false)
            }
            _ => {
                steps[i].guards = base.clone();
                let mut inner = base;
                if matches!(kind, K::While | K::Loop) {
                    inner.extend(guard_of(&steps[i], false));
                }
                let body = guards(&mut steps[i].children, &inner);
                match kind {
                    K::Check => Some(guard_of(&steps[i], false).into_iter().collect()),
                    K::TestSeam => body,
                    _ if leaves(&steps[i]) => None,
                    _ => Some(Vec::new()),
                }
            }
        };
        match after {
            Some(g) => pending.extend(g),
            None => reached = false,
        }
        i = end;
    }
    reached.then_some(pending)
}

/// The branches of an IF or CASE, their guards filled.
fn branches(steps: &mut [m::Step], base: &[m::Guard]) -> Vec<Branch> {
    let mut prior: Vec<m::Guard> = Vec::new();
    let mut out = Vec::new();
    for b in steps {
        b.guards = base.iter().chain(&prior).cloned().collect();
        let mut inner = b.guards.clone();
        inner.extend(guard_of(b, false));
        let end = guards(&mut b.children, &inner);
        prior.extend(guard_of(b, true));
        out.push(Branch {
            condition: guard_of(b, false),
            otherwise: matches!(kind_of(b), K::Else | K::WhenOthers),
            end,
        });
    }
    out
}

// ----- control flow ----------------------------------------------------------

/// A step, or `None` for the entry or exit of the procedure.
type Node = Option<u32>;

struct Flow {
    edges: Vec<m::FlowEdge>,
}

#[derive(Clone, Default)]
struct Scope {
    /// where CONTINUE and a failing CHECK go
    loop_head: Option<u32>,
    /// where EXIT goes
    loop_exit: Option<Node>,
    /// CATCH steps of the enclosing TRY blocks
    catches: Vec<u32>,
}

impl Flow {
    fn edge(&mut self, from: Node, to: Node, label: Option<&str>) {
        let e = m::FlowEdge {
            from,
            to,
            label: label.map(str::to_string),
        };
        if !self.edges.contains(&e) {
            self.edges.push(e);
        }
    }

    /// Edges of a sequence of steps continuing at `follow`; returns where
    /// the sequence starts.
    fn sequence(&mut self, steps: &[m::Step], follow: Node, scope: &Scope) -> Node {
        // units: IF with its ELSEIFs and ELSE, TRY with its CATCHes
        let mut units: Vec<&[m::Step]> = Vec::new();
        let mut i = 0;
        while i < steps.len() {
            let kind = kind_of(&steps[i]);
            let mut end = i + 1;
            let follows = |k: K| match kind {
                K::If => matches!(k, K::ElseIf | K::Else),
                K::Try => matches!(k, K::Catch | K::Cleanup),
                _ => false,
            };
            while end < steps.len() && follows(kind_of(&steps[end])) {
                end += 1;
            }
            units.push(&steps[i..end]);
            i = end;
        }
        let mut next = follow;
        for unit in units.into_iter().rev() {
            next = self.unit(unit, next, scope);
        }
        next
    }

    fn unit(&mut self, unit: &[m::Step], follow: Node, scope: &Scope) -> Node {
        let s = &unit[0];
        let id = Some(s.id);
        let kind = kind_of(s);
        for c in &scope.catches {
            if !matches!(kind, K::Try) {
                self.edge(id, Some(*c), Some("exception"));
            }
        }
        match kind {
            K::If => {
                let mut on_false = follow;
                for b in unit.iter().rev() {
                    let body = self.sequence(&b.children, follow, scope);
                    if kind_of(b) == K::Else {
                        self.edge(Some(b.id), body, None);
                    } else {
                        self.edge(Some(b.id), body, Some("true"));
                        self.edge(Some(b.id), on_false, Some("false"));
                    }
                    on_false = Some(b.id);
                }
            }
            K::Try => {
                let mut inner = scope.clone();
                for c in &unit[1..] {
                    if kind_of(c) == K::Catch {
                        inner.catches.push(c.id);
                        let body = self.sequence(&c.children, follow, scope);
                        self.edge(Some(c.id), body, None);
                    } else {
                        let body = self.sequence(&c.children, None, scope);
                        self.edge(Some(c.id), body, None);
                    }
                }
                let body = self.sequence(&s.children, follow, &inner);
                self.edge(id, body, None);
                for c in &unit[1..] {
                    self.edge(id, Some(c.id), Some("exception"));
                }
            }
            K::Case | K::CaseType => {
                let mut others = false;
                for w in &s.children {
                    others |= kind_of(w) == K::WhenOthers;
                    let body = self.sequence(&w.children, follow, scope);
                    self.edge(id, Some(w.id), Some("when"));
                    self.edge(Some(w.id), body, None);
                }
                if !others {
                    self.edge(id, follow, Some("other"));
                }
            }
            k if is_loop(k) => {
                let inner = Scope {
                    loop_head: Some(s.id),
                    loop_exit: Some(follow),
                    catches: scope.catches.clone(),
                };
                let body = self.sequence(&s.children, id, &inner);
                self.edge(id, body, Some("iterate"));
                self.edge(id, follow, Some("done"));
            }
            K::Leave if !leaves(s) => self.edge(id, follow, None),
            K::Return | K::Leave | K::Stop | K::Reject => self.edge(id, None, None),
            K::Exit => self.edge(id, scope.loop_exit.unwrap_or(None), None),
            K::Continue => self.edge(id, scope.loop_head, None),
            K::Check => {
                self.edge(id, follow, Some("true"));
                self.edge(id, scope.loop_head, Some("false"));
            }
            K::Raise => {
                if scope.catches.is_empty() {
                    self.edge(id, None, Some("exception"));
                }
            }
            _ if !s.children.is_empty() => {
                // AT NEW, ON CHANGE OF, TEST-SEAM ...: the body may run
                let body = self.sequence(&s.children, follow, scope);
                self.edge(id, body, Some("true"));
                self.edge(id, follow, Some("false"));
            }
            _ => self.edge(id, follow, None),
        }
        id
    }
}

fn flow(body: &[m::Step]) -> Vec<m::FlowEdge> {
    let mut f = Flow { edges: Vec::new() };
    let entry = f.sequence(body, None, &Scope::default());
    f.edge(None, entry, None);
    f.edges
}

// ----- data flow -------------------------------------------------------------

struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Self {
        Bits(vec![0; n.div_ceil(64)])
    }
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn get(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
}

/// Reaching definitions: fills `sources` and `from_entry` of the reads.
fn data_flow(body: &mut [m::Step], edges: &[m::FlowEdge]) {
    // definitions: (step, name); u32::MAX is the entry
    const ENTRY: u32 = u32::MAX;
    let mut defs: Vec<(u32, String)> = Vec::new();
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut steps: Vec<u32> = Vec::new();
    walk(body, &mut |s| {
        steps.push(s.id);
        for a in s.reads.iter().chain(&s.writes) {
            names.insert(a.name.clone());
        }
        let mut written: Vec<&str> = s.writes.iter().map(|w| w.name.as_str()).collect();
        written.sort();
        written.dedup();
        for w in written {
            defs.push((s.id, w.to_string()));
        }
    });
    for n in &names {
        defs.push((ENTRY, n.clone()));
    }
    let n = defs.len();
    let mut defs_of: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, (_, name)) in defs.iter().enumerate() {
        defs_of.entry(name.as_str()).or_default().push(i);
    }
    let index: HashMap<u32, usize> = steps.iter().enumerate().map(|(i, s)| (*s, i)).collect();

    // gen and kill per step
    let mut gen: Vec<Bits> = steps.iter().map(|_| Bits::new(n)).collect();
    let mut kill: Vec<Bits> = steps.iter().map(|_| Bits::new(n)).collect();
    walk(body, &mut |s| {
        let k = index[&s.id];
        for w in &s.writes {
            let mine = defs_of[w.name.as_str()]
                .iter()
                .copied()
                .find(|d| defs[*d].0 == s.id);
            if let Some(d) = mine {
                gen[k].set(d);
            }
            if w.whole {
                for d in &defs_of[w.name.as_str()] {
                    if defs[*d].0 != s.id {
                        kill[k].set(*d);
                    }
                }
            }
        }
    });

    let mut entry = Bits::new(n);
    for (i, (s, _)) in defs.iter().enumerate() {
        if *s == ENTRY {
            entry.set(i);
        }
    }
    let mut preds: Vec<Vec<Option<usize>>> = vec![Vec::new(); steps.len()];
    for e in edges {
        let Some(to) = e.to.and_then(|t| index.get(&t)) else {
            continue;
        };
        let from = match e.from {
            None => None,
            Some(f) => match index.get(&f) {
                Some(i) => Some(*i),
                None => continue,
            },
        };
        preds[*to].push(from);
    }

    // Loops give their counter back: behind the loop sy-tabix (LOOP AT)
    // and sy-index (DO, WHILE) have the value from before it. LOOP AT sets
    // sy-subrc when the loop is left, not on entry.
    let mask = |name: &str| {
        let mut b = Bits::new(n);
        for d in defs_of.get(name).into_iter().flatten() {
            b.set(*d);
        }
        b
    };
    let mut loops: HashMap<usize, LoopFields> = HashMap::new();
    let mut within: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut enclosing: Vec<usize> = Vec::new();
    collect_loops(body, &index, &mut enclosing, &mut within, &mut |s, k| {
        let counter = match kind_of(s) {
            K::Loop => "sy-tabix",
            K::Do | K::While => "sy-index",
            _ => return,
        };
        if !s.writes.iter().any(|w| w.name == counter) {
            return;
        }
        let subrc = (kind_of(s) == K::Loop)
            .then(|| {
                defs_of
                    .get("sy-subrc")
                    .into_iter()
                    .flatten()
                    .copied()
                    .find(|d| defs[*d].0 == s.id)
            })
            .flatten();
        loops.insert(
            k,
            LoopFields {
                counter: mask(counter),
                subrc,
            },
        );
    });
    let subrc_mask = mask("sy-subrc");
    let inside = |step: usize, l: usize| within.get(&step).is_some_and(|ls| ls.contains(&l));
    // how each edge passes definitions: as they are, into the body of a
    // loop, or out of loops (innermost first)
    let mut kinds: Vec<Vec<Pass>> = vec![Vec::new(); steps.len()];
    for (to, ps) in preds.iter().enumerate() {
        for p in ps {
            let pass = match p {
                None => Pass::Plain,
                Some(f) => {
                    let mut left: Vec<usize> = within
                        .get(f)
                        .into_iter()
                        .flatten()
                        .rev()
                        .copied()
                        .filter(|l| loops.contains_key(l) && !inside(to, *l) && to != *l)
                        .collect();
                    if loops.contains_key(f) {
                        if inside(to, *f) {
                            Pass::Into(*f)
                        } else {
                            left.insert(0, *f);
                            Pass::Out(left)
                        }
                    } else if left.is_empty() {
                        Pass::Plain
                    } else {
                        Pass::Out(left)
                    }
                }
            };
            kinds[to].push(pass);
        }
    }
    let replace = |v: &mut [u64], m: &Bits, with: &[u64]| {
        for ((a, m), w) in v.iter_mut().zip(&m.0).zip(with) {
            *a = (*a & !m) | (w & m);
        }
    };

    let words = n.div_ceil(64);
    let mut ins: Vec<Bits> = steps.iter().map(|_| Bits::new(n)).collect();
    let mut outs: Vec<Bits> = steps.iter().map(|_| Bits::new(n)).collect();
    // definitions reaching a loop from outside it
    let mut before: HashMap<usize, Vec<u64>> = HashMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for k in 0..steps.len() {
            let mut input = vec![0u64; words];
            let mut outside = vec![0u64; words];
            for (p, pass) in preds[k].iter().zip(&kinds[k]) {
                let mut src = match p {
                    None => entry.0.clone(),
                    Some(p) => outs[*p].0.clone(),
                };
                match pass {
                    Pass::Plain => {}
                    Pass::Into(l) => {
                        if loops[l].subrc.is_some() {
                            replace(&mut src, &subrc_mask, &ins[*l].0);
                        }
                    }
                    Pass::Out(left) => {
                        for l in left {
                            let f = &loops[l];
                            match before.get(l) {
                                Some(b) => replace(&mut src, &f.counter, b),
                                None => replace(&mut src, &f.counter, &vec![0u64; words]),
                            }
                            if let (Some(d), true) = (f.subrc, *p != Some(*l)) {
                                let mut set = Bits::new(n);
                                set.set(d);
                                replace(&mut src, &subrc_mask, &set.0);
                            }
                        }
                    }
                }
                if loops.contains_key(&k) && !p.is_some_and(|p| inside(p, k) || p == k) {
                    for (a, b) in outside.iter_mut().zip(&src) {
                        *a |= b;
                    }
                }
                for (a, b) in input.iter_mut().zip(&src) {
                    *a |= b;
                }
            }
            if loops.contains_key(&k) && before.get(&k) != Some(&outside) {
                before.insert(k, outside);
                changed = true;
            }
            let output: Vec<u64> = input
                .iter()
                .zip(&gen[k].0)
                .zip(&kill[k].0)
                .map(|((i, g), k)| g | (i & !k))
                .collect();
            if output != outs[k].0 {
                outs[k].0 = output;
                changed = true;
            }
            ins[k].0 = input;
        }
    }

    walk_mut(body, &mut |s| {
        let k = index[&s.id];
        for r in &mut s.reads {
            let mut sources = BTreeSet::new();
            for d in defs_of.get(r.name.as_str()).into_iter().flatten() {
                if ins[k].get(*d) {
                    match defs[*d].0 {
                        ENTRY => r.from_entry = true,
                        step => {
                            sources.insert(step);
                        }
                    }
                }
            }
            r.sources = sources.into_iter().collect();
        }
    });
}

/// The system fields a loop gives back when it is left.
struct LoopFields {
    /// the definitions of its counter
    counter: Bits,
    /// its own definition of sy-subrc, for LOOP AT
    subrc: Option<usize>,
}

/// How an edge of the control flow passes definitions on.
#[derive(Clone)]
enum Pass {
    Plain,
    /// from a loop into its body
    Into(usize),
    /// out of these loops, innermost first
    Out(Vec<usize>),
}

/// The loops each step is in, outermost first, by index; `found` sees each
/// step with its index.
fn collect_loops(
    steps: &[m::Step],
    index: &HashMap<u32, usize>,
    enclosing: &mut Vec<usize>,
    within: &mut HashMap<usize, Vec<usize>>,
    found: &mut dyn FnMut(&m::Step, usize),
) {
    for s in steps {
        let k = index[&s.id];
        within.insert(k, enclosing.clone());
        found(s, k);
        let looped = is_loop(kind_of(s));
        if looped {
            enclosing.push(k);
        }
        collect_loops(&s.children, index, enclosing, within, found);
        if looped {
            enclosing.pop();
        }
    }
}

/// Non-local data and database tables written, and the inputs and tables
/// read that the written values depend on.
fn effects(body: &[m::Step]) -> Vec<m::Effect> {
    let mut by_id: HashMap<u32, &m::Step> = HashMap::new();
    // WHEN steps depend on the operand of their CASE
    let mut case_of: HashMap<u32, u32> = HashMap::new();
    walk(body, &mut |s| {
        by_id.insert(s.id, s);
        if matches!(kind_of(s), K::Case | K::CaseType) {
            for w in &s.children {
                case_of.insert(w.id, s.id);
            }
        }
    });
    // what the value of `var` written by a step depends on; without a
    // variable, e.g. for a condition, everything the step reads. `seen` is
    // shared by the statements of one effect: their results are joined, so
    // a step reached from an earlier statement adds nothing new
    let inputs_of = |start: u32,
                     var: &str,
                     seen: &mut HashSet<(u32, String)>,
                     inputs: &mut BTreeSet<String>,
                     tables: &mut BTreeSet<String>| {
        let mut todo: Vec<(u32, String)> = vec![(start, var.to_string())];
        while let Some((id, var)) = todo.pop() {
            if !seen.insert((id, var.clone())) {
                continue;
            }
            let Some(s) = by_id.get(&id) else { continue };
            // written only through calls: what it depends on there
            let through_calls: Vec<&m::Dependency> = s
                .writes
                .iter()
                .filter(|w| !var.is_empty() && w.name == var)
                .map(|w| w.depends.as_ref())
                .chain(
                    s.tables
                        .iter()
                        .filter(|t| {
                            !var.is_empty() && t.name == var && t.access == m::AccessKind::Write
                        })
                        .map(|t| t.depends.as_ref()),
                )
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default();
            let narrow = !through_calls.is_empty();
            let arguments = through_calls.iter().any(|d| d.arguments);
            for d in &through_calls {
                tables.extend(d.tables.iter().cloned());
            }
            for r in &s.reads {
                // the reference `lo` of `lo->x` decides which object it is
                let relevant = !narrow
                    || (arguments && r.via.is_none())
                    || through_calls.iter().any(|d| d.reads.contains(&r.name))
                    || var
                        .strip_prefix(r.name.as_str())
                        .is_some_and(|rest| rest.starts_with("->"));
                if !relevant {
                    continue;
                }
                // system fields come from the runtime, not from callers
                if r.from_entry && !matches!(r.scope, m::DataScope::Local | m::DataScope::System) {
                    inputs.insert(r.name.clone());
                }
                todo.extend(r.sources.iter().map(|src| (*src, r.name.clone())));
            }
            if !narrow {
                for t in &s.tables {
                    if t.access == m::AccessKind::Read {
                        tables.insert(t.name.clone());
                    }
                }
            }
            // the conditions deciding whether the step runs
            for g in &s.guards {
                if g.any.is_empty() {
                    todo.push((g.statement, String::new()));
                }
                todo.extend(g.any.iter().map(|g| (g.statement, String::new())));
            }
            todo.extend(case_of.get(&id).map(|c| (*c, String::new())));
        }
    };

    let mut out: BTreeMap<String, m::Effect> = BTreeMap::new();
    let mut add = |name: &str, scope: m::DataScope, id: u32, via: Option<&m::BlockRef>| {
        let e = out.entry(name.to_string()).or_insert_with(|| m::Effect {
            name: name.to_string(),
            scope,
            statements: Vec::new(),
            inputs: Vec::new(),
            tables: Vec::new(),
            via: Vec::new(),
        });
        if !e.statements.contains(&id) {
            e.statements.push(id);
        }
        if let Some(v) = via {
            if !e.via.contains(v) {
                e.via.push(v.clone());
            }
        }
    };
    walk(body, &mut |s| {
        for w in &s.writes {
            // `sy-subrc` set by a statement, or `pnp-sw-found` by a macro of
            // SAP, are for the checks that follow
            let undeclared =
                w.implicit && matches!(w.scope, m::DataScope::Other | m::DataScope::System);
            // a start value is no effect, DATA(x) = ... of global data is
            let start = w.declared && !declares_inline(w);
            if w.scope != m::DataScope::Local && !start && !undeclared {
                add(&w.name, w.scope, s.id, w.via.as_ref());
            }
        }
        for t in &s.tables {
            if t.access == m::AccessKind::Write {
                let scope = match t.store {
                    Some(_) => m::DataScope::External,
                    None => m::DataScope::Database,
                };
                add(&t.name, scope, s.id, t.via.as_ref());
            }
        }
    });
    for e in out.values_mut() {
        let mut inputs = BTreeSet::new();
        let mut tables = BTreeSet::new();
        let mut seen = HashSet::new();
        for s in &e.statements {
            inputs_of(*s, &e.name, &mut seen, &mut inputs, &mut tables);
        }
        e.inputs = inputs.into_iter().collect();
        e.tables = tables.into_iter().collect();
    }
    out.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_that_are_constants() {
        let l = crate::logic(
            "INTERFACE lif.
  CONSTANTS c_i TYPE i VALUE 1.
ENDINTERFACE.
CLASS lcl_top DEFINITION.
  PUBLIC SECTION.
    CONSTANTS: BEGIN OF gc_s, a TYPE i VALUE 1, END OF gc_s.
    CONSTANTS c_top TYPE i VALUE 2.
    CLASS-DATA gv_static TYPE i.
ENDCLASS.
CLASS lcl DEFINITION INHERITING FROM lcl_top.
  PUBLIC SECTION.
    INTERFACES lif.
    METHODS run IMPORTING c_own TYPE i.
    CONSTANTS c_own TYPE i VALUE 3.
    DATA: mo TYPE REF TO lcl_top, mv TYPE i.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD run.
    mv = c_own + c_top + lif~c_i + lif=>c_i + gc_s-a + lcl_top=>c_top
       + mo->c_top + mo->gv_static + lcl_top=>gv_static + zcl_other=>c_x.
  ENDMETHOD.
ENDCLASS.",
        );
        let p = procedure(&l, "run");
        // the parameter hides the constant; zcl_other is not known
        assert_eq!(
            p.constants,
            [
                "c_top",
                "gc_s",
                "lcl_top=>c_top",
                "lif=>c_i",
                "lif~c_i",
                "mo->c_top"
            ]
        );
        let inputs = &p.effects[0].inputs;
        for i in [
            "c_own",
            "c_top",
            "lcl_top=>gv_static",
            "mo->gv_static",
            "zcl_other=>c_x",
        ] {
            assert!(inputs.contains(&i.to_string()), "{i} in {inputs:?}");
        }
    }

    #[test]
    fn exceptions_with_messages_are_no_data() {
        let l = crate::logic(
            "DATA gv_msg TYPE c LENGTH 80.
FORM f.
  CALL FUNCTION 'Z_X' DESTINATION 'NONE'
    EXCEPTIONS system_failure = 1 MESSAGE gv_msg communication_failure = 2 MESSAGE gv_msg OTHERS = 3.
ENDFORM.",
        );
        let effects: Vec<&str> = l.procedures[0]
            .effects
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(effects, ["gv_msg"]);
    }

    #[test]
    fn every_component_is_an_access() {
        let l = crate::logic(
            "FORM f USING ls TYPE ty CHANGING gs TYPE ty.
  gs-x = ls-b + ls-d + LS-B.
  SPLIT ls-t AT '-' INTO gs-a gs-b.
  DELETE gt WHERE a = ls-b AND c = ls-d.
  LOOP AT gt ASSIGNING <l>.
    gs-y = <l>-p + <l>-q.
  ENDLOOP.
  gs-z = gs-a.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let paths = |list: &[m::DataAccess]| -> Vec<String> {
            list.iter()
                .filter(|a| !a.implicit)
                .map(|a| a.path.clone())
                .collect()
        };
        let sum = find(&f.body, "gs-x = ls-b + ls-d + LS-B");
        assert_eq!(paths(&sum.reads), ["ls-b", "ls-d"]);
        assert!(sum.reads.iter().all(|r| r.name == "ls" && r.from_entry));
        let split = find(&f.body, "SPLIT ls-t AT '-' INTO gs-a gs-b");
        assert_eq!(paths(&split.writes), ["gs-a", "gs-b"]);
        let delete = find(&f.body, "DELETE gt WHERE a = ls-b AND c = ls-d");
        assert_eq!(paths(&delete.reads), ["gt", "ls-b", "ls-d"]);
        // through a field symbol: each component of the data and of the alias
        let line = find(&f.body, "gs-y = <l>-p + <l>-q");
        let of = |name: &str| -> Vec<&str> {
            line.reads
                .iter()
                .filter(|r| r.name == name)
                .map(|r| r.path.as_str())
                .collect()
        };
        assert_eq!(of("gt"), ["<l>-p", "<l>-q"]);
        assert_eq!(of("<l>"), ["<l>-p", "<l>-q"]);
        // the effects stay one per data object
        let gs: Vec<_> = f.effects.iter().filter(|e| e.name == "gs").collect();
        assert_eq!(gs.len(), 1);
        assert_eq!(gs[0].inputs, ["gs", "gt", "ls"]);
    }

    /// A call filling two components of a structure: the effect depends on
    /// what both come from.
    #[test]
    fn effects_know_every_component_a_call_fills() {
        let l = crate::logic(
            "FORM get CHANGING a TYPE i b TYPE i.
  SELECT SINGLE x FROM za INTO a.
  SELECT SINGLE x FROM zb INTO b.
ENDFORM.
FORM f CHANGING gs TYPE ty.
  DATA ls TYPE ty.
  PERFORM get CHANGING ls-a ls-b.
  gs = ls.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let gs = f.effects.iter().find(|e| e.name == "gs").unwrap();
        assert_eq!(gs.tables, ["ZA", "ZB"]);
    }

    #[test]
    fn cancelled_logic_leaves_out_what_was_not_analyzed() {
        use abap_source::{MemoryProvider, SourceRef};
        use std::sync::atomic::{AtomicBool, Ordering};
        let source = "REPORT zmain.\nSTART-OF-SELECTION.\n  PERFORM a.\nFORM a.\n  DELETE FROM za.\nENDFORM.\nFORM b.\nENDFORM.\nFORM c.\nENDFORM.";
        // building stops when the flag is set: after two procedures
        let file = abap_syntax::parse(source);
        let symbols = crate::symbols_of(&file);
        let attributes = |class: &str| class_attributes(&symbols, None, class);
        let globals = Globals::of(&[&file], &symbols, &attributes, None);
        let asked = std::cell::Cell::new(0);
        let (procs, left) = build_unit(
            &file,
            None,
            &symbols,
            &globals,
            &attributes,
            Vec::new(),
            None,
            &crate::hr::Tables::default(),
            &|_| Vec::new(),
            &|| {
                asked.set(asked.get() + 1);
                asked.get() > 3
            },
        );
        let names: Vec<&str> = procs
            .iter()
            .map(|p| p.procedure.block.name.as_str())
            .collect();
        assert_eq!(names, ["START-OF-SELECTION", "a"]);
        assert_eq!(left, 2, "b and c");
        // cancelled before: the root is loaded, nothing analyzed
        let mut p = MemoryProvider::new();
        p.insert(SourceRef::program("ZMAIN"), source);
        let cancel = Arc::new(AtomicBool::new(true));
        let ws = Workspace::new(Box::new(p)).with_cancel(cancel.clone());
        let l = ws.logic(&SourceRef::program("ZMAIN"), 1);
        assert!(l.procedures.is_empty());
        assert_eq!(l.notes, ["cancelled: 4 procedures were not analyzed"]);
        // not cancelled: all of them, no note
        cancel.store(false, Ordering::Relaxed);
        let mut p = MemoryProvider::new();
        p.insert(SourceRef::program("ZMAIN"), source);
        let l = Workspace::new(Box::new(p))
            .with_cancel(cancel)
            .logic(&SourceRef::program("ZMAIN"), 1);
        assert_eq!(l.procedures.len(), 4);
        assert!(l.notes.is_empty(), "{:?}", l.notes);
    }

    const CODE: &str = r#"
CLASS lcl DEFINITION.
  PUBLIC SECTION.
    DATA mv_total TYPE i.
    METHODS calc IMPORTING iv_a TYPE i iv_mode TYPE c EXPORTING ev_result TYPE i.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD calc.
    DATA lv_x TYPE i.
    IF iv_a IS INITIAL.
      RETURN.
    ENDIF.
    lv_x = iv_a * 2.
    CASE iv_mode.
      WHEN 'A' OR 'B'.
        ev_result = lv_x.
      WHEN OTHERS.
        ev_result = 0.
    ENDCASE.
    LOOP AT mt_items INTO DATA(ls_item) WHERE active = abap_true.
      mv_total = mv_total + ls_item-amount.
    ENDLOOP.
  ENDMETHOD.
ENDCLASS.
"#;

    fn find<'a>(steps: &'a [m::Step], text: &str) -> &'a m::Step {
        fn go<'a>(steps: &'a [m::Step], text: &str) -> Option<&'a m::Step> {
            steps.iter().find_map(|s| {
                if s.text.starts_with(text) {
                    Some(s)
                } else {
                    go(&s.children, text)
                }
            })
        }
        go(steps, text).unwrap_or_else(|| panic!("no step {text}"))
    }

    #[test]
    fn procedure_logic() {
        let l = logic(CODE);
        assert_eq!(l.procedures.len(), 1);
        let p = &l.procedures[0];
        assert_eq!(p.block.name, "calc");
        assert_eq!(p.parameters.len(), 3);
        assert_eq!(p.locals, ["ls_item", "lv_x"]);

        // early exit: later steps run only when iv_a is not initial
        let x = find(&p.body, "lv_x = iv_a * 2");
        assert_eq!(x.guards.len(), 1);
        assert!(x.guards[0].negated);
        assert_eq!(x.guards[0].text, "iv_a IS INITIAL");
        assert_eq!(x.reads[0].scope, m::DataScope::Parameter);
        assert!(x.reads[0].from_entry);

        // WHEN conditions and the data flow from lv_x
        let when = find(&p.body, "WHEN 'A'");
        assert_eq!(
            when.condition.as_ref().unwrap().text,
            "iv_mode = 'A' OR iv_mode = 'B'"
        );
        let r = find(&p.body, "ev_result = lv_x");
        assert_eq!(r.guards.len(), 2);
        assert_eq!(r.reads[0].sources, [x.id]);
        assert!(!r.reads[0].from_entry);
        let others = find(&p.body, "ev_result = 0");
        assert!(others
            .guards
            .iter()
            .any(|g| g.negated && g.text.starts_with("iv_mode")));

        // the loop: attribute read from entry and from the previous pass
        let total = find(&p.body, "mv_total = mv_total");
        assert_eq!(total.writes[0].scope, m::DataScope::Attribute);
        let read = &total.reads[0];
        assert!(read.from_entry);
        assert_eq!(read.sources, [total.id]);
        assert_eq!(total.guards.last().unwrap().text, "active = abap_true");

        let effects: Vec<(&str, Vec<&str>)> = p
            .effects
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.inputs.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            effects,
            [
                ("ev_result", vec!["iv_a", "iv_mode"]),
                (
                    "mv_total",
                    vec!["abap_true", "iv_a", "mt_items", "mv_total"]
                ),
            ]
        );
    }

    #[test]
    fn control_flow() {
        let l = logic(CODE);
        let p = &l.procedures[0];
        let has = |from: Option<u32>, label: &str| {
            p.flow
                .iter()
                .any(|e| e.from == from && e.label.as_deref() == Some(label))
        };
        let loop_step = find(&p.body, "LOOP AT");
        assert!(has(Some(loop_step.id), "iterate"));
        assert!(has(Some(loop_step.id), "done"));
        let ret = find(&p.body, "RETURN");
        assert!(p
            .flow
            .iter()
            .any(|e| e.from == Some(ret.id) && e.to.is_none()));
        assert!(p.flow.iter().any(|e| e.from.is_none()));
    }

    #[test]
    fn check_and_else_guards() {
        let l = logic(
            "FORM f USING p TYPE i.\n  CHECK p > 0.\n  IF p = 1.\n    x = 1.\n  ELSEIF p = 2.\n    x = 2.\n  ELSE.\n    x = 3.\n  ENDIF.\nENDFORM.",
        );
        let p = &l.procedures[0];
        assert_eq!(p.parameters[0].name, "p");
        let third = find(&p.body, "x = 3");
        let texts: Vec<(bool, &str)> = third
            .guards
            .iter()
            .map(|g| (g.negated, g.text.as_str()))
            .collect();
        assert_eq!(texts, [(false, "p > 0"), (true, "p = 1"), (true, "p = 2")]);
        assert_eq!(p.effects[0].name, "x");
        assert_eq!(p.effects[0].inputs, ["p"]);
    }

    /// The texts of the guards of a statement, `not` before negated ones.
    fn when(body: &[m::Step], text: &str) -> Vec<String> {
        let guards = &find(body, text).guards;
        guards
            .iter()
            .map(|g| format!("{}{}", if g.negated { "not " } else { "" }, g.text))
            .collect()
    }

    #[test]
    fn branches_that_leave_guard_what_follows() {
        let l = logic(
            "FORM f USING p q.
  CASE p.
    WHEN 'S'.
      RETURN.
    WHEN 'F' OR 'P'.
      x = 1.
  ENDCASE.
  x = 2.
  CASE q.
    WHEN 'S'.
      RETURN.
    WHEN 'F'.
      x = 3.
    WHEN 'P'.
      CHECK x = 4.
    WHEN OTHERS.
      RAISE EXCEPTION TYPE cx.
  ENDCASE.
  x = 5.
ENDFORM.
FORM g USING p q.
  IF p = 1.
    x = 1.
  ELSEIF q = 1.
    RETURN.
  ENDIF.
  x = 2.
  IF p = 2.
    IF q = 2 AND x = 2.
      RETURN.
    ENDIF.
  ENDIF.
  x = 3.
ENDFORM.
FORM h USING p q.
  IF p = 1.
    CHECK q = 1.
  ELSE.
    RETURN.
  ENDIF.
  x = 1.
  LEAVE TO LIST-PROCESSING.
  x = 2.
ENDFORM.",
        );
        let f = &procedure(&l, "f").body;
        assert_eq!(when(f, "x = 2"), ["not p = 'S'"]);
        assert_eq!(
            when(f, "x = 5"),
            [
                "not p = 'S'",
                "q = 'F' OR q = 'P'",
                "NOT ( q = 'P' ) OR x = 4"
            ]
        );
        // the effect depends on what the conditions read
        assert_eq!(procedure(&l, "f").effects[0].inputs, ["p", "q"]);
        let g = &procedure(&l, "g").body;
        assert_eq!(when(g, "x = 2"), ["p = 1 OR NOT ( q = 1 )"]);
        let any = &find(g, "x = 3").guards[1].any;
        assert_eq!(any.len(), 2);
        assert!(any.iter().all(|g| g.negated));
        assert_eq!(any[1].text, "q = 2 AND x = 2");
        let h = &procedure(&l, "h").body;
        assert_eq!(when(h, "x = 2"), ["p = 1", "q = 1"]);
    }

    #[test]
    fn leaving_a_try_block_guards_what_follows() {
        let l = logic(
            "FORM f USING p q.
  TRY.
      IF p = 1.
        RETURN.
      ENDIF.
    CATCH cx_a.
      RETURN.
  ENDTRY.
  x = 1.
  TRY.
      IF q = 1.
        RETURN.
      ENDIF.
    CATCH cx_a.
      y = 1.
  ENDTRY.
  x = 2.
  TRY.
      y = 2.
      RETURN.
    CATCH cx_b.
      y = 3.
  ENDTRY.
  x = 3.
ENDFORM.",
        );
        let f = &l.procedures[0].body;
        assert_eq!(when(f, "x = 1"), ["not p = 1"]);
        // the exception may come before the RETURN is decided
        assert_eq!(when(f, "x = 2"), ["not p = 1"]);
        assert_eq!(when(f, "x = 3").len(), 2);
        assert!(when(f, "x = 3")[1].to_lowercase().contains("cx_b"));
    }

    #[test]
    fn forms_of_the_group_of_a_function_module() {
        use abap_source::MemoryProvider;
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::function_module("Z_FM"),
            "FUNCTION z_fm.
  PERFORM save.
  PERFORM unknown.
ENDFUNCTION.",
        );
        p.insert_function_group("Z_FM", "ZGRP");
        p.insert(SourceRef::program("SAPLZGRP"), "INCLUDE lzgrpf01.");
        p.insert(
            SourceRef::program("LZGRPF01"),
            "FORM save.
  UPDATE ztab SET a = 1.
ENDFORM.",
        );
        let ws = Workspace::new(Box::new(p));
        let fm = SourceRef::function_module("Z_FM");
        // the group is another source: not loaded without following calls
        let near = &ws.logic(&fm, 0).procedures[0];
        assert_eq!(
            open(near),
            [
                (None, "save", m::Unresolved::Depth),
                (None, "unknown", m::Unresolved::Depth)
            ]
        );
        assert_eq!(near.not_followed[0].program.as_deref(), Some("saplzgrp"));
        let far = &ws.logic(&fm, 1).procedures[0];
        assert_eq!(open(far), [(None, "unknown", m::Unresolved::Missing)]);
        assert_eq!(effect(far, "ZTAB").scope, m::DataScope::Database);
        // and in the call graph
        let graph = ws.call_graph(&[fm], 1);
        assert_eq!(
            graph.calls.iter().map(|c| c.resolved).collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[test]
    fn guards_that_read_no_data() {
        let l = logic(
            "FORM f USING p TYPE c.\n  IF 1 = 0.\n    x = 1.\n  ELSE.\n    x = 2.\n  ENDIF.\n  IF p = abap_false AND 1 = 2.\n    x = 3.\n  ENDIF.\n  IF abap_true = 'X' OR p = 1.\n    x = 4.\n  ENDIF.\n  IF p = 1 OR 2 > 1.\n    x = 5.\n  ENDIF.\n  IF p = 1.\n    x = 6.\n  ENDIF.\nENDFORM.",
        );
        let body = &l.procedures[0].body;
        let constants = |text: &str| -> Vec<Option<bool>> {
            find(body, text).guards.iter().map(|g| g.constant).collect()
        };
        assert_eq!(constants("x = 1"), [Some(false)]);
        assert_eq!(constants("x = 2"), [Some(true)]);
        assert_eq!(constants("x = 3"), [Some(false)]);
        assert_eq!(constants("x = 4"), [Some(true)]);
        assert_eq!(constants("x = 5"), [Some(true)]);
        assert_eq!(constants("x = 6"), [None]);
        let c = find(body, "IF 1 = 0").condition.as_ref().unwrap();
        assert_eq!(c.constant, Some(false));
    }

    #[test]
    fn guards_on_constants_of_the_program() {
        let l = logic(
            "CONSTANTS c_off TYPE c VALUE ' '.
CONSTANTS c_also_off TYPE c VALUE c_off.
CLASS lcl DEFINITION.
  PUBLIC SECTION.
    CONSTANTS c_max TYPE i VALUE 3.
ENDCLASS.
FORM f.
  CONSTANTS lc_debug TYPE abap_bool VALUE abap_true.
  IF c_off = 'X'.
    x = 1.
  ENDIF.
  IF lc_debug IS INITIAL.
    x = 2.
  ENDIF.
  IF lcl=>c_max > 2.
    x = 3.
  ENDIF.
  IF '' IS NOT INITIAL OR c_also_off <> space.
    x = 4.
  ENDIF.
  CASE lc_debug.
    WHEN abap_true.
      x = 5.
  ENDCASE.
ENDFORM.
FORM g.
  DATA c_off TYPE c.
  IF c_off = 'X'.
    x = 6.
  ENDIF.
ENDFORM.",
        );
        let constants = |form: &str, text: &str| -> Vec<Option<bool>> {
            find(&procedure(&l, form).body, text)
                .guards
                .iter()
                .map(|g| g.constant)
                .collect()
        };
        assert_eq!(constants("f", "x = 1"), [Some(false)]);
        assert_eq!(constants("f", "x = 2"), [Some(false)]);
        assert_eq!(constants("f", "x = 3"), [Some(true)]);
        assert_eq!(constants("f", "x = 4"), [Some(false)]);
        assert_eq!(constants("f", "x = 5"), [Some(true)]);
        assert_eq!(constants("g", "x = 6"), [None]);
    }

    #[test]
    fn from_clause_held_in_a_variable() {
        let l = logic(
            "FORM f.
  lv_from = 'mara AS m INNER JOIN marc AS c ON c~matnr = m~matnr'.
  SELECT * FROM (lv_from) INTO TABLE @DATA(a).
  IF sy-subrc = 0.
    lv_tab = 'T001'.
  ELSE.
    MOVE 'T002' TO lv_tab.
  ENDIF.
  SELECT * FROM (lv_tab) INTO TABLE @DATA(b).
  CONCATENATE 'vbak AS k' 'JOIN vbap AS p ON p~vbeln = k~vbeln' INTO lv_from SEPARATED BY space.
  SELECT * FROM (lv_from) INTO TABLE @DATA(c).
  lv_from = `ekko ` && 'AS e  '.
  SELECT * FROM (lv_from) INTO TABLE @DATA(d).
  lv_from = |ekpo{ x }|.
  SELECT * FROM (lv_from) INTO TABLE @DATA(e).
ENDFORM.",
        );
        let mut selects: Vec<Vec<String>> = Vec::new();
        walk(&l.procedures[0].body, &mut |s| {
            if s.text.starts_with("SELECT") {
                selects.push(s.tables.iter().map(|t| t.name.clone()).collect());
            }
        });
        assert_eq!(
            selects,
            [
                vec!["MARA", "MARC"],
                vec!["T001", "T002"],
                vec!["VBAK", "VBAP"],
                vec!["EKKO"],
                vec!["(lv_from)"],
            ]
        );
    }

    fn effect<'a>(p: &'a m::Procedure, name: &str) -> &'a m::Effect {
        p.effects
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no effect {name} in {:#?}", p.effects))
    }

    fn procedure<'a>(l: &'a m::FileLogic, name: &str) -> &'a m::Procedure {
        l.procedures
            .iter()
            .find(|p| p.block.name.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("no procedure {name}"))
    }

    const ORDERS: &str = r#"
CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS total IMPORTING iv_vbeln TYPE vbeln EXPORTING ev_total TYPE netwr.
    METHODS write_log IMPORTING iv_text TYPE string.
    METHODS run.
  PRIVATE SECTION.
    DATA mv_count TYPE i.
    DATA mo_log TYPE REF TO lcl.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD total.
    SELECT SUM( netwr ) FROM vbap INTO @DATA(lv_sum) WHERE vbeln = @iv_vbeln.
    ev_total = lv_sum.
  ENDMETHOD.
  METHOD write_log.
    DATA ls_log TYPE zlog.
    ls_log-text = iv_text.
    INSERT zlog FROM @ls_log.
    mv_count = mv_count + 1.
  ENDMETHOD.
  METHOD run.
    total( EXPORTING iv_vbeln = '1' IMPORTING ev_total = DATA(lv_total) ).
    IF lv_total > 100.
      write_log( |big| ).
    ENDIF.
    mo_log->write_log( `x` ).
  ENDMETHOD.
ENDCLASS.
"#;

    #[test]
    fn database_tables_in_effects() {
        let l = logic(ORDERS);
        let total = procedure(&l, "total");
        let select = find(&total.body, "SELECT SUM");
        assert_eq!(
            select.tables,
            [m::TableAccess {
                name: "VBAP".into(),
                access: m::AccessKind::Read,
                operation: m::DbOperation::Select,
                store: None,
                via: None,
                depends: None,
            }]
        );
        let e = effect(total, "ev_total");
        assert_eq!(e.inputs, ["iv_vbeln"]);
        assert_eq!(e.tables, ["VBAP"]);

        let log = procedure(&l, "write_log");
        let e = effect(log, "ZLOG");
        assert_eq!(e.scope, m::DataScope::Database);
        assert_eq!(e.inputs, ["iv_text"]);
        assert!(e.via.is_empty());
    }

    #[test]
    fn calls_are_followed() {
        let l = logic(ORDERS);
        let run = procedure(&l, "run");
        // the table read by total decides whether log runs
        let zlog = effect(run, "ZLOG");
        assert_eq!(zlog.scope, m::DataScope::Database);
        assert_eq!(zlog.tables, ["VBAP"]);
        assert_eq!(zlog.via.len(), 1);
        assert_eq!(zlog.via[0].name, "write_log");
        let count = effect(run, "mv_count");
        assert_eq!(count.scope, m::DataScope::Attribute);
        assert_eq!(count.inputs, ["mv_count"]);
        assert_eq!(count.tables, ["VBAP"]);
        // the attribute of another object
        let other = effect(run, "mo_log->mv_count");
        assert_eq!(other.scope, m::DataScope::Attribute);
        assert!(other.inputs.contains(&"mo_log".to_string()));
        let call = find(&run.body, "write_log( |big| )");
        assert!(call
            .tables
            .iter()
            .any(|t| t.name == "ZLOG" && t.access == m::AccessKind::Write));
        let written = call.writes.iter().find(|w| !w.implicit).unwrap();
        assert_eq!(
            written.via.as_ref().map(|b| b.name.as_str()),
            Some("write_log")
        );
    }

    #[test]
    fn recursion_ends() {
        let l = logic(
            "FORM a USING p TYPE i.\n  gv = p.\n  PERFORM b USING p.\nENDFORM.\nFORM b USING p TYPE i.\n  PERFORM a USING p.\n  DELETE FROM zt WHERE id = p.\nENDFORM.",
        );
        let a = procedure(&l, "a");
        let names: Vec<&str> = a.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ZT", "gv"]);
    }

    #[test]
    fn program_globals() {
        let l = logic(
            "REPORT z.\nDATA gv_total TYPE i.\nPARAMETERS p_n TYPE i.\nSTART-OF-SELECTION.\n  DATA lv_x TYPE i.\n  lv_x = p_n.\n  PERFORM add USING lv_x.\nFORM add USING p TYPE i.\n  gv_total = gv_total + p.\nENDFORM.",
        );
        let add = procedure(&l, "add");
        let e = effect(add, "gv_total");
        assert_eq!(e.scope, m::DataScope::Global);
        assert_eq!(e.inputs, ["gv_total", "p"]);
        let start = procedure(&l, "START-OF-SELECTION");
        // data of event blocks is global
        assert_eq!(effect(start, "lv_x").scope, m::DataScope::Global);
        let e = effect(start, "gv_total");
        assert_eq!(e.via[0].kind, "form");
        assert_eq!(e.inputs, ["gv_total", "p_n"]);
    }

    /// Data declared inline outside of routines is global like that of DATA,
    /// as SAP's syntax check has it; AT SELECTION-SCREEN and GET have data
    /// of their own.
    #[test]
    fn inline_globals() {
        let program = |event: &str, declaration: &str| {
            logic(&format!(
                "REPORT z.\nTABLES pernr.\n{event}\n  {declaration}\n  PERFORM change.\n  IF x = 2.\n    DELETE FROM t001.\n  ENDIF.\nFORM change.\n  x = 2.\nENDFORM."
            ))
        };
        for event in ["", "START-OF-SELECTION.", "INITIALIZATION.", "TOP-OF-PAGE."] {
            let block = event.trim_end_matches('.');
            for declaration in ["DATA x TYPE i.\n  x = 1.", "DATA(x) = 1.", "FINAL(x) = 1."] {
                let l = program(event, declaration);
                let e = effect(procedure(&l, "change"), "x");
                assert_eq!(e.scope, m::DataScope::Global, "{event} {declaration}");
                let p = l.procedures.iter().find(|p| p.block.name == block);
                let e = effect(p.unwrap(), "x");
                assert_eq!(e.scope, m::DataScope::Global);
                assert_eq!(e.via.len(), 1);
                assert_eq!(e.statements.len(), 2);
            }
        }
        for event in [
            "AT SELECTION-SCREEN.",
            "AT SELECTION-SCREEN OUTPUT.",
            "GET pernr.",
        ] {
            for declaration in ["DATA x TYPE i.\n  x = 1.", "DATA(x) = 1."] {
                let l = program(event, declaration);
                let p = procedure(&l, event.trim_end_matches('.'));
                assert!(p.locals.contains(&"x".to_string()), "{event} {declaration}");
                assert!(p.effects.iter().all(|e| e.name != "x" || !e.via.is_empty()));
            }
        }
        // a dialog module's too; variables of FOR stay in their expression
        let l = logic(
            "PROGRAM z.\nMODULE m INPUT.\n  DATA a TYPE i.\n  SELECT * FROM t000 INTO TABLE @DATA(b).\n  DATA(c) = REDUCE i( INIT s = 0 FOR k = 1 UNTIL k > 3 NEXT s = s + k ).\nENDMODULE.\nFORM f.\n  a = 1.\n  CLEAR b.\nENDFORM.",
        );
        let f = procedure(&l, "f");
        assert_eq!(effect(f, "a").scope, m::DataScope::Global);
        assert_eq!(effect(f, "b").scope, m::DataScope::Global);
        let module = procedure(&l, "m");
        let names: Vec<&str> = module.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["b", "c"]);
    }

    /// Other sources of the program know the type of data declared inline.
    #[test]
    fn inline_globals_across_includes() {
        use abap_source::{MemoryProvider, SourceRef};
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.\nSTART-OF-SELECTION.\n  DATA(go) = NEW zcl_log( ).\n  DATA(gv) = 1.\n  PERFORM write.\n  INCLUDE zreport_f01.",
        );
        p.insert(
            SourceRef::program("ZREPORT_F01"),
            "FORM write.\n  go->save( ).\n  gv = gv + 1.\nENDFORM.\nFORM other.\n  DATA gv TYPE string.\n  gv = 'x'.\nENDFORM.",
        );
        p.insert(
            SourceRef::class("ZCL_LOG"),
            "CLASS zcl_log DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    METHODS save.\nENDCLASS.\nCLASS zcl_log IMPLEMENTATION.\n  METHOD save.\n    UPDATE zlog SET a = 1.\n  ENDMETHOD.\nENDCLASS.",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZREPORT"), 1);
        let write = procedure(&l, "write");
        assert_eq!(effect(write, "ZLOG").via[0].name, "save");
        assert_eq!(effect(write, "gv").scope, m::DataScope::Global);
        let ty = |p: &m::Procedure, at: usize| {
            let w = p.body[at].writes.iter().find(|w| w.name == "gv").unwrap();
            w.data_type.as_ref().unwrap().kind.clone()
        };
        assert_eq!(ty(write, 1), "i");
        // the form's own data first
        let other = procedure(&l, "other");
        assert_eq!(ty(other, 1), "string");
        assert!(other.effects.is_empty());
        let start = procedure(&l, "START-OF-SELECTION");
        assert_eq!(effect(start, "ZLOG").via[0].name, "write");
    }

    #[test]
    fn workspace_logic_across_includes_and_objects() {
        use abap_source::{MemoryProvider, SourceRef};
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::program("ZREPORT"),
            "REPORT zreport.\nINCLUDE zreport_top.\nINCLUDE zreport_f01.\nSTART-OF-SELECTION.\n  PERFORM count.\n  zcl_counter=>inc( ).",
        );
        p.insert(SourceRef::program("ZREPORT_TOP"), "DATA gv_count TYPE i.");
        p.insert(
            SourceRef::program("ZREPORT_F01"),
            "FORM count.\n  gv_count = gv_count + 1.\n  CALL FUNCTION 'Z_SAVE' EXPORTING iv_n = gv_count.\nENDFORM.",
        );
        p.insert(
            SourceRef::function_module("Z_SAVE"),
            "FUNCTION z_save.\n*\"  IMPORTING\n*\"     VALUE(IV_N) TYPE  I\n  UPDATE ztotals SET n = @iv_n WHERE id = 1.\nENDFUNCTION.",
        );
        p.insert(
            SourceRef::class("ZCL_COUNTER"),
            "CLASS zcl_counter DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    CLASS-METHODS inc.\n    CLASS-DATA gv_calls TYPE i.\nENDCLASS.\nCLASS zcl_counter IMPLEMENTATION.\n  METHOD inc.\n    gv_calls = gv_calls + 1.\n  ENDMETHOD.\nENDCLASS.",
        );
        let ws = Workspace::new(Box::new(p));
        let l = ws.logic(&SourceRef::program("ZREPORT"), 1);
        assert_eq!(l.object.as_deref(), Some("PROG:ZREPORT"));
        assert!(l.missing.is_empty(), "{:?}", l.missing);

        // the global of the TOP include, used in another include
        let count = procedure(&l, "count");
        assert_eq!(count.unit.as_deref(), Some("PROG:ZREPORT_F01"));
        assert_eq!(effect(count, "gv_count").scope, m::DataScope::Global);
        let save = effect(count, "ZTOTALS");
        assert_eq!(save.via[0].kind, "function_module");
        assert_eq!(save.inputs, ["gv_count"]);

        let start = procedure(&l, "START-OF-SELECTION");
        let names: Vec<&str> = start.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ZTOTALS", "gv_count", "zcl_counter=>gv_calls"]);
        assert_eq!(effect(start, "ZTOTALS").via[0].name, "count");

        // without following other objects
        let l = ws.logic(&SourceRef::program("ZREPORT"), 0);
        let start = procedure(&l, "START-OF-SELECTION");
        let names: Vec<&str> = start.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["gv_count"]);
    }

    #[test]
    fn writes_through_field_symbols_and_references() {
        let l = logic(
            "CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS run.
    METHODS read_only.
  PRIVATE SECTION.
    DATA mt_items TYPE ty_items.
    DATA ms_head TYPE ty_head.
    DATA mv_x TYPE i.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD run.
    LOOP AT mt_items ASSIGNING FIELD-SYMBOL(<ls_item>).
      <ls_item>-amount = 0.
    ENDLOOP.
    ASSIGN COMPONENT 'TOTAL' OF STRUCTURE ms_head TO FIELD-SYMBOL(<lv_total>).
    <lv_total> = 1.
    GET REFERENCE OF mv_x INTO DATA(lr_x).
    lr_x->* = 5.
  ENDMETHOD.
  METHOD read_only.
    LOOP AT mt_items ASSIGNING FIELD-SYMBOL(<ls_item>).
      DATA(lv_sum) = <ls_item>-amount.
    ENDLOOP.
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        let names: Vec<&str> = run.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ms_head", "mt_items", "mv_x"]);
        let write = find(&run.body, "<ls_item>-amount = 0");
        let w = write.writes.iter().find(|w| w.name == "mt_items").unwrap();
        assert_eq!(w.through.as_deref(), Some("<ls_item>"));
        assert_eq!(w.path, "<ls_item>-amount");
        // a write through a reference does not replace the reference
        let deref = find(&run.body, "lr_x->* = 5");
        assert!(deref.writes.iter().all(|w| w.name != "lr_x"));
        assert!(deref.reads.iter().any(|r| r.name == "lr_x"));
        // binding a field symbol to a table does not change it
        assert!(procedure(&l, "read_only").effects.is_empty());
    }

    #[test]
    fn interface_calls_reach_implementations() {
        let l = logic(
            "INTERFACE lif_store.
  METHODS save.
ENDINTERFACE.
CLASS lcl_db DEFINITION.
  PUBLIC SECTION.
    INTERFACES lif_store.
ENDCLASS.
CLASS lcl_db IMPLEMENTATION.
  METHOD lif_store~save.
    INSERT zlog FROM @( VALUE #( id = 1 ) ).
  ENDMETHOD.
ENDCLASS.
CLASS lcl_file DEFINITION.
  PUBLIC SECTION.
    INTERFACES lif_store.
    ALIASES save FOR lif_store~save.
  PRIVATE SECTION.
    DATA mv_written TYPE abap_bool.
ENDCLASS.
CLASS lcl_file IMPLEMENTATION.
  METHOD lif_store~save.
    mv_written = abap_true.
  ENDMETHOD.
ENDCLASS.
CLASS lcl_app DEFINITION.
  PUBLIC SECTION.
    METHODS run IMPORTING io_store TYPE REF TO lif_store io_file TYPE REF TO lcl_file.
ENDCLASS.
CLASS lcl_app IMPLEMENTATION.
  METHOD run.
    io_store->save( ).
    io_file->save( ).
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        let call = find(&run.body, "io_store->save");
        assert!(call.tables.iter().any(|t| t.name == "ZLOG"
            && t.via.as_ref().and_then(|b| b.class.as_deref()) == Some("lcl_db")));
        let names: Vec<&str> = run.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["ZLOG", "io_file->mv_written", "io_store->mv_written"]
        );
        // the alias of lcl_file leads to its implementation of the interface
        assert_eq!(
            effect(run, "io_file->mv_written").via[0].name,
            "lif_store~save"
        );
    }

    /// Class, name and reason of the calls a procedure did not follow.
    fn open(p: &m::Procedure) -> Vec<(Option<&str>, &str, m::Unresolved)> {
        p.not_followed
            .iter()
            .map(|c| (c.class.as_deref(), c.name.as_str(), c.reason))
            .collect()
    }

    fn through(p: &m::Procedure) -> Vec<&str> {
        p.incomplete_through
            .iter()
            .map(|b| b.name.as_str())
            .collect()
    }

    #[test]
    fn calls_not_followed_are_named() {
        use m::Unresolved as U;
        let l = logic(
            "CLASS lcl_plain DEFINITION.
  PUBLIC SECTION.
    METHODS run.
ENDCLASS.
CLASS lcl_plain IMPLEMENTATION.
  METHOD run.
    CALL FUNCTION 'ENQUEUE_EZ_ORDER'.
  ENDMETHOD.
ENDCLASS.
FORM all_known.
  DATA lo TYPE REF TO lcl_plain.
  CREATE OBJECT lo.
  lo->run( ).
ENDFORM.
FORM outside.
  DATA lo TYPE REF TO zcl_other.
  lo->run( ).
  CALL TRANSACTION 'VA01'.
  SUBMIT zreport AND RETURN.
  CALL FUNCTION 'Z_A'.
  CALL FUNCTION 'Z_A'.
ENDFORM.
FORM maybe USING iv_form TYPE string.
  DATA lv_form TYPE string.
  lv_form = 'ALL_KNOWN'.
  IF iv_form IS NOT INITIAL.
    lv_form = iv_form.
  ENDIF.
  PERFORM (lv_form) IN PROGRAM (sy-repid).
  PERFORM (lv_form).
ENDFORM.",
        );
        // a lock module is known by its lock, and a constructor that is not
        // written does nothing
        assert!(open(procedure(&l, "all_known")).is_empty());
        assert!(procedure(&l, "all_known").incomplete_through.is_empty());
        let outside = procedure(&l, "outside");
        assert_eq!(
            open(outside),
            [
                (Some("zcl_other"), "run", U::Depth),
                (None, "VA01", U::NotLoaded),
                (None, "ZREPORT", U::Depth),
                (None, "Z_A", U::Depth),
            ]
        );
        // both calls of a target
        assert_eq!(outside.not_followed[3].statements.len(), 2);
        // one of the names is known, another may come from the caller
        let maybe = procedure(&l, "maybe");
        assert!(open(maybe).iter().all(|(_, _, why)| *why == U::Dynamic));
        assert_eq!(maybe.not_followed.len(), 2);
        assert!(maybe.effects.iter().any(|e| e.name == "lock:EZ_ORDER"));
    }

    #[test]
    fn recursion_leaves_effects_incomplete() {
        let l = logic(
            "FORM a.
  DELETE FROM za WHERE id = 1.
  PERFORM b.
ENDFORM.
FORM b.
  DELETE FROM zb WHERE id = 1.
  PERFORM a.
ENDFORM.
FORM c.
  PERFORM b.
ENDFORM.
FORM self.
  PERFORM self.
ENDFORM.",
        );
        // a has its own effects and those of b; b was analyzed for a and
        // does not have those of a, nor does c, which only calls b
        assert_eq!(procedure(&l, "a").effects.len(), 2);
        assert!(through(procedure(&l, "a")).is_empty());
        assert_eq!(through(procedure(&l, "b")), ["a"]);
        assert_eq!(through(procedure(&l, "c")), ["b"]);
        assert!(through(procedure(&l, "self")).is_empty());
    }

    #[test]
    fn abstract_methods_run_in_the_subclasses() {
        let source = |subclass: &str| {
            format!(
                "CLASS lcl_base DEFINITION ABSTRACT.
  PUBLIC SECTION.
    METHODS run.
    METHODS step ABSTRACT.
ENDCLASS.
CLASS lcl_base IMPLEMENTATION.
  METHOD run.
    step( ).
  ENDMETHOD.
ENDCLASS.
{subclass}"
            )
        };
        let l = logic(&source(
            "CLASS lcl_sub DEFINITION INHERITING FROM lcl_base.
  PUBLIC SECTION.
    METHODS step REDEFINITION.
ENDCLASS.
CLASS lcl_sub IMPLEMENTATION.
  METHOD step.
    DELETE FROM zstep WHERE id = 1.
  ENDMETHOD.
ENDCLASS.",
        ));
        let run = procedure(&l, "run");
        assert_eq!(
            effect(run, "ZSTEP").via[0].class.as_deref(),
            Some("lcl_sub")
        );
        assert!(open(run).is_empty());
        // no subclass at hand
        let l = logic(&source(""));
        assert_eq!(
            open(procedure(&l, "run")),
            [(Some("lcl_base"), "step", m::Unresolved::Depth)]
        );
    }

    #[test]
    fn calls_beyond_the_depth_are_named() {
        use abap_source::{MemoryProvider, SourceRef};
        use m::Unresolved as U;
        let provider = || {
            let mut p = MemoryProvider::new();
            p.insert(
                SourceRef::program("ZMAIN"),
                "REPORT zmain.
FORM main.
  PERFORM near.
  CALL FUNCTION 'Z_NOWHERE'.
ENDFORM.
FORM near.
  zcl_one=>run( ).
ENDFORM.",
            );
            p.insert(
                SourceRef::class("ZCL_ONE"),
                "CLASS zcl_one DEFINITION PUBLIC.
  PUBLIC SECTION.
    CLASS-METHODS run.
ENDCLASS.
CLASS zcl_one IMPLEMENTATION.
  METHOD run.
    zcl_two=>run( ).
  ENDMETHOD.
ENDCLASS.",
            );
            p.insert(
                SourceRef::class("ZCL_TWO"),
                "CLASS zcl_two DEFINITION PUBLIC.
  PUBLIC SECTION.
    CLASS-METHODS run.
ENDCLASS.
CLASS zcl_two IMPLEMENTATION.
  METHOD run.
    DELETE FROM ztwo WHERE id = 1.
  ENDMETHOD.
ENDCLASS.",
            );
            Box::new(p)
        };
        let at = |depth| Workspace::new(provider()).logic(&SourceRef::program("ZMAIN"), depth);

        let l = at(0);
        assert_eq!(
            open(procedure(&l, "near")),
            [(Some("zcl_one"), "run", U::Depth)]
        );
        assert_eq!(through(procedure(&l, "main")), ["near"]);
        assert_eq!(open(procedure(&l, "main")), [(None, "Z_NOWHERE", U::Depth)]);

        // the gap is in zcl_one now
        let l = at(1);
        assert!(open(procedure(&l, "near")).is_empty());
        assert_eq!(through(procedure(&l, "near")), ["run"]);
        assert_eq!(
            open(procedure(&l, "main")),
            [(None, "Z_NOWHERE", U::Missing)]
        );

        let l = at(2);
        let near = procedure(&l, "near");
        assert_eq!(near.effects[0].name, "ZTWO");
        assert!(near.not_followed.is_empty() && near.incomplete_through.is_empty());

        // left out by the follow patterns
        let l = Workspace::new(provider())
            .with_follow(crate::workspace::Follow {
                exclude: vec!["ZCL_*".to_string()],
                ..Default::default()
            })
            .logic(&SourceRef::program("ZMAIN"), 2);
        assert_eq!(
            open(procedure(&l, "near")),
            [(Some("zcl_one"), "run", U::NotFollowed)]
        );
    }

    #[test]
    fn data_kept_outside_the_program() {
        let l = logic(
            "REPORT z.
FORM put.
  SELECT * FROM zsrc INTO TABLE @DATA(lt_rows).
  EXPORT rows = lt_rows TO MEMORY ID 'ZROWS'.
  SET PARAMETER ID 'ZID' FIELD lt_rows[ 1 ]-id.
ENDFORM.
FORM take.
  DATA lt_rows TYPE STANDARD TABLE OF zsrc.
  IMPORT rows = lt_rows FROM MEMORY ID 'ZROWS'.
  INSERT ztgt FROM TABLE @lt_rows.
  TRANSFER lt_rows[ 1 ]-id TO '/tmp/ids.txt'.
ENDFORM.",
        );
        let put = procedure(&l, "put");
        let e = effect(put, "memory:ZROWS");
        assert_eq!(e.scope, m::DataScope::External);
        assert_eq!(e.tables, ["ZSRC"]);
        assert_eq!(effect(put, "parameter:ZID").tables, ["ZSRC"]);
        let take = procedure(&l, "take");
        assert_eq!(effect(take, "ZTGT").tables, ["memory:ZROWS"]);
        assert_eq!(effect(take, "file:/tmp/ids.txt").tables, ["memory:ZROWS"]);
        assert_eq!(
            crate::text::logic(&l)
                .lines()
                .find(|l| l.contains("writes ZTGT")),
            Some("  writes ZTGT (database table) at 10; from tables memory:ZROWS")
        );
    }

    #[test]
    fn guards_know_which_statement_set_sy_subrc() {
        let l = logic(
            "FORM f USING it_tab TYPE ty_tab.
  READ TABLE it_tab INTO DATA(ls) INDEX 1.
  IF sy-subrc = 0.
    CALL FUNCTION 'Z_X' EXCEPTIONS failed = 1.
    IF syst-subrc NE 0.
      gv_err = abap_true.
    ENDIF.
  ENDIF.
  PERFORM other.
  CASE sy-subrc.
    WHEN 4.
      gv_four = abap_true.
  ENDCASE.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let err = find(&f.body, "gv_err = abap_true.");
        let set: Vec<(&str, &[u32])> = err
            .guards
            .iter()
            .map(|g| (g.text.as_str(), g.subrc.as_slice()))
            .collect();
        assert_eq!(
            set,
            [("sy-subrc = 0", &[1][..]), ("syst-subrc NE 0", &[3][..])]
        );
        // a form may set it or leave it: from READ TABLE when the IF is
        // not taken, from the call when it is
        let four = find(&f.body, "gv_four = abap_true.");
        assert_eq!(four.guards[0].subrc, [1, 3, 8]);
        // what READ TABLE found decides the write
        assert_eq!(effect(f, "gv_err").inputs, ["abap_true", "it_tab"]);
        assert_eq!(f.constants, ["abap_true"]);
        // sy-subrc itself is no effect
        assert!(f.effects.iter().all(|e| !e.name.starts_with("sy")));
        assert!(crate::text::logic(&l)
            .contains("when sy-subrc = 0 [sy-subrc of 2] AND syst-subrc NE 0 [sy-subrc of 4]"));
    }

    #[test]
    fn system_fields_have_types_and_the_statements_setting_them() {
        let l = logic(
            "FORM f USING it_tab TYPE ty_tab.
  gv_date = sy-datum.
  READ TABLE it_tab INTO DATA(ls) WITH KEY id = 1.
  gv_line = sy-tabix.
  SELECT * FROM zt INTO TABLE @DATA(lt).
  gv_count = sy-dbcnt.
  DO 3 TIMES.
    gv_round = sy-index.
  ENDDO.
  IF gv_text CA ' '.
    gv_pos = sy-fdpos.
  ENDIF.
  MESSAGE e001(zm) INTO DATA(lv_msg).
  gv_class = sy-msgid.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let read = |text: &str| {
            find(&f.body, text)
                .reads
                .iter()
                .find(|r| r.name.starts_with("sy-"))
                .unwrap()
                .clone()
        };
        // set by the runtime, with its type
        let datum = read("gv_date = sy-datum.");
        assert_eq!(datum.scope, m::DataScope::System);
        assert!(datum.from_entry);
        let t = datum.data_type.unwrap();
        assert_eq!(
            (t.kind.as_str(), t.data_element.as_deref()),
            ("d", Some("SYST_DATUM"))
        );
        // from the runtime: no input of the procedure
        assert!(effect(f, "gv_date").inputs.is_empty());
        // set by statements: from them
        assert_eq!(read("gv_line = sy-tabix.").sources, [2]);
        assert_eq!(effect(f, "gv_line").inputs, ["it_tab"]);
        assert_eq!(read("gv_count = sy-dbcnt.").sources, [4]);
        assert_eq!(effect(f, "gv_count").tables, ["ZT"]);
        let index = read("gv_round = sy-index.");
        assert_eq!(
            (index.sources.as_slice(), index.from_entry),
            (&[6][..], false)
        );
        assert_eq!(read("gv_pos = sy-fdpos.").sources, [9]);
        let msgid = read("gv_class = sy-msgid.");
        assert_eq!(msgid.sources, [12]);
        assert_eq!(msgid.data_type.unwrap().length, Some(20));
        // no system field is an effect
        assert!(f.effects.iter().all(|e| !e.name.starts_with("sy-")));
    }

    #[test]
    fn loop_counters_list_and_message_fields() {
        let l = logic(
            "FORM f TABLES it STRUCTURE zrow.
  READ TABLE it INDEX 1 TRANSPORTING NO FIELDS.
  LOOP AT it.
    gv_in = sy-tabix.
    gv_rc_in = sy-subrc.
    LOOP AT it.
      IF sy-tabix = 2.
        EXIT.
      ENDIF.
    ENDLOOP.
    gv_outer = sy-tabix.
  ENDLOOP.
  gv_after = sy-tabix.
  gv_rc = sy-subrc.
  gv_lines = sy-tfill.
  DO 3 TIMES.
    WHILE gv_in < 3.
      gv_in = gv_in + sy-index.
    ENDWHILE.
    gv_do = sy-index.
  ENDDO.
  gv_index = sy-index.
  WRITE 'x'.
  gv_col = sy-colno.
  NEW-PAGE LINE-SIZE 200.
  gv_size = sy-linsz.
  READ LINE 1.
  gv_line = sy-lisel.
  SET TITLEBAR 'T01'.
  gv_title = sy-title.
  CALL FUNCTION 'Z_FM' EXCEPTIONS error_message = 1 OTHERS = 2.
  gv_msg = sy-msgid.
  CALL FUNCTION 'Z_OTHER'.
  gv_msg2 = sy-msgid.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let read = |text: &str| {
            let r = find(&f.body, text)
                .reads
                .iter()
                .find(|r| r.name.starts_with("sy-"))
                .unwrap()
                .clone();
            (r.sources, r.from_entry)
        };
        let id = |text: &str| find(&f.body, text).id;
        let (read_table, outer, inner) = (
            id("READ TABLE it INDEX 1 TRANSPORTING NO FIELDS."),
            find(&f.body, "LOOP AT it.").id,
            find(&find(&f.body, "LOOP AT it.").children, "LOOP AT it.").id,
        );
        // in the loop: its counter; sy-subrc as before the loop
        assert_eq!(read("gv_in = sy-tabix.").0, [outer]);
        assert_eq!(read("gv_rc_in = sy-subrc.").0, [read_table, inner]);
        // after an inner loop, also left with EXIT, the outer loop's counter
        assert_eq!(read("gv_outer = sy-tabix.").0, [outer]);
        // after the loop: the counter from before it, sy-subrc from the loop
        assert_eq!(read("gv_after = sy-tabix.").0, [read_table]);
        assert_eq!(read("gv_rc = sy-subrc.").0, [outer]);
        assert_eq!(read("gv_lines = sy-tfill.").0, [outer]);
        let r#do = id("DO 3 TIMES.");
        assert_eq!(read("gv_do = sy-index.").0, [r#do]);
        assert_eq!(read("gv_index = sy-index."), (vec![], true));
        // lists
        assert_eq!(read("gv_col = sy-colno.").0, [id("WRITE 'x'.")]);
        assert_eq!(
            read("gv_size = sy-linsz.").0,
            [id("NEW-PAGE LINE-SIZE 200.")]
        );
        assert_eq!(read("gv_line = sy-lisel.").0, [id("READ LINE 1.")]);
        assert_eq!(read("gv_title = sy-title.").0, [id("SET TITLEBAR 'T01'.")]);
        // a call handling exceptions may set the message fields
        let call = id("CALL FUNCTION 'Z_FM' EXCEPTIONS error_message = 1 OTHERS = 2.");
        assert_eq!(read("gv_msg = sy-msgid."), (vec![call], true));
        assert_eq!(read("gv_msg2 = sy-msgid."), (vec![call], true));
    }

    #[test]
    fn data_clusters_in_tables() {
        let l = logic(
            "REPORT z.
FORM put.
  SELECT * FROM zsrc INTO TABLE @DATA(lt_rows).
  EXPORT rows = lt_rows TO DATABASE indx(zr) ID 'K1'.
ENDFORM.
FORM take.
  DATA lt_rows TYPE STANDARD TABLE OF zsrc.
  IMPORT rows = lt_rows FROM DATABASE indx(zr) ID 'K1'.
  INSERT ztgt FROM TABLE @lt_rows.
ENDFORM.",
        );
        assert_eq!(effect(procedure(&l, "put"), "INDX").tables, ["ZSRC"]);
        assert_eq!(effect(procedure(&l, "take"), "ZTGT").tables, ["INDX"]);
        let db = crate::db_access("IMPORT rows = lt_rows FROM DATABASE indx(zr) ID 'K1'.");
        assert_eq!(db[0].cluster.as_ref().unwrap().area, "zr");
    }

    #[test]
    fn lock_modules_set_and_release_locks() {
        let l = logic(
            "REPORT z.
FORM f.
  CALL FUNCTION 'ENQUEUE_EZ_ORDER' EXPORTING vbeln = lv_vbeln EXCEPTIONS foreign_lock = 1.
  CHECK sy-subrc = 0.
  UPDATE zorder SET status = 'X' WHERE vbeln = lv_vbeln.
  CALL FUNCTION 'DEQUEUE_EZ_ORDER' EXPORTING vbeln = lv_vbeln.
ENDFORM.
FUNCTION enqueue_ez_order.
  INSERT zlocks FROM ls_lock.
ENDFUNCTION.",
        );
        let f = procedure(&l, "f");
        let lock = effect(f, "lock:EZ_ORDER");
        assert_eq!(lock.scope, m::DataScope::External);
        assert_eq!(lock.statements, [2, 5]);
        // the generated module is not followed: no table write from it
        assert!(f.effects.iter().all(|e| e.name != "ZLOCKS"));
        let step = find(
            &f.body,
            "CALL FUNCTION 'DEQUEUE_EZ_ORDER' EXPORTING vbeln = lv_vbeln.",
        );
        assert_eq!(step.tables[0].store, Some(m::Store::Lock));
        assert_eq!(step.tables[0].operation, m::DbOperation::Delete);
    }

    #[test]
    fn hr_infotypes() {
        let l = logic(
            "REPORT zhr.
TABLES pernr.
INFOTYPES: 0001, 0002, 0105 MODE N.
DATA gv_name TYPE string.
DATA gt_0185 TYPE TABLE OF p0185.
GET pernr.
  rp-provide-from-last p0002 space pn-begda pn-endda.
  IF pnp-sw-found = '1'.
    gv_name = p0002-nachn.
  ENDIF.
  rp-read-infotype pernr-pernr 0105 p0105 pn-begda pn-endda.
  CALL FUNCTION 'HR_READ_INFOTYPE'
    EXPORTING
      pernr     = pernr-pernr
      infty     = '0185'
    TABLES
      infty_tab = gt_0185.",
        );
        let get = &l.procedures[0];
        assert_eq!(get.block.name, "GET pernr");
        // the logical database fills each table from its own
        assert_eq!(effect(get, "p0001").tables, ["PA0001"]);
        assert_eq!(effect(get, "p0001").scope, m::DataScope::Global);
        assert_eq!(effect(get, "gv_name").tables, ["PA0002"]);
        assert_eq!(effect(get, "p0105").tables, ["PA0105"]);
        assert_eq!(effect(get, "gt_0185").tables, ["PA0185"]);
        // MODE N: read by the program, not at GET
        assert!(get.body[0].tables.iter().all(|t| t.name != "PA0105"));
        // pnp-sw-found decides, but is no effect
        let name = find(&get.body, "gv_name = p0002-nachn.");
        let found = find(&get.body, "IF pnp-sw-found = '1'.");
        assert_eq!(found.reads[0].sources, [name.id - 2]);
        assert!(get.effects.iter().all(|e| e.name != "pnp"));
    }

    #[test]
    fn pnp_macros_set_system_fields() {
        let l = logic(
            "REPORT zhr.
INFOTYPES 0001.
GET pernr.
  rp-provide-from-last p0001 space pn-begda pn-endda.
  CHECK sy-subrc = 0.
  x = sy-tabix + pnp-sy-tabix.",
        );
        let body = &l.procedures[0].body;
        let provide = find(body, "rp-provide-from-last");
        let fields = |list: &[m::DataAccess]| -> Vec<String> {
            list.iter()
                .filter(|a| a.implicit)
                .map(|a| a.path.clone())
                .collect()
        };
        // both fields of `pnp`
        assert_eq!(
            fields(&provide.writes),
            ["pnp-sw-found", "pnp-sy-tabix", "sy-subrc", "sy-tabix"]
        );
        assert_eq!(fields(&provide.reads), ["pnp-sw-found", "pnp-sy-tabix"]);
        let check = find(body, "CHECK sy-subrc");
        assert_eq!(check.reads[0].sources, [provide.id]);
        let x = find(body, "x = ");
        assert!(x.reads.iter().all(|r| r.sources == [provide.id]));
    }

    #[test]
    fn data_interval_checks_its_period() {
        // DBPNPMAC: RP-SET-DATA-INTERVAL runs CHECK begda <= endda
        let l = logic(
            "REPORT zhr.
INFOTYPES 0001.
GET pernr.
  rp-set-data-interval 'P0001' lv_beg lv_end.
  WRITE lv_beg.",
        );
        let body = &l.procedures[0].body;
        let interval = find(body, "rp-set-data-interval");
        assert_eq!(
            interval.condition.as_ref().map(|c| c.text.as_str()),
            Some("lv_beg <= lv_end")
        );
        let names: Vec<&str> = interval.reads.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["lv_beg", "lv_end"]);
        let write = find(body, "WRITE");
        assert_eq!(write.guards.len(), 1);
        assert_eq!(write.guards[0].statement, interval.id);
        assert!(!write.guards[0].negated);
    }

    #[test]
    fn submit_with_clauses() {
        let p = submit_parameters(
            "SUBMIT zpost WITH p_id = @lv_id WITH s_date BETWEEN lv_from AND lv_to \
             WITH SELECTION-TABLE lt_sel VIA SELECTION-SCREEN AND RETURN.",
        );
        let got: Vec<(&str, Vec<&str>)> = p
            .iter()
            .map(|(n, o)| (n.as_str(), o.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            [
                ("p_id", vec!["=", "lv_id"]),
                ("s_date", vec!["between", "lv_from", "and", "lv_to"]),
                ("", vec!["lt_sel"]),
            ]
        );
    }

    #[test]
    fn calls_reach_redefinitions() {
        let l = logic(
            "CLASS lcl_base DEFINITION.
  PUBLIC SECTION.
    METHODS save.
    CLASS-METHODS create RETURNING VALUE(ro) TYPE REF TO lcl_base.
  PROTECTED SECTION.
    DATA mv_saved TYPE abap_bool.
ENDCLASS.
CLASS lcl_base IMPLEMENTATION.
  METHOD save.
    mv_saved = abap_true.
  ENDMETHOD.
  METHOD create.
  ENDMETHOD.
ENDCLASS.
CLASS lcl_db DEFINITION INHERITING FROM lcl_base.
  PUBLIC SECTION.
    METHODS save REDEFINITION.
ENDCLASS.
CLASS lcl_db IMPLEMENTATION.
  METHOD save.
    super->save( ).
    INSERT zlog FROM @( VALUE #( id = 1 ) ).
  ENDMETHOD.
ENDCLASS.
CLASS lcl_db_audit DEFINITION INHERITING FROM lcl_db.
  PUBLIC SECTION.
    METHODS save REDEFINITION.
ENDCLASS.
CLASS lcl_db_audit IMPLEMENTATION.
  METHOD save.
    INSERT zaudit FROM @( VALUE #( id = 1 ) ).
  ENDMETHOD.
ENDCLASS.
CLASS lcl_app DEFINITION.
  PUBLIC SECTION.
    METHODS run IMPORTING io TYPE REF TO lcl_base.
ENDCLASS.
CLASS lcl_app IMPLEMENTATION.
  METHOD run.
    io->save( ).
  ENDMETHOD.
ENDCLASS.",
        );
        // the object may be of any subclass: the redefinitions may run
        let run = procedure(&l, "run");
        let names: Vec<&str> = run.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ZAUDIT", "ZLOG", "io->mv_saved"]);
        let via: Vec<&str> = effect(run, "ZAUDIT")
            .via
            .iter()
            .filter_map(|b| b.class.as_deref())
            .collect();
        assert_eq!(via, ["lcl_db_audit"]);
        // super->save( ) runs the implementation of the superclass only
        let db = l
            .procedures
            .iter()
            .find(|p| p.block.class.as_deref() == Some("lcl_db"))
            .unwrap();
        let names: Vec<&str> = db.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ZLOG", "mv_saved"]);
    }

    #[test]
    fn values_written_through_calls_keep_their_own_dependencies() {
        let l = logic(
            "CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS load IMPORTING iv_id TYPE i.
    METHODS run.
  PRIVATE SECTION.
    DATA mv_net TYPE p.
    DATA mv_name TYPE string.
    DATA mv_mode TYPE c.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD load.
    SELECT SINGLE netwr FROM vbap WHERE vbeln = @iv_id INTO @mv_net.
    SELECT SINGLE name1 FROM kna1 WHERE kunnr = @mv_mode INTO @mv_name.
  ENDMETHOD.
  METHOD run.
    load( 42 ).
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        let net = effect(run, "mv_net");
        assert_eq!(net.tables, ["VBAP"]);
        assert!(net.inputs.is_empty(), "{:?}", net.inputs);
        let name = effect(run, "mv_name");
        assert_eq!(name.tables, ["KNA1"]);
        assert_eq!(name.inputs, ["mv_mode"]);
        let w = find(&run.body, "load( 42 )")
            .writes
            .iter()
            .find(|w| w.name == "mv_net")
            .unwrap();
        // the argument is a literal: nothing of the caller
        let d = w.depends.as_ref().unwrap();
        assert!(!d.arguments && d.reads.is_empty());
        assert_eq!(d.tables, ["VBAP"]);
    }

    fn inputs<'a>(p: &'a m::Procedure, name: &str) -> Vec<&'a str> {
        effect(p, name).inputs.iter().map(String::as_str).collect()
    }

    #[test]
    fn parameters_are_matched_to_arguments() {
        let l = logic(
            "CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS calc IMPORTING ia TYPE i ib TYPE i EXPORTING ea TYPE i RETURNING VALUE(rb) TYPE i.
    METHODS run IMPORTING iv_x TYPE i iv_y TYPE i iv_z TYPE i.
  PRIVATE SECTION.
    DATA mv_a TYPE i.
    DATA mv_b TYPE i.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD calc.
    ea = ia * 2.
    rb = ib.
  ENDMETHOD.
  METHOD run.
    calc( EXPORTING ia = iv_x ib = iv_y IMPORTING ea = mv_a ).
    mv_b = calc( ia = iv_z ib = iv_y ) + 1.
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        assert_eq!(inputs(run, "mv_a"), ["iv_x"]);
        assert_eq!(inputs(run, "mv_b"), ["iv_y"]);

        let l = logic(
            "REPORT z.
DATA: gv_a TYPE i, gv_b TYPE i, gv_out TYPE i.
START-OF-SELECTION.
  PERFORM f USING gv_a gv_b CHANGING gv_out.
FORM f USING p1 TYPE i p2 TYPE i CHANGING c TYPE i.
  c = p2.
ENDFORM.",
        );
        let start = procedure(&l, "START-OF-SELECTION");
        assert_eq!(inputs(start, "gv_out"), ["gv_b"]);
    }

    #[test]
    fn field_symbols_follow_the_control_flow() {
        let l = logic(
            "FORM f.
  ASSIGN gv_a TO FIELD-SYMBOL(<x>).
  <x> = 1.
  ASSIGN gv_b TO <x>.
  <x> = 2.
ENDFORM.",
        );
        let f = procedure(&l, "f");
        let written = |text: &str| -> Vec<String> {
            find(&f.body, text)
                .writes
                .iter()
                .filter(|w| w.through.is_some())
                .map(|w| w.name.clone())
                .collect()
        };
        assert_eq!(written("<x> = 1"), ["gv_a"]);
        assert_eq!(written("<x> = 2"), ["gv_b"]);
    }

    #[test]
    fn references_across_calls() {
        let l = logic(
            "CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS get_ref RETURNING VALUE(rr) TYPE REF TO i.
    METHODS set_via IMPORTING ir TYPE REF TO i.
    METHODS touch IMPORTING io TYPE REF TO lcl.
    METHODS run.
    DATA mv_a TYPE i.
    DATA mv_c TYPE i.
    DATA mo_other TYPE REF TO lcl.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD get_ref.
    rr = REF #( mv_a ).
  ENDMETHOD.
  METHOD set_via.
    ir->* = 5.
  ENDMETHOD.
  METHOD touch.
    io->mv_a = 1.
  ENDMETHOD.
  METHOD run.
    DATA(lr) = get_ref( ).
    lr->* = 3.
    GET REFERENCE OF mv_c INTO DATA(lr_c).
    set_via( lr_c ).
    touch( mo_other ).
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        // the reference returned points to mv_a
        let w = find(&run.body, "lr->* = 3");
        assert!(w
            .writes
            .iter()
            .any(|x| x.name == "mv_a" && x.through.as_deref() == Some("lr")));
        // written through the reference passed
        let set = find(&run.body, "set_via( lr_c )");
        assert!(
            set.writes.iter().any(|x| x.name == "mv_c"),
            "{:?}",
            set.writes
        );
        // an attribute of the object passed
        let names: Vec<&str> = run.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["mo_other->mv_a", "mv_a", "mv_c"]);
        // in the called method, the parameter is what is written
        let set_via = procedure(&l, "set_via");
        assert_eq!(set_via.effects[0].name, "ir");
        assert_eq!(set_via.effects[0].scope, m::DataScope::Parameter);
    }

    #[test]
    fn dynamic_calls_with_known_names() {
        let l = logic(
            "CLASS lcl DEFINITION.
  PUBLIC SECTION.
    METHODS run IMPORTING iv_mode TYPE c.
    METHODS set_a.
    METHODS set_b.
    METHODS set_c.
    CONSTANTS c_meth TYPE string VALUE 'SET_C'.
  PRIVATE SECTION.
    DATA: mv_a TYPE i, mv_b TYPE i, mv_c TYPE i.
ENDCLASS.
CLASS lcl IMPLEMENTATION.
  METHOD run.
    DATA lv_meth TYPE string.
    IF iv_mode = 'X'.
      lv_meth = 'SET_A'.
    ELSE.
      lv_meth = 'SET_B'.
    ENDIF.
    CALL METHOD me->(lv_meth).
    CALL METHOD (c_meth).
  ENDMETHOD.
  METHOD set_a.
    mv_a = 1.
  ENDMETHOD.
  METHOD set_b.
    mv_b = 1.
  ENDMETHOD.
  METHOD set_c.
    mv_c = 1.
  ENDMETHOD.
ENDCLASS.",
        );
        let run = procedure(&l, "run");
        let names: Vec<&str> = run.effects.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["mv_a", "mv_b", "mv_c"]);
        // which method runs depends on the mode
        assert_eq!(inputs(run, "mv_a"), ["iv_mode"]);

        let l = logic(
            "FUNCTION z_main.
  DATA lv_fm TYPE string VALUE 'Z_ONE'.
  CALL FUNCTION lv_fm.
  lv_fm = 'Z_TWO'.
  CALL FUNCTION lv_fm.
ENDFUNCTION.
FUNCTION z_one.
  DELETE FROM zone WHERE id = 1.
ENDFUNCTION.
FUNCTION z_two.
  DELETE FROM ztwo WHERE id = 1.
ENDFUNCTION.",
        );
        let main = procedure(&l, "z_main");
        let tables = |id: usize| -> Vec<String> {
            let calls: Vec<&m::Step> = main
                .body
                .iter()
                .filter(|s| s.kind == "CallFunction")
                .collect();
            calls[id].tables.iter().map(|t| t.name.clone()).collect()
        };
        assert_eq!(tables(0), ["ZONE"]);
        assert_eq!(tables(1), ["ZTWO"]);
    }
}
