//! MCP server: the analyses as tools for language models, over stdio.
//!
//! JSON-RPC 2.0, one message per line. Objects are loaded through the
//! source options of the command line (folders, SAP system, cache) and kept
//! while the server runs, so later questions about the same objects are fast.
//!
//! Speaks both generations of the protocol: since 2026-07-28 each request
//! names its version in `_meta`, before a session starts with `initialize`.
//! (<https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning>)

use std::io::{BufRead, Write};
use std::sync::{mpsc, Arc, Mutex};

use abap_analysis::abap_source::{ObjectKind, SourceRef};
use abap_analysis::{text, Workspace};
use abap_model as m;
use serde_json::{json, Value};

/// Protocol versions whose requests carry the version themselves, newest
/// first.
const STATELESS_VERSIONS: &[&str] = &["2026-07-28"];

/// Protocol versions that start with the `initialize` handshake, newest
/// first.
const HANDSHAKE_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Keys of `_meta` in requests and results of the stateless versions.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const UNSUPPORTED_VERSION: i32 = -32022;

/// How long a client may keep the tool list and the server description, in
/// milliseconds: they do not change while the server runs.
const FRESH_MS: u64 = 3_600_000;

/// Longest tool answer in characters; longer ones are cut, with a hint how
/// to ask for less. Keeps answers within what a model can take in.
const MAX_ANSWER: usize = 80_000;

const INSTRUCTIONS: &str = "Static analysis of ABAP code. Objects are named \
KIND:NAME: CLAS:ZCL_ORDERS, INTF:ZIF_X, PROG:ZREPORT (also includes), \
FUNC:Z_FM, FUGR:ZGROUP, TABL:BAPIRET2 (dictionary structures and tables), \
DTEL:XUBNAME, DOMA:XUBNAME (domains, from folders), TTYP:STRING_TABLE (table types), TYPE:ABAP (type groups), DDLS:I_COUNTRY (CDS views: get_symbols tells their sources and fields). Sources come from local folders and/or an SAP system and \
include SAP standard code. Start with get_symbols or get_logic for an \
object; follow calls with get_call_graph; read code with get_source, by \
procedure or the rows the other tools report.";

pub struct Server {
    workspace: Option<Workspace>,
    /// why there is no workspace
    no_workspace: String,
    sources: String,
}

impl Server {
    pub fn new(
        provider: Result<Box<dyn abap_analysis::abap_source::SourceProvider>, String>,
    ) -> Self {
        match provider {
            Ok(p) => Server {
                sources: p.describe(),
                workspace: Some(Workspace::new(p)),
                no_workspace: String::new(),
            },
            Err(e) => Server {
                sources: "none".to_string(),
                workspace: None,
                no_workspace: e,
            },
        }
    }

    /// Loads only the objects `follow` allows when following calls.
    pub fn with_follow(mut self, follow: abap_analysis::Follow) -> Self {
        self.workspace = self.workspace.map(|w| w.with_follow(follow));
        self
    }

