//! Logic of whole objects over every corpus of tests/corpus/corpora.txt,
//! through the folder provider: includes, class parts and called objects
//! loaded through the workspace. Reports how many effects come through
//! calls, how many write database tables and how much data is global, and
//! how much shorter the text forms are than the JSON.
//!
//! Run with `cargo test --release -p abap-analysis --test logic_corpus -- --nocapture`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use abap_analysis::abap_source::{FsProvider, ObjectKind};
use abap_analysis::{text, Workspace};
use abap_model as m;

fn walk<'a>(steps: &'a [m::Step], f: &mut impl FnMut(&'a m::Step)) {
    for s in steps {
        f(s);
        walk(&s.children, f);
    }
}

#[test]
fn corpus_object_logic() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let list = std::fs::read_to_string(root.join("tests/corpus/corpora.txt")).unwrap();
    let (mut procedures, mut effects, mut via, mut database, mut globals, mut tables) =
        (0, 0, 0, 0, 0, 0);
    let (mut inputs, mut through, mut complete) = (0, 0, 0);
    // characters of symbols and logic as JSON and as text
    let (mut json, mut texts) = ([0usize; 2], [0usize; 2]);
    let mut slowest = (std::time::Duration::ZERO, String::new());
    let started = std::time::Instant::now();
    for dir in list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['#', '!']))
    {
        // a corpus may be several folders read together
        let paths: Vec<_> = dir.split_whitespace().map(|d| root.join(d)).collect();
        if !paths.iter().all(|p| p.exists()) {
            println!("{dir}: skipped, submodule missing");
            continue;
        }
        let provider = FsProvider::new(paths).unwrap();
        let roots: Vec<_> = provider
            .references()
            .filter(|r| {
                matches!(
                    r.kind,
                    ObjectKind::Clas | ObjectKind::Prog | ObjectKind::Fugr
                ) && r.part.is_none()
            })
            .cloned()
            .collect();
        let workspace = Workspace::new(Box::new(provider));
        for r in &roots {
            let t = std::time::Instant::now();
            let l = workspace.logic(r, 1);
            let elapsed = t.elapsed();
            if elapsed > slowest.0 {
                slowest = (elapsed, r.to_string());
            }
            assert!(l.errors.is_empty(), "{r}: {:?}", l.errors);
            // effects said to be complete without following calls into
            // other objects stay the same when they are followed
            for (near, far) in workspace.logic(r, 0).procedures.iter().zip(&l.procedures) {
                assert_eq!(near.block, far.block, "{r}");
                if near.not_followed.is_empty() && near.incomplete_through.is_empty() {
                    complete += 1;
                    let names = |p: &m::Procedure| -> Vec<(String, m::DataScope)> {
                        p.effects
                            .iter()
                            .map(|e| (e.name.clone(), e.scope))
                            .collect()
                    };
                    assert_eq!(names(near), names(far), "{r}: {:?}", near.block);
                }
            }
            if let Some(o) = workspace.object(r) {
                json[0] += serde_json::to_string(&o.symbols).unwrap().len();
                texts[0] += text::symbols(&o.symbols).len();
            }
            json[1] += serde_json::to_string(&l).unwrap().len();
            texts[1] += text::logic(&l).len();
            procedures += l.procedures.len();
            for p in &l.procedures {
                effects += p.effects.len();
                inputs += p.effects.iter().map(|e| e.inputs.len()).sum::<usize>();
                via += p.effects.iter().filter(|e| !e.via.is_empty()).count();
                database += p
                    .effects
                    .iter()
                    .filter(|e| e.scope == m::DataScope::Database)
                    .count();
                walk(&p.body, &mut |s| {
                    globals += s
                        .reads
                        .iter()
                        .chain(&s.writes)
                        .filter(|a| a.scope == m::DataScope::Global)
                        .count();
                    tables += s.tables.len();
                    through += s.writes.iter().filter(|w| w.through.is_some()).count();
                });
            }
        }
        println!("{dir}: {} objects", roots.len());
    }
    println!(
        "all: {procedures} procedures, {complete} complete without other \
         objects, {effects} effects, {via} through calls, \
         {database} on database tables, {:.2} inputs per effect; {tables} table \
         accesses, {globals} global data accesses, {through} writes through field \
         symbols and references; {:.2?}, slowest {:.2?} {}",
        inputs as f64 / effects.max(1) as f64,
        started.elapsed(),
        slowest.0,
        slowest.1
    );
    println!(
        "text forms: symbols {:.1}x, logic {:.1}x shorter than the JSON",
        json[0] as f64 / texts[0].max(1) as f64,
        json[1] as f64 / texts[1].max(1) as f64
    );
    assert!(procedures > 0);
}

/// What an edge of the control flow says about a condition: the step with
/// it, and whether it is false.
type Outcome = (u32, bool);

/// The control flow of a procedure, to check its guards against.
struct Paths {
    /// for each step, by its position in the body, and the entry: where the
    /// edges go and what taking them says
    edges: Vec<Vec<(usize, Vec<Outcome>)>>,
    position: HashMap<u32, usize>,
}