    /// Serves requests from `input` until it ends, one after the other. A
    /// request cancelled before its turn is not worked on, and one cancelled
    /// at any time not answered.
    pub fn run(
        &self,
        input: impl BufRead + Send + 'static,
        mut output: impl Write,
    ) -> std::io::Result<()> {
        // read in a thread of its own, to see a cancellation while a
        // request is worked on
        let requests = Arc::new(Requests::default());
        let (tx, rx) = mpsc::channel::<std::io::Result<String>>();
        let seen = requests.clone();
        std::thread::spawn(move || {
            for line in input.lines() {
                if let Ok(line) = &line {
                    seen.read(line);
                }
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut send = |message: &Value| -> std::io::Result<()> {
            writeln!(output, "{message}")?;
            output.flush()
        };
        // subscriptions stay open until cancelled or the input ends
        let mut open = Vec::new();
        for line in rx {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let message = match serde_json::from_str::<Value>(&line) {
                Ok(message) => message,
                Err(e) => {
                    send(&error(Value::Null, -32700, &format!("parse error: {e}")))?;
                    continue;
                }
            };
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            if requests.cancelled(&id) {
                requests.done(&id);
                continue;
            }
            let answer = self.handle(&message);
            if answer.as_ref().is_some_and(|a| a.get("method").is_some()) {
                open.push(id.clone());
            } else if requests.done(&id) {
                continue;
            }
            if let Some(answer) = answer {
                send(&answer)?;
            }
        }
        for id in open.into_iter().filter(|id| !requests.done(id)) {
            send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"resultType": "complete", "_meta": {META_SUBSCRIPTION: id}},
            }))?;
        }
        Ok(())
    }

    /// The answer to one message: a response, or for a subscription the
    /// notification that opens it; `None` for notifications.
    pub fn handle(&self, message: &Value) -> Option<Value> {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // a response, which this server never asks for
            if message.get("result").is_some() || message.get("error").is_some() {
                return None;
            }
            return Some(error(Value::Null, INVALID_REQUEST, "not a request"));
        };
        let id = message.get("id")?.clone();
        if !id.is_string() && !id.is_number() {
            return Some(error(
                Value::Null,
                INVALID_REQUEST,
                "the id of a request is a string or a number",
            ));
        }
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let stateless = match stateless(method, &params) {
            Ok(s) => s,
            Err(e) => return Some(json!({"jsonrpc": "2.0", "id": id, "error": e})),
        };
        let mut result = match method {
            "initialize" if !stateless => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked
                    .filter(|v| HANDSHAKE_VERSIONS.contains(v))
                    .unwrap_or(HANDSHAKE_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": server_info(),
                    "instructions": self.instructions(),
                })
            }
            "ping" if !stateless => json!({}),
            "server/discover" if stateless => json!({
                "supportedVersions": supported_versions(),
                "capabilities": {"tools": {}},
                "instructions": self.instructions(),
                "ttlMs": FRESH_MS,
                // the instructions name the folders and the SAP system
                "cacheScope": "private",
            }),
            "tools/list" if stateless => {
                json!({"tools": tools(), "ttlMs": FRESH_MS, "cacheScope": "public"})
            }
            "tools/list" => json!({"tools": tools()}),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.call(name, &args) {
                    Ok(text) => tool_result(&text, false),
                    Err(Failure::Tool(e)) => tool_result(&e, true),
                    Err(Failure::Unknown) => {
                        return Some(error(id, INVALID_PARAMS, &format!("unknown tool {name}")))
                    }
                }
            }
            // nothing this server has changes: a subscription to nothing
            "subscriptions/listen" if stateless => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/subscriptions/acknowledged",
                    "params": {"_meta": {META_SUBSCRIPTION: id}, "notifications": {}},
                }))
            }
            _ => {
                return Some(error(
                    id,
                    METHOD_NOT_FOUND,
                    &format!("method not found: {method}"),
                ))
            }
        };
        if stateless {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({META_SERVER: server_info()});
        }
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn instructions(&self) -> String {
        format!("{INSTRUCTIONS} Sources: {}.", self.sources)
    }

    fn call(&self, name: &str, args: &Value) -> Result<String, Failure> {
        match name {
            "get_source" => self.source(args),
            "get_symbols" if self.reference(args)?.kind == ObjectKind::Ddls => {
                let r = self.reference(args)?;
                let unit = self
                    .workspace()?
                    .unit(&r)
                    .ok_or_else(|| self.not_found(&r))?;
                let d = abap_analysis::cds(unit.file.source());
                Ok(match Detail::of(args) {
                    Detail::Full => compact(&d),
                    Detail::Summary => cut_text(text::cds(&d)),
                })
            }
            "get_symbols" => {
                let object = self.object(args)?;
                Ok(match Detail::of(args) {
                    Detail::Full => compact(&object.symbols),
                    Detail::Summary => cut_text(text::symbols(&object.symbols)),
                })
            }
            "get_call_graph" => self.call_graph(args),
            "get_logic" => self.logic(args),
            "get_db_access" => {
                let object = self.object(args)?;
                let units: Vec<(String, Vec<m::DbAccess>)> = object
                    .units
                    .iter()
                    .map(|u| {
                        (
                            u.reference.to_string(),
                            abap_analysis::db_access_of(&u.file),
                        )
                    })
                    .filter(|(_, a)| !a.is_empty())
                    .collect();
                if Detail::of(args) == Detail::Full {
                    let units: Vec<Value> = units
                        .iter()
                        .map(|(u, a)| json!({"unit": u, "accesses": a}))
                        .collect();
                    return Ok(compact(&units));
                }
                let mut out = String::new();
                for (unit, accesses) in &units {
                    out.push_str(&format!("{unit}\n{}", text::db_access(accesses)));
                }
                if out.is_empty() {
                    out.push_str("no database access");
                }
                Ok(cut_text(out))
            }
            "find_implementations" => {
                let interface = string(args, "interface")?;
                let classes = self.workspace()?.implementations(&interface);
                Ok(compact(&classes))
            }
            "find_badi_implementations" => {
                let name = string(args, "badi")?;
                let ws = self.workspace()?;
                let badi = ws
                    .badi(&name)
                    .or_else(|| ws.classic_badi(&name))
                    .or_else(|| ws.exit_badi(&name));
                Ok(match badi {
                    Some(b) => compact(&b),
                    None => format!("no BAdI {} known", name.to_ascii_uppercase()),
                })
            }
            "find_subclasses" => {
                let class = string(args, "class")?;
                let classes = self.workspace()?.subclasses(&class);
                Ok(compact(&classes))
            }
            "analyze_source" => {
                let source = string(args, "source")?;
                let analysis = args
                    .get("analysis")
                    .and_then(Value::as_str)
                    .unwrap_or("symbols");
                let full = Detail::of(args) == Detail::Full;
                Ok(match analysis {
                    "symbols" if full => compact(&abap_analysis::symbols(&source)),
                    "symbols" => cut_text(text::symbols(&abap_analysis::symbols(&source))),
                    "calls" if full => compact(&abap_analysis::calls(&source)),
                    "calls" => cut_text(text::calls(&abap_analysis::calls(&source))),
                    "db" if full => compact(&abap_analysis::db_access(&source)),
                    "db" => cut_text(text::db_access(&abap_analysis::db_access(&source))),
                    "logic" => {
                        let mut logic = abap_analysis::logic(&source);
                        filter_procedures(&mut logic, args);
                        logic_answer(&logic, Detail::of(args))
                    }
                    "statements" => compact(&abap_analysis::statements(&source)),
                    "cds" if full => compact(&abap_analysis::cds(&source)),
                    "cds" => cut_text(text::cds(&abap_analysis::cds(&source))),
                    other => return Err(Failure::Tool(format!("unknown analysis {other}"))),
                })
            }
            _ => Err(Failure::Unknown),
        }
    }

    fn workspace(&self) -> Result<&Workspace, Failure> {
        self.workspace.as_ref().ok_or_else(|| {
            Failure::Tool(format!(
                "no sources configured ({}); start the server with --src folders and/or \
                 an SAP system (--adt-url, ABAP_ADT_USER, ABAP_ADT_PASSWORD), or use analyze_source",
                self.no_workspace
            ))
        })
    }

    fn reference(&self, args: &Value) -> Result<SourceRef, Failure> {
        string(args, "object")?.parse().map_err(Failure::Tool)
    }

    fn object(&self, args: &Value) -> Result<std::sync::Arc<abap_analysis::Object>, Failure> {
        let r = self.reference(args)?;
        self.workspace()?.root(&r).ok_or_else(|| self.not_found(&r))
    }

    fn not_found(&self, r: &SourceRef) -> Failure {
        let errors = self
            .workspace
            .as_ref()
            .map(|w| w.errors())
            .unwrap_or_default();
        let mut text = format!("{r} not found in {}", self.sources);
        if let Some(e) = errors.iter().rev().find(|e| e.object == r.to_string()) {
            text.push_str(&format!(": {}", e.cause));
        }
        Failure::Tool(text)
    }

    fn source(&self, args: &Value) -> Result<String, Failure> {
        let r = self.reference(args)?;
        if let Some(wanted) = args.get("procedure").and_then(Value::as_str) {
            return self.procedure_source(args, wanted);
        }
        // dictionary types come as their DDL source or XML
        let unit = self
            .workspace()?
            .unit(&r)
            .ok_or_else(|| self.not_found(&r))?;
        let first = number(args, "start_row").unwrap_or(1).max(1);
        let last = number(args, "end_row").unwrap_or(u64::MAX);
        let mut out = format!("{} ({})\n", r, unit.origin);
        for (i, line) in unit.file.lexed.source.lines().enumerate() {
            let row = i as u64 + 1;
            if row >= first && row <= last {
                out.push_str(&format!("{row:>5}| {line}\n"));
            }
        }
        if r.kind == ObjectKind::Clas && r.part.is_none() {
            out.push_str(
                "\nlocal classes and types of a global class are in its parts: \
                 CLAS:NAME/definitions, /implementations, /macros, /testclasses\n",
            );
        }
        Ok(out)
    }

    /// The source of one procedure, from whichever source of the object has
    /// it: an include, or the local classes of a class.
    fn procedure_source(&self, args: &Value, wanted: &str) -> Result<String, Failure> {
        let object = self.object(args)?;
        let mut out = String::new();
        for u in &object.units {
            let blocks = abap_analysis::statement_blocks(&u.file);
            let mut rows: Option<(m::BlockRef, u32, u32)> = None;
            let mut found = Vec::new();
            for (b, s) in blocks.into_iter().zip(&u.file.statements) {
                // comments in event blocks belong to no block
                if matches!(s.kind.as_str(), "Comment" | "Empty") {
                    continue;
                }
                let b = b.filter(|b| is_procedure(b, wanted));
                let (Some(first), Some(last)) = (s.tokens.first(), s.tokens.last()) else {
                    continue;
                };
                let first = u.file.lexed.tokens[*first].start.row;
                let last = u.file.lexed.tokens[*last].start.row;
                match (&mut rows, b) {
                    (Some((block, _, end)), Some(b)) if *block == b => *end = last,
                    (_, b) => {
                        found.extend(std::mem::replace(&mut rows, b.map(|b| (b, first, last))))
                    }
                }
            }
            found.extend(rows);
            if found.is_empty() {
                continue;
            }
            out.push_str(&format!("{} ({})\n", u.reference, u.origin));
            let lines: Vec<&str> = u.file.lexed.source.lines().collect();
            for (_, first, last) in found {
                for row in first..=last {
                    let line = lines.get(row as usize - 1).copied().unwrap_or_default();
                    out.push_str(&format!("{row:>5}| {line}\n"));
                }
            }
        }
        if out.is_empty() {
            return Err(Failure::Tool(format!(
                "no procedure {wanted} in {}; get_symbols lists what it has, \
                 an inherited method is in the superclass",
                self.reference(args)?
            )));
        }
        Ok(out)
    }

    fn call_graph(&self, args: &Value) -> Result<String, Failure> {
        let objects: Vec<SourceRef> = match args.get("objects") {
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_str().unwrap_or("").parse())
                .collect::<Result<_, _>>()
                .map_err(Failure::Tool)?,
            _ => vec![string(args, "objects")?.parse().map_err(Failure::Tool)?],
        };
        let depth = number(args, "depth").unwrap_or(1).min(5) as u32;
        let graph = self.workspace()?.call_graph(&objects, depth);
        if Detail::of(args) == Detail::Full {
            return Ok(compact(&graph));
        }
        Ok(cut_text(format!(
            "depth {depth}; {}",
            text::call_graph(&graph)
        )))
    }

    fn logic(&self, args: &Value) -> Result<String, Failure> {
        let r = self.reference(args)?;
        // answers grow fast with depth: only the object itself by default
        let depth = number(args, "depth").unwrap_or(0).min(5) as u32;
        let mut logic = self.workspace()?.logic(&r, depth);
        if logic.procedures.is_empty() && self.workspace()?.object(&r).is_none() {
            return Err(self.not_found(&r));
        }
        filter_procedures(&mut logic, args);
        Ok(logic_answer(&logic, Detail::of(args)))
    }
}

/// The requests read and not answered yet, and those of them the client
/// cancelled.
#[derive(Default)]
struct Requests {
    /// their ids, with whether they are cancelled
    ids: Mutex<Vec<(Value, bool)>>,
}

impl Requests {
    /// Notes a request, or the cancellation of one; that of an unknown or
    /// answered request is ignored.
    fn read(&self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let mut ids = self.ids.lock().unwrap();
        if message.get("method").and_then(Value::as_str) == Some("notifications/cancelled") {
            let id = message.pointer("/params/requestId");
            if let Some(r) = ids.iter_mut().find(|(i, _)| Some(i) == id) {
                r.1 = true;
            }
        } else if let Some(id) = message.get("id") {
            ids.push((id.clone(), false));
        }
    }

    fn cancelled(&self, id: &Value) -> bool {
        self.ids.lock().unwrap().contains(&(id.clone(), true))
    }

    /// Forgets a request; whether it was cancelled.
    fn done(&self, id: &Value) -> bool {
        let mut ids = self.ids.lock().unwrap();
        ids.iter()
            .position(|(i, _)| i == id)
            .is_some_and(|k| ids.remove(k).1)
    }
}

/// Whether a request is one of the stateless versions, by its `_meta`; the
/// error object for a version not supported or metadata missing.
fn stateless(method: &str, params: &Value) -> Result<bool, Value> {
    let invalid = |key: &str| json!({"code": INVALID_PARAMS, "message": format!("missing or invalid _meta key {key}")});
    let meta = |key: &str| params.get("_meta").and_then(|m| m.get(key));
    let discover = method == "server/discover";
    match meta(META_VERSION) {
        None if discover || meta(META_CLIENT).is_some() || meta(META_CAPABILITIES).is_some() => {
            Err(invalid(META_VERSION))
        }
        None => Ok(false),
        Some(Value::String(v)) if STATELESS_VERSIONS.contains(&v.as_str()) => {
            match meta(META_CAPABILITIES) {
                Some(Value::Object(_)) => Ok(true),
                _ => Err(invalid(META_CAPABILITIES)),
            }
        }
        Some(Value::String(v)) if HANDSHAKE_VERSIONS.contains(&v.as_str()) && !discover => {
            Ok(false)
        }
        Some(Value::String(v)) => Err(json!({
            "code": UNSUPPORTED_VERSION,
            "message": "Unsupported protocol version",
            "data": {"supported": supported_versions(), "requested": v},
        })),
        Some(_) => Err(invalid(META_VERSION)),
    }
}