impl Paths {
    fn new(p: &m::Procedure) -> Self {
        let mut position = HashMap::new();
        let mut whens: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut catches = HashSet::new();
        walk(&p.body, &mut |s| {
            position.insert(s.id, position.len());
            if s.kind == "Case" {
                whens.insert(s.id, s.children.iter().map(|w| w.id).collect());
            }
            if s.kind == "Catch" {
                catches.insert(s.id);
            }
        });
        let entry = position.len();
        let mut edges = vec![Vec::new(); entry + 1];
        for e in &p.flow {
            let Some(to) = e.to else { continue };
            let mut says = Vec::new();
            match (e.from, e.label.as_deref()) {
                (Some(from), Some("true" | "iterate")) => says.push((from, false)),
                (Some(from), Some("false")) => says.push((from, true)),
                (Some(from), Some("when" | "other")) => {
                    // the values of a CASE exclude each other
                    for w in whens.get(&from).into_iter().flatten() {
                        says.push((*w, *w != to));
                    }
                }
                _ => {}
            }
            if catches.contains(&to) {
                says.push((to, false));
            }
            let from = e.from.map_or(entry, |f| position[&f]);
            edges[from].push((position[&to], says));
        }
        Paths { edges, position }
    }

    /// The steps reached without any of the outcomes.
    fn reached(&self, without: &[Outcome]) -> Vec<bool> {
        let mut seen = vec![false; self.edges.len()];
        let mut queue = vec![self.edges.len() - 1];
        while let Some(n) = queue.pop() {
            for (to, says) in &self.edges[n] {
                if !seen[*to] && !says.iter().any(|o| without.contains(o)) {
                    seen[*to] = true;
                    queue.push(*to);
                }
            }
        }
        seen
    }
}

/// The guards of each step hold on every path to it: without the outcomes a
/// guard names, the control flow does not reach the step. The other way
/// round, an outcome each path to a step has is a guard of it, but for what
/// loops say about the statements after them.
#[test]
fn guards_agree_with_the_control_flow() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let list = std::fs::read_to_string(root.join("tests/corpus/corpora.txt")).unwrap();
    let mut files = Vec::new();
    let mut folders: Vec<_> = list
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with(['#', '!']))
        .flat_map(|l| l.split_whitespace().map(|d| root.join(d)))
        .filter(|p| p.exists())
        .collect();
    while let Some(dir) = folders.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|x| x == "abap") {
                files.push(path);
            }
        }
    }
    let next = AtomicUsize::new(0);
    let (guards, either, whole, missing) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Relaxed)) {
                    let source =
                        String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
                    for p in &abap_analysis::logic(&source).procedures {
                        let paths = Paths::new(p);
                        let live = paths.reached(&[]);
                        // a guard is on many steps, each is looked up once
                        let mut known: HashMap<Vec<Outcome>, Vec<bool>> = HashMap::new();
                        let mut singles: HashMap<u32, HashSet<Outcome>> = HashMap::new();
                        walk(&p.body, &mut |s| {
                            let at = paths.position[&s.id];
                            for g in &s.guards {
                                let any = if g.any.is_empty() {
                                    std::slice::from_ref(g)
                                } else {
                                    either.fetch_add(1, Relaxed);
                                    &g.any[..]
                                };
                                let outcomes: Vec<Outcome> =
                                    any.iter().map(|g| (g.statement, g.negated)).collect();
                                if let [one] = outcomes[..] {
                                    singles.entry(s.id).or_default().insert(one);
                                }
                                guards.fetch_add(1, Relaxed);
                                let reached = known
                                    .entry(outcomes)
                                    .or_insert_with_key(|o| paths.reached(o));
                                assert!(
                                    !live[at] || !reached[at],
                                    "{}:{}: {} does not have to hold: {}",
                                    path.display(),
                                    s.span.start.row,
                                    s.text,
                                    g.text
                                );
                            }
                        });
                        let outcomes: BTreeSet<Outcome> = paths
                            .edges
                            .iter()
                            .flatten()
                            .flat_map(|(_, says)| says.iter().copied())
                            .collect();
                        for o in outcomes {
                            let reached = paths.reached(&[o]);
                            walk(&p.body, &mut |s| {
                                let at = paths.position[&s.id];
                                if live[at] && !reached[at] && s.id != o.0 && relevant(p, s, o) {
                                    whole.fetch_add(1, Relaxed);
                                    if !singles.get(&s.id).is_some_and(|x| x.contains(&o)) {
                                        missing.fetch_add(1, Relaxed);
                                    }
                                }
                            });
                        }
                    }
                }
            });
        }
    });
    let missing = missing.into_inner();
    println!(
        "{} guards hold on every path, {} of them one of several conditions; \
         of {} outcomes every path has, {} are no guard",
        guards.into_inner(),
        either.into_inner(),
        whole.into_inner(),
        missing
    );
    assert_eq!(missing, 0);
}

/// Whether an outcome should be a guard of a step: it is about a condition,
/// and for a value a CASE does not have, no guard has the values it has.
fn relevant(p: &m::Procedure, s: &m::Step, o: Outcome) -> bool {
    let mut with_condition = false;
    let mut case = None;
    walk(&p.body, &mut |x| {
        with_condition |= x.id == o.0 && x.condition.is_some();
        if x.kind == "Case" && x.children.iter().any(|w| w.id == o.0) {
            case = Some(x);
        }
    });
    let (Some(case), true) = (case, o.1) else {
        return with_condition;
    };
    let value = |id: u32| case.children.iter().any(|w| w.id == id);
    let has_value = |g: &m::Guard| match g.any.is_empty() {
        true => !g.negated && value(g.statement),
        false => g.any.iter().all(|g| !g.negated && value(g.statement)),
    };
    with_condition && !value(s.id) && !s.guards.iter().any(has_value)
}