/// All versions, newest first: a client without a common stateless one sees
/// that it can start with `initialize`.
fn supported_versions() -> Vec<&'static str> {
    [STATELESS_VERSIONS, HANDSHAKE_VERSIONS].concat()
}

fn server_info() -> Value {
    json!({
        "name": "abap-parser",
        "title": "ABAP parser",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

enum Failure {
    /// reported to the model as a failed tool call
    Tool(String),
    Unknown,
}

#[derive(PartialEq, Clone, Copy)]
enum Detail {
    Summary,
    Full,
}

impl Detail {
    fn of(args: &Value) -> Detail {
        match args.get("detail").and_then(Value::as_str) {
            Some("full") => Detail::Full,
            _ => Detail::Summary,
        }
    }
}

/// Whether a block is the procedure `wanted`: `name`, `class->name` or
/// `class=>name`, case insensitive.
fn is_procedure(block: &m::BlockRef, wanted: &str) -> bool {
    let (class, name) = match wanted.split_once("->").or_else(|| wanted.split_once("=>")) {
        Some((c, n)) => (Some(c), n),
        None => (None, wanted),
    };
    block.name.eq_ignore_ascii_case(name)
        && class.is_none_or(|c| {
            block
                .class
                .as_deref()
                .is_some_and(|x| x.eq_ignore_ascii_case(c))
        })
}

/// Keeps the procedures named by the `procedure` argument.
fn filter_procedures(logic: &mut m::FileLogic, args: &Value) {
    let Some(wanted) = args.get("procedure").and_then(Value::as_str) else {
        return;
    };
    logic.procedures.retain(|p| is_procedure(&p.block, wanted));
    // only the views these procedures access
    let mut tables = std::collections::HashSet::new();
    let mut todo: Vec<&m::Step> = logic.procedures.iter().flat_map(|p| &p.body).collect();
    while let Some(s) = todo.pop() {
        tables.extend(s.tables.iter().map(|t| t.name.as_str()));
        todo.extend(&s.children);
    }
    logic.views.retain(|v| tables.contains(v.name.as_str()));
}

fn logic_answer(logic: &m::FileLogic, detail: Detail) -> String {
    match detail {
        Detail::Full => compact(logic),
        Detail::Summary if logic.procedures.is_empty() => "no procedures".to_string(),
        Detail::Summary => cut_text(text::logic(logic)),
    }
}

/// Compact JSON, cut at [`MAX_ANSWER`].
fn compact(value: &impl serde::Serialize) -> String {
    cut_text(serde_json::to_string(value).expect("serializes"))
}

/// The text, cut at [`MAX_ANSWER`] with a hint how to ask for less.
fn cut_text(text: String) -> String {
    if text.len() <= MAX_ANSWER {
        return text;
    }
    let mut end = MAX_ANSWER;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... cut at {MAX_ANSWER} of {} characters; ask for less, e.g. one procedure, \
         a smaller depth or a row range",
        &text[..end],
        text.len()
    )
}

fn string(args: &Value, name: &str) -> Result<String, Failure> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Failure::Tool(format!("missing argument {name}")))
}

fn number(args: &Value, name: &str) -> Option<u64> {
    args.get(name).and_then(Value::as_u64)
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tools() -> Value {
    let object = json!({
        "type": "string",
        "description": "KIND:NAME, e.g. CLAS:ZCL_ORDERS, INTF:ZIF_X, PROG:ZREPORT, FUNC:Z_FM, FUGR:ZGROUP, DDLS:I_COUNTRY",
    });
    let detail = json!({
        "type": "string",
        "enum": ["summary", "full"],
        "description": "summary (default): compact text, definitions written like ABAP, one line per call or access, rows to read with get_source; full: the complete model as JSON",
    });
    let depth = json!({
        "type": "integer",
        "minimum": 0,
        "maximum": 5,
        "description": "how many hops calls into other objects are followed (default 1)",
    });
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    json!([
        {
            "name": "get_source",
            "title": "ABAP source",
            "description": "Source code of an object with row numbers; name a procedure to read only that. A global class's local classes are in CLAS:NAME/implementations and /definitions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "object": object,
                    "procedure": {"type": "string", "description": "only this procedure (method, form, function module), from any source of the object: name, class->name or class=>name; far shorter than the whole object"},
                    "start_row": {"type": "integer", "minimum": 1},
                    "end_row": {"type": "integer", "minimum": 1},
                },
                "required": ["object"],
            },
            "annotations": read_only,
        },
        {
            "name": "get_symbols",
            "title": "Structure of an object",
            "description": "Classes, interfaces, methods with signatures, attributes, types, forms, function modules and declarations of all sources of an object, written like their ABAP definitions with rows.",
            "inputSchema": {"type": "object", "properties": {"object": object, "detail": detail}, "required": ["object"]},
            "annotations": read_only,
        },
        {
            "name": "get_call_graph",
            "title": "Calls",
            "description": "Calls from the given objects: methods, function modules, forms, programs, transactions, with the calling procedure and row. Calls into other objects are followed up to depth hops.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "objects": {"type": "array", "items": object, "minItems": 1},
                    "depth": depth,
                    "detail": detail,
                },
                "required": ["objects"],
            },
            "annotations": read_only,
        },
        {
            "name": "get_logic",
            "title": "What procedures do",
            "description": "Per procedure (method, form, function module): parameters and effects, i.e. the data, parameters and database tables written, by which statements, under which conditions, from which inputs; effects of called procedures included, for instance methods also their redefinitions in subclasses. The lines 'view X reads ...' at the top give the database tables behind the views (CDS or SE11) the code reads. 'calls not followed' names the calls whose effects are missing from the answer: those into other objects are followed with a greater depth. detail=full gives every statement with conditions, data read and written, and the control flow.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "object": object,
                    "procedure": {"type": "string", "description": "only this procedure: name, class->name or class=>name"},
                    "depth": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 5,
                        "description": "how many hops calls into other objects are followed for their effects (default 0: calls within the object only)",
                    },
                    "detail": detail,
                },
                "required": ["object"],
            },
            "annotations": read_only,
        },
        {
            "name": "get_db_access",
            "title": "Database access",
            "description": "Open SQL and native SQL statements of an object, one line each: row, procedure, operation, tables, statement. detail=full adds fields, joins, conditions and targets as JSON. Tables read without SQL (logical database, HR_READ_INFOTYPE, PNP macros) and those of called procedures are only in get_logic.",
            "inputSchema": {"type": "object", "properties": {"object": object, "detail": detail}, "required": ["object"]},
            "annotations": read_only,
        },
        {
            "name": "find_implementations",
            "title": "Implementations of an interface",
            "description": "Global classes implementing an interface.",
            "inputSchema": {
                "type": "object",
                "properties": {"interface": {"type": "string", "description": "e.g. ZIF_REPOSITORY"}},
                "required": ["interface"],
            },
            "annotations": read_only,
        },
        {
            "name": "find_badi_implementations",
            "title": "Implementations of a BAdI",
            "description": "A BAdI by its name (GET BADI / CALL BADI) or a classic BAdI by its interface (IF_EX_...) or its name (exit_name of cl_exithandler=>get_instance): its interface, the classes of its active implementations and its fallback class. get_logic follows calls into these classes only.",
            "inputSchema": {
                "type": "object",
                "properties": {"badi": {"type": "string", "description": "e.g. BADI_SD_SALES or IF_EX_BADI_SD_SALES"}},
                "required": ["badi"],
            },
            "annotations": read_only,
        },
        {
            "name": "find_subclasses",
            "title": "Subclasses of a class",
            "description": "Global classes inheriting directly from a class. get_logic follows calls into their redefinitions.",
            "inputSchema": {
                "type": "object",
                "properties": {"class": {"type": "string", "description": "e.g. ZCL_DOCUMENT"}},
                "required": ["class"],
            },
            "annotations": read_only,
        },
        {
            "name": "analyze_source",
            "title": "Analyze ABAP text",
            "description": "Analyzes ABAP code given as text, without loading anything: symbols, calls, db, logic, statements or cds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": {"type": "string"},
                    "analysis": {"type": "string", "enum": ["symbols", "calls", "db", "logic", "statements", "cds"]},
                    "procedure": {"type": "string"},
                    "detail": detail,
                },
                "required": ["source"],
            },
            "annotations": read_only,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use abap_analysis::abap_source::MemoryProvider;

    fn server() -> Server {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::class("ZCL_ORDERS"),
            "CLASS zcl_orders DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS save IMPORTING iv_id TYPE i.
ENDCLASS.
CLASS zcl_orders IMPLEMENTATION.
  METHOD save.
    IF iv_id > 0.
      UPDATE zorders SET status = 'S' WHERE id = iv_id.
      CALL FUNCTION 'Z_LOG'.
    ENDIF.
  ENDMETHOD.
ENDCLASS.",
        );
        p.insert(
            SourceRef::new(ObjectKind::Prog, "ZREP"),
            "REPORT zrep.\nINCLUDE zrep_f01.\nSTART-OF-SELECTION.\n\" note\n  PERFORM f.\n",
        );
        p.insert(
            SourceRef::new(ObjectKind::Prog, "ZREP_F01"),
            "FORM f.\n\" note\nENDFORM.\n",
        );
        p.insert_badi(abap_analysis::abap_source::Badi {
            name: "ZBADI_ORDER".into(),
            interface: Some("ZIF_BADI_ORDER".into()),
            implementations: vec!["ZCL_ORDER_CHECK".into()],
            fallback: None,
            classic: false,
        });
        Server::new(Ok(Box::new(p)))
    }

    #[test]
    fn badi_implementations() {
        let s = server();
        let (text, err) = call(
            &s,
            "find_badi_implementations",
            json!({"badi": "zbadi_order"}),
        );
        assert!(!err);
        assert!(text.contains(r#""interface":"ZIF_BADI_ORDER""#), "{text}");
        assert!(text.contains("ZCL_ORDER_CHECK"), "{text}");
        let (text, _) = call(&s, "find_badi_implementations", json!({"badi": "znone"}));
        assert_eq!(text, "no BAdI ZNONE known");
    }

    /// A request of version 2026-07-28.
    fn request(id: Value, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({META_VERSION: "2026-07-28", META_CAPABILITIES: {}});
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[test]
    fn stateless_requests() {
        let s = server();
        let ask =
            |method: &str, params: Value| s.handle(&request(json!("r1"), method, params)).unwrap();
        let r = ask("server/discover", json!({}));
        assert_eq!(r["id"], "r1");
        assert_eq!(r["result"]["supportedVersions"][0], "2026-07-28");
        assert_eq!(r["result"]["supportedVersions"][1], "2025-11-25");
        assert_eq!(r["result"]["resultType"], "complete");
        assert_eq!(r["result"]["cacheScope"], "private");
        assert_eq!(r["result"]["_meta"][META_SERVER]["name"], "abap-parser");
        assert!(r["result"]["instructions"].is_string());

        // no handshake before
        let r = ask("tools/list", json!({}));
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 9);
        assert_eq!(r["result"]["cacheScope"], "public");
        assert!(r["result"]["ttlMs"].is_u64());
        let r = ask(
            "tools/call",
            json!({"name": "get_symbols", "arguments": {"object": "CLAS:ZCL_ORDERS"}}),
        );
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["resultType"], "complete");

        // gone in this version
        for method in ["initialize", "ping", "nope"] {
            assert_eq!(ask(method, json!({}))["error"]["code"], -32601, "{method}");
        }
        let r = ask("tools/call", json!({"name": "nope"}));
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn versions_and_metadata_of_requests() {
        let s = server();
        let ask = |method: &str, meta: Value| {
            s.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": method,
                "params": {"_meta": meta}}))
                .unwrap()
        };
        let r = ask(
            "tools/list",
            json!({META_VERSION: "2099-01-01", META_CAPABILITIES: {}}),
        );
        assert_eq!(r["error"]["code"], -32022);
        assert_eq!(r["error"]["data"]["requested"], "2099-01-01");
        assert_eq!(r["error"]["data"]["supported"][0], "2026-07-28");
        for (method, meta) in [
            ("tools/list", json!({META_VERSION: "2026-07-28"})),
            (
                "tools/list",
                json!({META_VERSION: 1, META_CAPABILITIES: {}}),
            ),
            ("tools/list", json!({META_CAPABILITIES: {}})),
            ("server/discover", json!({})),
        ] {
            assert_eq!(ask(method, meta.clone())["error"]["code"], -32602, "{meta}");
        }
        // clients of a session: only their own metadata, the old results
        let r = ask("tools/list", json!({"progressToken": 7}));
        assert!(r["result"]["tools"].is_array());
        assert!(r["result"].get("resultType").is_none());
        assert_eq!(ask("ping", json!({}))["result"], json!({}));

        // the newest handshake version for one not known
        for (asked, got) in [("2025-11-25", "2025-11-25"), ("1999-01-01", "2025-11-25")] {
            let r = s
                .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": asked, "capabilities": {}}}))
                .unwrap();
            assert_eq!(r["result"]["protocolVersion"], got);
        }
    }

    #[test]
    fn messages_that_are_no_requests() {
        let s = server();
        let code = |m: Value| s.handle(&m).map(|r| r["error"]["code"].clone());
        assert_eq!(code(json!([])), Some(json!(-32600)));
        assert_eq!(
            code(json!({"jsonrpc": "2.0", "id": 1})),
            Some(json!(-32600))
        );
        assert_eq!(
            code(json!({"jsonrpc": "2.0", "id": null, "method": "ping"})),
            Some(json!(-32600))
        );
        // answers to nothing, and notifications
        assert_eq!(code(json!({"jsonrpc": "2.0", "id": 1, "result": {}})), None);
        assert_eq!(
            code(json!({"jsonrpc": "2.0", "method": "notifications/cancelled"})),
            None
        );
    }

    /// The answers of a server to these messages.
    fn session(messages: &[Value]) -> Vec<Value> {
        let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
        let mut out = Vec::new();
        server()
            .run(std::io::Cursor::new(input.into_bytes()), &mut out)
            .unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn subscriptions_open_and_close() {
        let listen = |id: u32| {
            request(
                json!(id),
                "subscriptions/listen",
                json!({"notifications": {"toolsListChanged": true}}),
            )
        };
        let out = session(&[listen(1), request(json!(2), "tools/list", json!({}))]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["method"], "notifications/subscriptions/acknowledged");
        assert_eq!(out[0]["params"]["_meta"][META_SUBSCRIPTION], 1);
        assert_eq!(out[0]["params"]["notifications"], json!({}));
        assert_eq!(out[1]["id"], 2);
        // the end of the input closes it
        assert_eq!(out[2]["id"], 1);
        assert_eq!(out[2]["result"]["_meta"][META_SUBSCRIPTION], 1);
    }

    #[test]
    fn cancelled_requests_get_no_answer() {
        let requests = Requests::default();
        let cancel = |id: Value| {
            requests.read(
                &json!({"method": "notifications/cancelled", "params": {"requestId": id}})
                    .to_string(),
            )
        };
        requests.read(r#"{"id": 1, "method": "ping"}"#);
        requests.read(r#"{"id": "1", "method": "ping"}"#);
        cancel(json!("1"));
        assert!(!requests.cancelled(&json!(1)));
        assert!(requests.cancelled(&json!("1")));
        assert!(requests.done(&json!("1")));
        assert!(!requests.done(&json!(1)));
        // answered or unknown: ignored, the id can be used again
        cancel(json!(1));
        requests.read(r#"{"id": 1, "method": "ping"}"#);
        assert!(!requests.cancelled(&json!(1)));
    }

    fn call(s: &Server, tool: &str, args: Value) -> (String, bool) {
        let r = s
            .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": args}}))
            .unwrap();
        let result = &r["result"];
        (
            result["content"][0]["text"].as_str().unwrap().to_string(),
            result["isError"].as_bool().unwrap(),
        )
    }

    #[test]
    fn handshake_and_tool_list() {
        let s = server();
        let r = s
            .handle(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {}}}))
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        // notifications get no answer
        assert!(s
            .handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .is_none());
        let r = s
            .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .unwrap();
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "get_source",
                "get_symbols",
                "get_call_graph",
                "get_logic",
                "get_db_access",
                "find_implementations",
                "find_badi_implementations",
                "find_subclasses",
                "analyze_source"
            ]
        );
        let r = s
            .handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "nope"}))
            .unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn tools_answer() {
        let s = server();
        let (text, err) = call(
            &s,
            "get_source",
            json!({"object": "CLAS:ZCL_ORDERS", "start_row": 6, "end_row": 7}),
        );
        assert!(!err);
        assert!(
            text.contains("    6|   METHOD save.\n    7|     IF iv_id > 0.\n"),
            "{text}"
        );
        assert!(!text.contains("ENDCLASS"));
        let source = |args: Value| call(&s, "get_source", args);
        for name in ["SAVE", "zcl_orders->save"] {
            let (text, err) = source(json!({"object": "CLAS:ZCL_ORDERS", "procedure": name}));
            assert!(!err);
            assert!(text.contains("\n    6|   METHOD save.\n"), "{text}");
            assert!(text.ends_with("\n   11|   ENDMETHOD.\n"), "{text}");
        }
        // a form in an include of the program, an event with a comment
        let (text, _) = source(json!({"object": "PROG:ZREP", "procedure": "f"}));
        assert!(text.starts_with("PROG:ZREP_F01"), "{text}");
        assert!(
            text.ends_with("    1| FORM f.\n    2| \" note\n    3| ENDFORM.\n"),
            "{text}"
        );
        let (text, _) = source(json!({"object": "PROG:ZREP", "procedure": "start-of-selection"}));
        assert!(
            text.ends_with("    3| START-OF-SELECTION.\n    4| \" note\n    5|   PERFORM f.\n"),
            "{text}"
        );
        let (text, err) = source(json!({"object": "CLAS:ZCL_ORDERS", "procedure": "nope"}));
        assert!(err);
        assert!(
            text.starts_with("no procedure nope in CLAS:ZCL_ORDERS"),
            "{text}"
        );

        let (text, _) = call(
            &s,
            "get_call_graph",
            json!({"objects": ["CLAS:ZCL_ORDERS"]}),
        );
        assert!(
            text.contains("9 zcl_orders->save: function Z_LOG (unresolved: missing)"),
            "{text}"
        );
        assert!(text.contains("missing: FUNC:Z_LOG"), "{text}");

        let (text, _) = call(
            &s,
            "get_logic",
            json!({"object": "CLAS:ZCL_ORDERS", "procedure": "zcl_orders->save"}),
        );
        assert!(
            text.starts_with("zcl_orders->save 6-11 in CLAS:ZCL_ORDERS\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "  writes ZORDERS (database table) at 8; from iv_id\n  calls not followed (other object): function Z_LOG at 9\n  statements:\n    8 UPDATE zorders SET status = 'S' WHERE id = iv_id.  when iv_id > 0\n"
            ),
            "{text}"
        );
        let (text, _) = call(
            &s,
            "get_logic",
            json!({"object": "CLAS:ZCL_ORDERS", "detail": "full"}),
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["procedures"][0]["block"]["name"], "save");

        let (text, _) = call(&s, "get_symbols", json!({"object": "CLAS:ZCL_ORDERS"}));
        assert!(
            text.contains("    METHODS save IMPORTING iv_id TYPE i.  \" 3\n"),
            "{text}"
        );

        let (text, _) = call(&s, "get_db_access", json!({"object": "CLAS:ZCL_ORDERS"}));
        assert!(
            text.contains("CLAS:ZCL_ORDERS\n      8 zcl_orders->save: update zorders | UPDATE"),
            "{text}"
        );

        let (text, err) = call(&s, "get_symbols", json!({"object": "CLAS:ZCL_MISSING"}));
        assert!(err);
        assert!(text.starts_with("CLAS:ZCL_MISSING not found"), "{text}");

        let (text, err) = call(
            &s,
            "analyze_source",
            json!({"source": "FORM f.\n  CALL FUNCTION 'X'.\nENDFORM.", "analysis": "calls"}),
        );
        assert!(!err);
        assert_eq!(text, "      2 form f: function X (unresolved)\n");
    }

    #[test]
    fn cds_views() {
        let mut p = MemoryProvider::new();
        p.insert(
            SourceRef::data_definition("ZI_COUNTRY"),
            "define view entity ZI_Country as select from t005 { key land1 as Country }",
        );
        let s = Server::new(Ok(Box::new(p)));
        let (text, err) = call(&s, "get_symbols", json!({"object": "DDLS:ZI_COUNTRY"}));
        assert!(!err, "{text}");
        assert!(
            text.contains("  from T005\n    key Country = T005.LAND1\n"),
            "{text}"
        );
        let (text, _) = call(
            &s,
            "get_symbols",
            json!({"object": "DDLS:ZI_COUNTRY", "detail": "full"}),
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["sources"][0]["name"], "T005");
    }

    #[test]
    fn without_sources() {
        let s = Server::new(Err("no source".to_string()));
        let (text, err) = call(&s, "get_symbols", json!({"object": "CLAS:ZCL_X"}));
        assert!(err);
        assert!(text.contains("--src"), "{text}");
        let (_, err) = call(&s, "analyze_source", json!({"source": "REPORT z."}));
        assert!(!err);
    }
}
