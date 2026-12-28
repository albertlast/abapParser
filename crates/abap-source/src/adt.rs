//! Sources from an SAP system through the ABAP Development Tools REST API,
//! the same endpoints Eclipse ADT and vscode_abap_remote_fs use. Only reads.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::cache::{completeness, mark_incomplete};
use crate::tables::{self, first_column, group_program, is_name, HookSource, Query, Rows};
use crate::{
    Badi, ClassPart, Hook, ObjectKind, Result, Source, SourceError, SourceProvider, SourceRef,
};

#[derive(Debug, Clone)]
pub struct AdtConfig {
    /// e.g. `https://sap.example.com:44300`
    pub url: String,
    pub user: String,
    pub password: String,
    /// `sap-client`, e.g. `100`
    pub client: Option<String>,
    /// `sap-language`, e.g. `EN`
    pub language: Option<String>,
    /// skip TLS certificate checks; only for test systems with self-signed certificates
    pub insecure: bool,
    pub timeout: Duration,
    pub proxy: AdtProxy,
}

/// How requests reach the SAP system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AdtProxy {
    /// through the proxy of `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY`
    /// (also lower case, the first set), except for hosts in `NO_PROXY`;
    /// directly when none is set
    #[default]
    Environment,
    /// directly, whatever the environment says
    Off,
    /// through this proxy, like `http://proxy:8080`, for every host
    Url(String),
}

/// The variables a proxy is taken from, in the order ureq reads them.
const PROXY_VARIABLES: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// The proxy of `config`, and how errors name it: its address without
/// user and password, and where it comes from. An explicit proxy that
/// cannot be read is an error.
fn proxy_of(config: &AdtConfig) -> std::result::Result<(Option<ureq::Proxy>, String), String> {
    let name = |p: &ureq::Proxy| {
        let scheme = p.uri().scheme_str().unwrap_or("http");
        format!("{scheme}://{}:{}", p.host(), p.port())
    };
    match &config.proxy {
        AdtProxy::Off => Ok((None, String::new())),
        AdtProxy::Url(url) => {
            let p = ureq::Proxy::new(url)
                .map_err(|e| format!("the proxy given cannot be used: {e}"))?;
            let via = format!(" (through the proxy {})", name(&p));
            Ok((Some(p), via))
        }
        AdtProxy::Environment => {
            let Some(p) = ureq::Proxy::try_from_env() else {
                return Ok((None, String::new()));
            };
            let direct = config
                .url
                .parse::<ureq::http::Uri>()
                .is_ok_and(|target| p.is_no_proxy(&target));
            if direct {
                return Ok((Some(p), String::new()));
            }
            let variable = PROXY_VARIABLES
                .iter()
                .find(|v| std::env::var(v).is_ok_and(|value| ureq::Proxy::new(&value).is_ok()))
                .copied()
                .unwrap_or("the environment");
            let via = format!(
                " (through the proxy {} from {variable}; NO_PROXY, --no-proxy or proxy: false bypass it)",
                name(&p)
            );
            Ok((Some(p), via))
        }
    }
}

impl AdtConfig {
    pub fn new(url: &str, user: &str, password: &str) -> Self {
        AdtConfig {
            url: url.trim_end_matches('/').to_string(),
            user: user.to_string(),
            password: password.to_string(),
            client: None,
            language: None,
            insecure: false,
            timeout: Duration::from_secs(60),
            proxy: AdtProxy::Environment,
        }
    }
}

pub struct AdtProvider {
    config: AdtConfig,
    agent: ureq::Agent,
    authorization: String,
    /// how network errors name the proxy, like ` (through the proxy ...)`
    via: String,
    /// an explicit proxy that cannot be used: every request fails with it
    proxy_error: Option<String>,
    /// function module -> function group, from repository searches
    groups: Mutex<HashMap<String, Option<String>>>,
    /// CSRF token with the session cookies it belongs to, for POST requests
    session: Mutex<Option<(String, String)>>,
    /// interface -> classes using it, from where-used lists
    usages: Mutex<HashMap<String, Vec<String>>>,
    /// implementing classes per interface, upper case
    implementers: Mutex<HashMap<String, Vec<String>>>,
    /// subclasses per class, upper case
    subclasses: Mutex<HashMap<String, Vec<String>>>,
    /// BAdIs by name, classic ones by interface with a leading `if:`; one
    /// slot per key, so parallel loads asking for the same BAdI wait for
    /// one lookup
    badis: Mutex<HashMap<String, BadiSlot>>,
    /// enhancement implementation -> its code, URL and whether it is
    /// switched off
    hook_sources: Mutex<HashMap<String, Option<HookSource>>>,
    /// what the system offers, from the discovery, read once
    capabilities: Mutex<Option<Capabilities>>,
    /// data preview queries the system refuses: the service and the query
    /// without its values, with the status and the body of the answer
    refused: Mutex<HashMap<(String, String), (u16, String)>>,
    /// lookups the system cannot do, each once, for the result
    notes: Mutex<Vec<String>>,
    /// `SAP_BASIS 750 SP 0035`, read once, for messages only
    release: Mutex<Option<String>>,
    /// where the discovery and the system components are kept between
    /// runs, with the cache: `<cache>/adt/`
    setup: Option<std::path::PathBuf>,
    /// write method, path, status, duration and SQL of every request to
    /// stderr, set by `ABAP_ADT_LOG=1`; never headers or credentials
    log: bool,
}

/// The kept answers of the session setup, in the cache folder.
const DISCOVERY_FILE: &str = "adt/discovery.xml";
const COMPONENTS_FILE: &str = "adt/components.xml";

/// A BAdI looked up or being looked up, and whether that is all there is:
/// empty until the lookup is done.
type BadiSlot = Arc<Mutex<Option<(Option<Badi>, bool)>>>;

/// The collections of the ADT discovery with the content types they accept.
/// Empty when the discovery could not be read: then everything is assumed.
#[derive(Clone, Default)]
struct Capabilities {
    collections: Vec<(String, Vec<String>)>,
}

impl Capabilities {
    fn from_discovery(xml: &str) -> Self {
        let collections = xml
            .split("<app:collection ")
            .skip(1)
            .filter_map(|chunk| {
                let href = chunk.split("href=\"").nth(1)?.split('"').next()?;
                let body = chunk.split("</app:collection>").next()?;
                let accepts = body
                    .split("<app:accept>")
                    .skip(1)
                    .filter_map(|a| a.split('<').next())
                    .map(str::to_string)
                    .collect();
                Some((href.to_string(), accepts))
            })
            .collect();
        Capabilities { collections }
    }

    fn known(&self) -> bool {
        !self.collections.is_empty()
    }

    /// Whether the collection exists; true when the discovery is unknown.
    fn offers(&self, href: &str) -> bool {
        !self.known() || self.collections.iter().any(|(h, _)| h == href)
    }

    fn accepts(&self, href: &str) -> Vec<&str> {
        self.collections
            .iter()
            .filter(|(h, _)| h == href)
            .flat_map(|(_, a)| a.iter().map(String::as_str))
            .collect()
    }
}

const FREESTYLE: &str = "/sap/bc/adt/datapreview/freestyle";
const PREVIEW_ACCEPT: &str = "application/xml, application/vnd.sap.adt.datapreview.table.v1+xml";

/// Rows asked from the data preview; when that many come, again with
/// [`MAX_ROWS`].
const ROWS: usize = 1_000;
const MAX_ROWS: usize = 10_000;

const TABLE_PREVIEW: &str = "/sap/bc/adt/datapreview/ddic";
const ENHANCEMENT_IMPLEMENTATIONS: &str = "/sap/bc/adt/enhancements/enhoxhh";
const DATA_ELEMENTS: &str = "/sap/bc/adt/ddic/dataelements";
const TABLE_TYPES: &str = "/sap/bc/adt/ddic/tabletypes";
const TYPE_GROUPS: &str = "/sap/bc/adt/ddic/typegroups";
/// database tables as source; not in the discovery of SAP_BASIS 7.50
const DATABASE_TABLES: &str = "/sap/bc/adt/ddic/tables";

/// A query without its values: `... WHERE a = ? AND b IN ( ? )`.
fn query_shape(query: &str) -> String {
    let parts: Vec<&str> = query
        .split('\'')
        .step_by(2)
        .filter(|between| between.trim() != ",")
        .collect();
    parts.join("?")
}

/// The message of a rejected data preview query, on one line.
fn rejection(xml: &str) -> String {
    let message = xml
        .split("<message")
        .nth(1)
        .and_then(|m| m.split_once('>'))
        .and_then(|(_, m)| m.split("</message>").next())
        .unwrap_or(xml);
    let line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut: String = line.chars().take(160).collect();
    if cut.len() < line.len() {
        cut.push_str("...");
    }
    cut
}

/// The newest XML version of data elements the system lists, like
/// `application/vnd.sap.adt.dataelements.v2+xml`; the system also lists
/// `text/html`. v2 where the discovery says nothing.
fn data_element_type(accepts: &[&str]) -> String {
    const PREFIX: &str = "application/vnd.sap.adt.dataelements.v";
    accepts
        .iter()
        .filter_map(|a| {
            let version = a.strip_prefix(PREFIX)?.strip_suffix("+xml")?;
            Some((version.parse::<u32>().ok()?, a))
        })
        .max_by_key(|(version, _)| *version)
        .map_or_else(|| format!("{PREFIX}2+xml"), |(_, a)| a.to_string())
}

/// The rows of a data preview answer, which lists the values per column.
fn preview_rows(xml: &str) -> Vec<Vec<String>> {
    let columns: Vec<Vec<String>> = xml
        .split("<dataPreview:dataSet>")
        .skip(1)
        .map(|set| {
            let set = set
                .split("</dataPreview:dataSet>")
                .next()
                .unwrap_or_default();
            set.split("<dataPreview:data")
                .skip(1)
                .map(|d| match d.strip_prefix('>') {
                    Some(v) => v.split('<').next().unwrap_or_default().trim().to_string(),
                    // an empty <dataPreview:data/>
                    None => String::new(),
                })
                .collect()
        })
        .collect();
    let n = columns.iter().map(Vec::len).max().unwrap_or(0);
    (0..n)
        .map(|i| {
            columns
                .iter()
                .map(|c| c.get(i).cloned().unwrap_or_default())
                .collect()
        })
        .collect()
}

/// Lower case, '/' of namespaces percent encoded, as ADT URIs expect.
fn encode(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_ascii_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' | '_' | '-' | '.' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{b:02x}"));
                }
            }
        }
    }
    out
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl AdtProvider {
    pub fn new(config: AdtConfig) -> Self {
        use ureq::tls::{RootCerts, TlsConfig};
        // the platform verifier uses the OS certificate store, where
        // corporate CAs of SAP systems usually are
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .disable_verification(config.insecure)
            .build();
        let (proxy, via, proxy_error) = match proxy_of(&config) {
            Ok((proxy, via)) => (proxy, via, None),
            Err(e) => (None, String::new(), Some(e)),
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .proxy(proxy)
            .http_status_as_error(false)
            .timeout_global(Some(config.timeout))
            .build()
            .into();
        let credentials = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", config.user, config.password));
        AdtProvider {
            config,
            agent,
            authorization: format!("Basic {credentials}"),
            via,
            proxy_error,
            groups: Mutex::new(HashMap::new()),
            session: Mutex::new(None),
            usages: Mutex::new(HashMap::new()),
            implementers: Mutex::new(HashMap::new()),
            subclasses: Mutex::new(HashMap::new()),
            badis: Mutex::new(HashMap::new()),
            hook_sources: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(None),
            refused: Mutex::new(HashMap::new()),
            notes: Mutex::new(Vec::new()),
            release: Mutex::new(None),
            setup: None,
            log: std::env::var("ABAP_ADT_LOG").is_ok_and(|v| !v.is_empty() && v != "0"),
        }
    }

    /// Like [`new`](Self::new), but an explicit proxy that cannot be used
    /// is an error here, not on each request.
    pub fn try_new(config: AdtConfig) -> Result<Self> {
        let adt = Self::new(config);
        match &adt.proxy_error {
            Some(e) => Err(SourceError::Other(e.clone())),
            None => Ok(adt),
        }
    }

    /// Keeps the discovery and the system components in `dir`, so a later
    /// run needs neither request; like the cache, they stay until the
    /// folder is deleted.
    pub fn with_setup_cache(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.setup = Some(dir.into());
        self
    }

    /// A kept answer of the session setup.
    fn kept(&self, name: &str) -> Option<String> {
        let dir = self.setup.as_ref()?;
        std::fs::read_to_string(dir.join(name))
            .ok()
            .filter(|text| !text.is_empty())
    }

    /// Keeps an answer of the session setup; a cache that cannot be
    /// written only costs the request next time.
    fn keep(&self, name: &str, text: &str) {
        if let (Some(dir), false) = (&self.setup, text.is_empty()) {
            let _ = crate::cache::write_atomic(&dir.join(name), text);
        }
    }

    /// A request that got no answer, naming the proxy it went through.
    fn network(&self, url: &str, e: impl std::fmt::Display) -> SourceError {
        SourceError::Network(format!("{url}: {e}{}", self.via))
    }

    /// The error of a proxy that cannot be used, before any request.
    fn usable(&self) -> Result<()> {
        match &self.proxy_error {
            Some(e) => Err(SourceError::Other(e.clone())),
            None => Ok(()),
        }
    }

    fn log_request(
        &self,
        method: &str,
        path: &str,
        status: u16,
        since: Instant,
        sql: Option<&str>,
    ) {
        if self.log {
            let ms = since.elapsed().as_millis();
            let sql = sql
                .map(|q| format!(" sql: {}", q.replace('\n', " ")))
                .unwrap_or_default();
            eprintln!("adt {method} {path} {status} {ms}ms{sql}");
        }
    }

    /// The discovery, once. A system that does not answer it is assumed to
    /// offer everything, as before.
    fn capabilities(&self) -> Capabilities {
        if let Some(c) = self.capabilities.lock().unwrap().clone() {
            return c;
        }
        // kept from an earlier run: the session opens with the first POST
        if let Some(xml) = self.kept(DISCOVERY_FILE) {
            return self
                .capabilities
                .lock()
                .unwrap()
                .get_or_insert_with(|| Capabilities::from_discovery(&xml))
                .clone();
        }
        // the discovery that opens the session also tells what is offered
        {
            let mut session = self.session.lock().unwrap();
            if session.is_none() {
                if let Ok(opened) = self.fetch_session() {
                    *session = Some(opened);
                }
            }
        }
        self.capabilities
            .lock()
            .unwrap()
            .get_or_insert_with(Capabilities::default)
            .clone()
    }

    /// `SAP_BASIS 750 SP 0035`, for messages only; empty when unknown.
    fn release(&self) -> String {
        let mut slot = self.release.lock().unwrap();
        if let Some(r) = slot.as_ref() {
            return r.clone();
        }
        let xml = match self.kept(COMPONENTS_FILE) {
            Some(xml) => xml,
            None => {
                let xml = self
                    .get("/sap/bc/adt/system/components", "*/*")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                self.keep(COMPONENTS_FILE, &xml);
                xml
            }
        };
        let release = xml
            .split("<atom:entry>")
            .find(|e| e.contains("<atom:id>SAP_BASIS</atom:id>"))
            .and_then(|e| e.split("<atom:title>").nth(1))
            .and_then(|t| t.split('<').next())
            .map(|t| {
                let mut parts = t.split(';');
                let release = parts.next().unwrap_or_default();
                let level = parts.nth(1).unwrap_or_default();
                format!("SAP_BASIS {release} SP {level}")
            })
            .unwrap_or_default();
        *slot = Some(release.clone());
        release
    }

    /// Remembers that a lookup is not available, and says why.
    fn note(&self, lookup: &str, reason: &str) {
        let release = self.release();
        let suffix = if release.is_empty() {
            String::new()
        } else {
            format!(", {release}")
        };
        self.add_note(format!("{lookup}: not available ({reason}{suffix})"));
    }

    /// The answer to a lookup; an empty one with a note where the system
    /// answers with an error: the analysis goes on without it.
    fn or_note<T: Default>(&self, lookup: &str, answer: Result<T>) -> Result<T> {
        match answer {
            Err(SourceError::Auth { .. }) => self.note(lookup, "not authorized"),
            Err(SourceError::Http { status, .. }) => self.note(lookup, &format!("HTTP {status}")),
            other => return other,
        }
        Ok(T::default())
    }

    /// Adds a note to the result, each once. The answer it is about is not
    /// complete, also when the note is there already.
    fn add_note(&self, text: String) {
        mark_incomplete();
        let mut notes = self.notes.lock().unwrap();
        if !notes.contains(&text) {
            notes.push(text);
        }
    }

    fn url(&self, path: &str) -> String {
        let mut url = format!("{}{}", self.config.url, path);
        let mut params = Vec::new();
        if let Some(c) = &self.config.client {
            params.push(format!("sap-client={c}"));
        }
        if let Some(l) = &self.config.language {
            params.push(format!("sap-language={l}"));
        }
        if !params.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&params.join("&"));
        }
        url
    }

    /// GET returning the body, `None` on 404.
    fn get(&self, path: &str, accept: &str) -> Result<Option<String>> {
        self.usable()?;
        let url = self.url(path);
        let started = Instant::now();
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &self.authorization)
            .header("Accept", accept)
            .call()
            .map_err(|e| self.network(&url, e))?;
        let status = response.status().as_u16();
        self.log_request("GET", path, status, started, None);
        match status {
            200 => response
                .body_mut()
                .read_to_string()
                .map(Some)
                .map_err(|e| self.network(&url, e)),
            404 => Ok(None),
            401 | 403 => Err(SourceError::Auth { url }),
            _ => Err(SourceError::Http { status, url }),
        }
    }

    /// A CSRF token and the cookies of its session.
    fn fetch_session(&self) -> Result<(String, String)> {
        self.usable()?;
        let url = self.url("/sap/bc/adt/discovery");
        let started = Instant::now();
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &self.authorization)
            .header("X-CSRF-Token", "Fetch")
            .header("Accept", "application/atomsvc+xml")
            .call()
            .map_err(|e| self.network(&url, e))?;
        let status = response.status().as_u16();
        self.log_request("GET", "/sap/bc/adt/discovery", status, started, None);
        match status {
            200 => {}
            401 | 403 => return Err(SourceError::Auth { url }),
            _ => return Err(SourceError::Http { status, url }),
        }
        let headers = response.headers();
        let token = headers
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let cookies = headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|c| c.split(';').next())
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("; ");
        // the same answer tells what the system offers
        let xml = response.body_mut().read_to_string().unwrap_or_default();
        let mut capabilities = self.capabilities.lock().unwrap();
        if capabilities.is_none() {
            *capabilities = Some(Capabilities::from_discovery(&xml));
            self.keep(DISCOVERY_FILE, &xml);
        }
        Ok((token, cookies))
    }

    /// POST with a CSRF token, returning the body; `None` on 404. The token
    /// is fetched once and again when the system asks for a new one.
    fn post(
        &self,
        path: &str,
        content_type: &str,
        accept: &str,
        body: &str,
    ) -> Result<Option<String>> {
        let (status, text) = self.post_reply(path, content_type, accept, body)?;
        match status {
            200 => Ok(Some(text)),
            404 => Ok(None),
            401 | 403 => Err(SourceError::Auth {
                url: self.url(path),
            }),
            _ => Err(SourceError::Http {
                status,
                url: self.url(path),
            }),
        }
    }

    /// The status and body of a POST, whatever the status; the token is
    /// renewed once when the system asks for it.
    fn post_reply(
        &self,
        path: &str,
        content_type: &str,
        accept: &str,
        body: &str,
    ) -> Result<(u16, String)> {
        let url = self.url(path);
        let started = Instant::now();
        // the data preview logs its SQL
        let sql = path.starts_with("/sap/bc/adt/datapreview/").then_some(body);
        for attempt in 0..2 {
            let (token, cookies) = {
                let mut session = self.session.lock().unwrap();
                if session.is_none() || attempt > 0 {
                    *session = Some(self.fetch_session()?);
                }
                session.clone().unwrap_or_default()
            };
            let mut request = self
                .agent
                .post(&url)
                .header("Authorization", &self.authorization)
                .header("Content-Type", content_type)
                .header("Accept", accept)
                .header("X-CSRF-Token", &token);
            if !cookies.is_empty() {
                request = request.header("Cookie", &cookies);
            }
            let mut response = request.send(body).map_err(|e| self.network(&url, e))?;
            let status = response.status().as_u16();
            self.log_request("POST", path, status, started, sql);
            let renew = response
                .headers()
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("required"));
            if status == 403 && renew && attempt == 0 {
                continue;
            }
            let text = response
                .body_mut()
                .read_to_string()
                .map_err(|e| self.network(&url, e))?;
            return Ok((status, text));
        }
        Err(SourceError::Auth { url })
    }

    /// Classes in the where-used list of an interface: those implementing it
    /// and those only using it.
    pub fn interface_usages(&self, interface: &str) -> Result<Vec<String>> {
        let key = interface.to_ascii_uppercase();
        if let Some(u) = self.usages.lock().unwrap().get(&key) {
            return Ok(u.clone());
        }
        let uri = format!("/sap/bc/adt/oo/interfaces/{}", encode(&key));
        let path = format!(
            "/sap/bc/adt/repository/informationsystem/usageReferences?uri={}",
            query_encode(&uri)
        );
        let xml = self
            .post(
                &path,
                "application/vnd.sap.adt.repository.usagereferences.request.v1+xml",
                "application/vnd.sap.adt.repository.usagereferences.result.v1+xml",
                USAGE_REQUEST,
            )?
            .unwrap_or_default();
        let classes = classes_in_usages(&xml);
        self.usages.lock().unwrap().insert(key, classes.clone());
        Ok(classes)
    }

    /// Classes implementing an interface, also through an interface that
    /// includes it, from the class relations (SEOMETAREL) through the data
    /// preview; `None` when the system has no data preview.
    pub fn implementing_classes(&self, interface: &str) -> Result<Option<Vec<String>>> {
        tables::implementing_classes(&|l, q| self.query(l, q), interface)
    }

    /// Rows of a query on one table through the data preview, free-form
    /// SQL first, else the table preview; `None` and a note when neither
    /// works.
    fn query(&self, lookup: &str, query: &Query) -> Result<Option<Rows>> {
        let sql = query.sql();
        self.select(lookup, &sql, || self.table_select(&query.table, &sql))
    }

    /// Rows of a query on one table through the table preview only.
    fn table_query(&self, _lookup: &str, query: &Query) -> Result<Option<Rows>> {
        self.table_select(&query.table, &query.sql())
    }

    /// Rows of an ABAP SQL query through the data preview. When the system
    /// has no free-form SQL or rejects the query, `fallback` gets a try,
    /// usually the same lookup as single-table queries through the table
    /// preview. `None` and a note in the result when nothing works.
    fn select(
        &self,
        lookup: &str,
        query: &str,
        fallback: impl FnOnce() -> Result<Option<Vec<Vec<String>>>>,
    ) -> Result<Option<Vec<Vec<String>>>> {
        let mut reason = "the system has no data preview".to_string();
        if self.capabilities().offers(FREESTYLE) {
            let (status, text, rows) = self.preview(FREESTYLE, "", query)?;
            match status {
                200 => return Ok(Some(rows)),
                401 | 403 => {
                    return Err(SourceError::Auth {
                        url: self.url(FREESTYLE),
                    })
                }
                400 => {
                    reason = format!("the data preview rejects the query: {}", rejection(&text));
                }
                404 => {}
                _ => {
                    return Err(SourceError::Http {
                        status,
                        url: self.url(FREESTYLE),
                    })
                }
            }
        }
        if let Some(rows) = fallback()? {
            return Ok(Some(rows));
        }
        self.note(lookup, &reason);
        Ok(None)
    }

    /// Status, body and rows of a data preview query. The preview cuts an
    /// answer at the number of rows asked for without saying so: a full
    /// answer is asked again with more, and one that still looks cut gets a
    /// note, so it is not taken for complete and not cached.
    fn preview(&self, service: &str, params: &str, query: &str) -> Result<(u16, String, Rows)> {
        let ask = |rows: usize| {
            let path = format!("{service}?rowNumber={rows}{params}");
            self.post_reply(&path, "text/plain", PREVIEW_ACCEPT, query)
        };
        // refused once, refused for other names too: not asked again
        let kind = (service.to_string(), query_shape(query));
        if let Some((status, text)) = self.refused.lock().unwrap().get(&kind) {
            return Ok((*status, text.clone(), Rows::new()));
        }
        let (status, text) = ask(ROWS)?;
        if status != 200 {
            if matches!(status, 400 | 403) {
                let mut refused = self.refused.lock().unwrap();
                refused.insert(kind, (status, text.clone()));
            }
            return Ok((status, text, Rows::new()));
        }
        let mut rows = preview_rows(&text);
        if rows.len() >= ROWS {
            let (status, text) = ask(MAX_ROWS)?;
            if status == 200 {
                rows = preview_rows(&text);
            }
            // a limit of the system itself is a round number too; the table
            // preview gives one row more than asked for when there are more
            let extra = usize::from(service == TABLE_PREVIEW && rows.len() % ROWS == 1);
            if (rows.len() - extra).is_multiple_of(ROWS) {
                let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
                self.add_note(format!(
                    "data preview: only the first {} rows read, there may be more ({query})",
                    rows.len()
                ));
            }
        }
        Ok((status, text, rows))
    }

    /// Rows of a full `SELECT` on one table through the table preview;
    /// `None` when the system has none or does not answer.
    fn table_select(&self, table: &str, query: &str) -> Result<Option<Vec<Vec<String>>>> {
        if !self.capabilities().offers(TABLE_PREVIEW) || !is_name(table) {
            return Ok(None);
        }
        let entity = format!("&ddicEntityName={table}");
        let (status, _, rows) = self.preview(TABLE_PREVIEW, &entity, query)?;
        match status {
            200 => Ok(Some(rows)),
            401 | 403 => Err(SourceError::Auth {
                url: self.url(TABLE_PREVIEW),
            }),
            _ => Ok(None),
        }
    }

    /// A table type from its dictionary table DD40L through the data
    /// preview, as abapGit writes it (`DD40V`), for systems whose ADT has
    /// no table types.
    fn table_type_by_table(&self, r: &SourceRef) -> Result<Option<Source>> {
        let name = r.name.to_ascii_uppercase();
        if !is_name(&name) {
            return Ok(None);
        }
        let query = format!(
            "SELECT rowtype, rowkind, datatype, leng, decimals FROM dd40l              WHERE typename = '{name}' AND as4local = 'A'"
        );
        let rows = match self.select("table types", &query, || self.table_select("DD40L", &query)) {
            Err(e @ SourceError::Auth { .. }) => return Err(e),
            answer => self.or_note("table types", answer)?.unwrap_or_default(),
        };
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let mut text = format!("<DD40V><TYPENAME>{name}</TYPENAME>");
        for (tag, value) in ["ROWTYPE", "ROWKIND", "DATATYPE", "LENG", "DECIMALS"]
            .iter()
            .zip(row)
        {
            // empty values stay out, like abapGit leaves them out
            if !value.is_empty() {
                text.push_str(&format!("<{tag}>{value}</{tag}>"));
            }
        }
        text.push_str("</DD40V>");
        Ok(Some(Source {
            reference: r.clone(),
            text,
            origin: format!("{}{FREESTYLE} (DD40L {name})", self.config.url),
            cached: false,
        }))
    }

    /// A BAdI of an enhancement spot from the BAdI tables.
    fn spot_badi(&self, name: &str) -> Result<Option<Badi>> {
        tables::spot_badi(&|l, q| self.query(l, q), name)
    }

    fn badi_implementations(&self, name: &str) -> Result<Vec<String>> {
        tables::badi_implementations(&|l, q| self.query(l, q), name)
    }

    /// A classic BAdI by its interface with its active implementations;
    /// those of the BAdI it was migrated to count too. Joins in free-form
    /// SQL, else single-table queries through the table preview.
    fn exit_badi(&self, interface: &str) -> Result<Option<Badi>> {
        let by_table = |l: &str, q: &Query| self.table_query(l, q);
        let joined = format!(
            "SELECT x~exit_name, a~def_clname, a~mig_badi_name FROM sxs_inter AS x              INNER JOIN sxs_attr AS a ON a~exit_name = x~exit_name              WHERE x~inter_name = '{interface}'"
        );
        let definition = self
            .select("classic BAdI definitions", &joined, || {
                tables::exit_definition(&by_table, interface)
            })?
            .unwrap_or_default();
        if definition.is_empty() {
            return Ok(None);
        }
        let joined = format!(
            "SELECT c~imp_class FROM sxc_class AS c INNER JOIN sxc_attr AS a              ON a~imp_name = c~imp_name WHERE c~inter_name = '{interface}' AND a~active = 'X'"
        );
        let implementations = self
            .select("classic BAdI implementations", &joined, || {
                tables::exit_implementations(&by_table, interface)
            })?
            .map(first_column)
            .unwrap_or_default();
        tables::exit_badi(interface, definition, implementations, |m| {
            self.badi_implementations(m)
        })
    }

    /// The code of an enhancement implementation with its URL and whether
    /// it is switched off.
    fn hook_source(&self, name: &str) -> Result<Option<HookSource>> {
        if let Some(s) = self.hook_sources.lock().unwrap().get(name) {
            return Ok(s.clone());
        }
        let path = format!("/sap/bc/adt/enhancements/enhoxhh/{}", encode(name));
        let metadata = self.get(&path, "*/*")?.unwrap_or_default();
        let switched_off = metadata.split("<enho:switch ").nth(1).is_some_and(|s| {
            s.split('>')
                .next()
                .unwrap_or_default()
                .contains("state=\"off\"")
        });
        let main = format!("{path}/source/main");
        let source = self.get(&main, "text/plain")?.map(|text| HookSource {
            text,
            origin: format!("{}{main}", self.config.url),
            switched_off,
        });
        self.hook_sources
            .lock()
            .unwrap()
            .insert(name.to_string(), source.clone());
        Ok(source)
    }

    /// A BAdI looked up once; systems without data preview have none.
    fn cached_badi(
        &self,
        key: String,
        lookup: impl Fn(&str) -> Result<Option<Badi>>,
    ) -> Result<Option<Badi>> {
        let slot = self
            .badis
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();
        // held during the lookup: others asking for the same key wait
        let mut slot = slot.lock().unwrap();
        if let Some((badi, complete)) = slot.as_ref() {
            if !complete {
                mark_incomplete();
            }
            return Ok(badi.clone());
        }
        let name = key.trim_start_matches("if:");
        if !is_name(name) {
            return Ok(None);
        }
        let (badi, complete) = completeness(|| self.or_note("BAdIs", lookup(name)));
        let badi = badi?;
        *slot = Some((badi.clone(), complete));
        Ok(badi)
    }

    fn source(&self, reference: &SourceRef, path: &str) -> Result<Option<Source>> {
        Ok(self.get(path, "text/plain")?.map(|text| Source {
            reference: reference.clone(),
            text,
            origin: format!("{}{}", self.config.url, path),
            cached: false,
        }))
    }

    /// Function group of a function module, from the repository search.
    pub fn function_group(&self, function_module: &str) -> Result<Option<String>> {
        let key = function_module.to_ascii_uppercase();
        if let Some(g) = self.groups.lock().unwrap().get(&key) {
            return Ok(g.clone());
        }
        let path = format!(
            "/sap/bc/adt/repository/informationsystem/search?operation=quickSearch&query={}&maxResults=10&objectType=FUGR/FF",
            encode(&key).to_ascii_uppercase().replace("%2F", "%2f")
        );
        let xml = self.get(&path, "application/xml")?.unwrap_or_default();
        let mut group = group_from_search(&xml, &key);
        // lock modules are generated and not in the search; their lock
        // object names them with their group
        if let (None, Some(lock_object)) = (
            &group,
            key.strip_prefix("ENQUEUE_")
                .or_else(|| key.strip_prefix("DEQUEUE_")),
        ) {
            let path = format!(
                "/sap/bc/adt/ddic/lockobjects/sources/{}",
                encode(lock_object)
            );
            if let Some(xml) = self.get(&path, "application/vnd.sap.adt.lockobjects.v1+xml")? {
                group = group_from_search(&xml, &key);
            }
        }
        self.groups.lock().unwrap().insert(key, group.clone());
        Ok(group)
    }
}

const USAGE_REQUEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><usagereferences:usageReferenceRequest xmlns:usagereferences="http://www.sap.com/adt/ris/usageReferences"><usagereferences:affectedObjects/></usagereferences:usageReferenceRequest>"#;

/// Percent encoding of a query parameter value.
fn query_encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"_-.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Names of the global classes (`CLAS/OC`) of a where-used result.
fn classes_in_usages(xml: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in xml.split('<') {
        if !tag.contains(r#"adtcore:type="CLAS/OC""#) {
            continue;
        }
        let Some(rest) = tag.split(r#"adtcore:name=""#).nth(1) else {
            continue;
        };
        let name = rest
            .split('"')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Finds `.../functions/groups/<group>/fmodules/<fm>` in the search result.
fn group_from_search(xml: &str, function_module: &str) -> Option<String> {
    for part in xml.split("/functions/groups/").skip(1) {
        let Some((group, rest)) = part.split_once("/fmodules/") else {
            continue;
        };
        let fm = rest.split(['"', '/', '?', '#']).next().unwrap_or("");
        if decode(fm).eq_ignore_ascii_case(function_module) {
            return Some(decode(group).to_ascii_uppercase());
        }
    }
    None
}

impl SourceProvider for AdtProvider {
    fn fetch(&self, r: &SourceRef) -> Result<Option<Source>> {
        let name = encode(&r.name);
        match (r.kind, r.part) {
            (ObjectKind::Prog, _) => {
                if let Some(s) = self.source(
                    r,
                    &format!("/sap/bc/adt/programs/programs/{name}/source/main"),
                )? {
                    return Ok(Some(s));
                }
                if let Some(s) = self.source(
                    r,
                    &format!("/sap/bc/adt/programs/includes/{name}/source/main"),
                )? {
                    return Ok(Some(s));
                }
                // the main program of a function group is the source of the
                // group
                let Some(group) = crate::fs::group_of_main_program(&r.name) else {
                    return Ok(None);
                };
                let group = encode(&group);
                self.source(
                    r,
                    &format!("/sap/bc/adt/functions/groups/{group}/source/main"),
                )
            }
            (ObjectKind::Clas, None) => {
                self.source(r, &format!("/sap/bc/adt/oo/classes/{name}/source/main"))
            }
            (ObjectKind::Clas, Some(part)) => {
                let include = match part {
                    ClassPart::Definitions => "definitions",
                    ClassPart::Implementations => "implementations",
                    ClassPart::Macros => "macros",
                    ClassPart::TestClasses => "testclasses",
                };
                self.source(
                    r,
                    &format!("/sap/bc/adt/oo/classes/{name}/includes/{include}"),
                )
            }
            (ObjectKind::Intf, _) => {
                self.source(r, &format!("/sap/bc/adt/oo/interfaces/{name}/source/main"))
            }
            (ObjectKind::Fugr, _) => self.source(
                r,
                &format!("/sap/bc/adt/functions/groups/{name}/source/main"),
            ),
            (ObjectKind::Func, _) => {
                let Some(group) = self.function_group(&r.name)? else {
                    return Ok(None);
                };
                let group = encode(&group);
                self.source(
                    r,
                    &format!("/sap/bc/adt/functions/groups/{group}/fmodules/{name}/source/main"),
                )
            }
            (ObjectKind::Tabl, _) => {
                if let Some(s) = self.source(
                    r,
                    &format!("/sap/bc/adt/ddic/structures/{name}/source/main"),
                )? {
                    return Ok(Some(s));
                }
                if !self.capabilities().offers(DATABASE_TABLES) {
                    return Ok(None);
                }
                self.source(r, &format!("{DATABASE_TABLES}/{name}/source/main"))
            }
            (ObjectKind::Ddls, _) => self.source(
                r,
                &format!("/sap/bc/adt/ddic/ddl/sources/{name}/source/main"),
            ),
            // only where the discovery lists them
            (ObjectKind::Ttyp, _) => {
                let capabilities = self.capabilities();
                if !capabilities.offers(TABLE_TYPES) {
                    return self.table_type_by_table(r);
                }
                let path = format!("{TABLE_TYPES}/{name}");
                let accept = capabilities
                    .accepts(TABLE_TYPES)
                    .into_iter()
                    .find(|a| a.ends_with("+xml"))
                    .unwrap_or("application/vnd.sap.adt.tabletype.v1+xml")
                    .to_string();
                Ok(self.get(&path, &accept)?.map(|text| Source {
                    reference: r.clone(),
                    text,
                    origin: format!("{}{}", self.config.url, path),
                    cached: false,
                }))
            }
            (ObjectKind::Type, _) => {
                if !self.capabilities().offers(TYPE_GROUPS) {
                    return Ok(None);
                }
                self.source(r, &format!("{TYPE_GROUPS}/{name}/source/main"))
            }
            (ObjectKind::Enho, _) => {
                if !self.capabilities().offers(ENHANCEMENT_IMPLEMENTATIONS) {
                    return Ok(None);
                }
                self.source(
                    r,
                    &format!("{ENHANCEMENT_IMPLEMENTATIONS}/{name}/source/main"),
                )
            }
            // a data element brings the type of its domain along
            (ObjectKind::Doma, _) => Ok(None),
            (ObjectKind::Dtel, _) => {
                let path = format!("/sap/bc/adt/ddic/dataelements/{name}");
                let accept = data_element_type(&self.capabilities().accepts(DATA_ELEMENTS));
                Ok(self.get(&path, &accept)?.map(|text| Source {
                    reference: r.clone(),
                    text,
                    origin: format!("{}{}", self.config.url, path),
                    cached: false,
                }))
            }
        }
    }

    /// From the dependencies of the data definitions through the data
    /// preview; nothing where that is not allowed.
    fn function_group(&self, function: &str) -> Result<Option<String>> {
        AdtProvider::function_group(self, function)
    }

    fn data_definition(&self, entity: &str) -> Result<Option<String>> {
        let answer = tables::data_definition(&|l, q| self.query(l, q), entity);
        self.or_note("data definitions", answer)
    }

    /// One query for many entities through the data preview; `None`
    /// where that is not allowed.
    fn data_definitions(&self, entities: &[String]) -> Result<Option<HashMap<String, String>>> {
        let answer = tables::data_definitions(&|l, q| self.query(l, q), entities);
        self.or_note("data definitions", answer)
    }

    fn exit_interface(&self, exit: &str) -> Result<Option<String>> {
        let answer = tables::exit_interface(&|l, q| self.query(l, q), exit);
        self.or_note("BAdIs", answer)
    }

    fn infotype_tables(&self) -> Result<Option<HashMap<String, crate::InfotypeTables>>> {
        let answer = tables::infotype_tables(&|l, q| self.query(l, q));
        self.or_note("infotype tables", answer)
    }

    fn view_tables(&self, names: &[String]) -> Result<Option<HashMap<String, Vec<String>>>> {
        let answer = tables::view_tables(&|l, q| self.query(l, q), names);
        self.or_note("dictionary views", answer)
    }

    /// From the class relations through the data preview; nothing where
    /// that is not allowed.
    fn subclasses(&self, class: &str) -> Result<Vec<String>> {
        let key = class.to_ascii_uppercase();
        if let Some(c) = self.subclasses.lock().unwrap().get(&key) {
            return Ok(c.clone());
        }
        let (classes, complete) = completeness(|| {
            self.or_note(
                "class relations",
                tables::subclasses(&|l, q| self.query(l, q), &key),
            )
        });
        let classes = classes?.unwrap_or_default();
        if complete {
            self.subclasses.lock().unwrap().insert(key, classes.clone());
        }
        Ok(classes)
    }

    /// The classes the class relations (SEOMETAREL) name, read through the
    /// data preview; where that is not allowed, the where-used list of the
    /// interface, a superset which callers check against the class sources.
    fn implementations(&self, interface: &str) -> Result<Vec<String>> {
        let key = interface.to_ascii_uppercase();
        if let Some(c) = self.implementers.lock().unwrap().get(&key) {
            return Ok(c.clone());
        }
        let (classes, complete) = completeness(|| match self.implementing_classes(&key) {
            Ok(Some(classes)) => Ok(classes),
            Ok(None) | Err(SourceError::Auth { .. }) | Err(SourceError::Http { .. }) => {
                self.interface_usages(&key)
            }
            Err(e) => Err(e),
        });
        let classes = classes?;
        if complete {
            self.implementers
                .lock()
                .unwrap()
                .insert(key, classes.clone());
        }
        Ok(classes)
    }

    /// From the index of enhancement includes (ENHINCINX) through the data
    /// preview, the code from each enhancement implementation.
    fn enhancements(&self, programs: &[String], function_modules: &[String]) -> Result<Vec<Hook>> {
        // without the code of the implementations the hooks are of no use
        if !self.capabilities().offers(ENHANCEMENT_IMPLEMENTATIONS) {
            self.note(
                "enhancements",
                "the ADT discovery has no enhancements/enhoxhh to read their code",
            );
            return Ok(Vec::new());
        }
        // names go into SQL: ABAP names, class pools and their includes
        let mut wanted: Vec<String> = programs
            .iter()
            .filter(|p| tables::is_program(p))
            .map(|p| p.to_ascii_uppercase())
            .collect();
        let named = wanted.clone();
        // Hooks of a function module sit under the main program of its
        // function group. FULL_NAME is a long string, which ABAP SQL does
        // not allow in WHERE on SAP_BASIS 750, so the module is matched here.
        let mut prefixes: Vec<String> = Vec::new();
        for module in function_modules.iter().filter(|m| tables::is_program(m)) {
            let module = module.to_ascii_uppercase();
            let group = AdtProvider::function_group(self, &module);
            if let Some(group) = self.or_note("enhancements", group)? {
                wanted.push(group_program(&group));
                prefixes.push(format!("\\FU:{module}\\"));
            }
        }
        wanted.sort();
        wanted.dedup();
        let mut rows = Vec::new();
        for chunk in wanted.chunks(50) {
            let found = self.query("enhancements", &tables::enhancement_query(chunk));
            rows.extend(self.or_note("enhancements", found)?.unwrap_or_default());
        }
        tables::hooks_of(rows, &named, &prefixes, |name| {
            match self.hook_source(name) {
                e @ Err(SourceError::Http { .. }) => self.or_note("enhancements", e),
                answer => answer,
            }
        })
    }

    /// From the BAdI tables through the data preview.
    fn badi(&self, name: &str) -> Result<Option<Badi>> {
        self.cached_badi(name.to_ascii_uppercase(), |n| self.spot_badi(n))
    }

    fn classic_badi(&self, interface: &str) -> Result<Option<Badi>> {
        self.cached_badi(format!("if:{}", interface.to_ascii_uppercase()), |n| {
            self.exit_badi(n)
        })
    }

    fn notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().clone()
    }

    fn describe(&self) -> String {
        match &self.config.client {
            Some(c) => format!("{} client {c}", self.config.url),
            None => self.config.url.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Serves canned responses by path; returns the base URL and the
    /// receiver of the request lines seen.
    /// A proxy that refuses every CONNECT with 407, and tells the requests
    /// it got.
    fn proxy_server() -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let _ = tx.send(request.trim().to_string());
                let _ = stream.write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });
        (url, rx)
    }

    #[test]
    fn requests_go_through_the_proxy_given() {
        let (proxy, asked) = proxy_server();
        let mut config = AdtConfig::new("http://sap.example.com:50000", "user", "secret");
        config.proxy = AdtProxy::Url(proxy.clone());
        let adt = AdtProvider::try_new(config).unwrap();
        let e = adt.fetch(&SourceRef::program("ZREP")).unwrap_err();
        assert_eq!(
            asked.try_recv().unwrap(),
            "CONNECT sap.example.com:50000 HTTP/1.1"
        );
        let text = e.to_string();
        assert!(text.contains("proxy server responded 407"), "{text}");
        assert!(
            text.ends_with(&format!(" (through the proxy {proxy})")),
            "{text}"
        );
    }

    #[test]
    fn a_proxy_down_is_named_in_the_error() {
        // a port nothing listens on
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut config = AdtConfig::new("http://sap.example.com:50000", "user", "secret");
        config.proxy = AdtProxy::Url(format!("http://proxyuser:proxysecret@127.0.0.1:{port}"));
        config.timeout = Duration::from_secs(5);
        let adt = AdtProvider::new(config);
        let e = adt.fetch(&SourceRef::program("ZREP")).unwrap_err();
        assert!(matches!(e, SourceError::Network(_)), "{e}");
        assert!(e.retryable());
        let text = e.to_string();
        assert!(
            text.ends_with(&format!(" (through the proxy http://127.0.0.1:{port})")),
            "{text}"
        );
        assert!(!text.contains("proxysecret"), "{text}");

        // no proxy: the error names none
        let mut config = AdtConfig::new(&format!("http://127.0.0.1:{port}"), "user", "secret");
        config.proxy = AdtProxy::Off;
        config.timeout = Duration::from_secs(5);
        let e = AdtProvider::new(config)
            .fetch(&SourceRef::program("ZREP"))
            .unwrap_err();
        assert!(!e.to_string().contains("proxy"), "{e}");
    }

    #[test]
    fn a_proxy_that_cannot_be_read() {
        let mut config = AdtConfig::new("http://sap.example.com", "user", "secret");
        config.proxy = AdtProxy::Url("ftp://proxy:21".into());
        let e = AdtProvider::try_new(config.clone()).err().unwrap();
        assert!(
            e.to_string().starts_with("the proxy given cannot be used"),
            "{e}"
        );
        // without try_new each request fails with it, nothing is sent
        let e = AdtProvider::new(config)
            .fetch(&SourceRef::program("ZREP"))
            .unwrap_err();
        assert!(matches!(e, SourceError::Other(_)), "{e}");
    }

    fn serve(
        routes: Vec<(&'static str, u16, &'static str)>,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut auth = false;
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("authorization: basic ") {
                        auth = true;
                    }
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let _ = tx.send(path.clone());
                let (status, body) = if !auth {
                    (401, "")
                } else {
                    routes
                        .iter()
                        .find(|(p, _, _)| path.starts_with(p))
                        .map(|(_, s, b)| (*s, *b))
                        .unwrap_or((404, ""))
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (url, rx)
    }

    #[test]
    fn fetches_programs_includes_classes_and_function_modules() {
        let (url, requests) = serve(vec![
            (
                "/sap/bc/adt/programs/programs/zreport/source/main",
                200,
                "REPORT zreport.",
            ),
            (
                "/sap/bc/adt/programs/includes/zreport_top/source/main",
                200,
                "DATA gv TYPE i.",
            ),
            (
                "/sap/bc/adt/oo/classes/%2fabc%2fcl_x/includes/implementations",
                200,
                "CLASS lcl IMPLEMENTATION.",
            ),
            (
                "/sap/bc/adt/repository/informationsystem/search",
                200,
                r#"<adtcore:objectReferences><adtcore:objectReference adtcore:uri="/sap/bc/adt/functions/groups/zgrp/fmodules/z_fm" adtcore:name="Z_FM"/></adtcore:objectReferences>"#,
            ),
            (
                "/sap/bc/adt/functions/groups/zgrp/fmodules/z_fm/source/main",
                200,
                "FUNCTION z_fm.",
            ),
            (
                "/sap/bc/adt/ddic/lockobjects/sources/ez_order",
                200,
                r#"<enqu:lockModules><enqu:lockModule adtcore:uri="/sap/bc/adt/functions/groups/%2f1bcdwben%2fsen0001/fmodules/enqueue_ez_order" adtcore:name="ENQUEUE_EZ_ORDER"/></enqu:lockModules>"#,
            ),
            (
                "/sap/bc/adt/functions/groups/%2f1bcdwben%2fsen0001/fmodules/enqueue_ez_order/source/main",
                200,
                "FUNCTION enqueue_ez_order.",
            ),
        ]);
        let mut config = AdtConfig::new(&url, "user", "secret");
        config.client = Some("100".to_string());
        let adt = AdtProvider::new(config);

        let prog = adt.fetch(&SourceRef::program("ZREPORT")).unwrap().unwrap();
        assert_eq!(prog.text, "REPORT zreport.");
        assert!(requests.recv().unwrap().ends_with("?sap-client=100"));

        // not a program, found as include
        let inc = adt
            .fetch(&SourceRef::program("ZREPORT_TOP"))
            .unwrap()
            .unwrap();
        assert_eq!(inc.text, "DATA gv TYPE i.");

        let imp = adt
            .fetch(&SourceRef::class("/ABC/CL_X").with_part(ClassPart::Implementations))
            .unwrap()
            .unwrap();
        assert_eq!(imp.text, "CLASS lcl IMPLEMENTATION.");

        let fm = adt
            .fetch(&SourceRef::function_module("Z_FM"))
            .unwrap()
            .unwrap();
        assert_eq!(fm.text, "FUNCTION z_fm.");

        // generated lock module, not in the search: group from its lock object
        let lock = adt
            .fetch(&SourceRef::function_module("ENQUEUE_EZ_ORDER"))
            .unwrap()
            .unwrap();
        assert_eq!(lock.text, "FUNCTION enqueue_ez_order.");

        assert!(adt
            .fetch(&SourceRef::class("ZCL_MISSING"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn implementations_from_the_class_relations() {
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            (
                "/sap/bc/adt/datapreview/freestyle",
                200,
                "<dataPreview:tableData><dataPreview:dataSet><dataPreview:data>CL_IDENTITY</dataPreview:data><dataPreview:data>CL_OTHER</dataPreview:data></dataPreview:dataSet></dataPreview:tableData>",
            ),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        assert_eq!(
            adt.implementations("if_identity").unwrap(),
            ["CL_IDENTITY", "CL_OTHER"]
        );
        // names that are no ABAP names are not put into SQL
        assert!(adt.implementations("X' OR '1' = '1").unwrap().is_empty());
        // subclasses the same way, answers cached
        assert_eq!(
            adt.subclasses("cl_base").unwrap(),
            ["CL_IDENTITY", "CL_OTHER"]
        );
        adt.subclasses("CL_BASE").unwrap();
        let paths: Vec<String> = requests.try_iter().collect();
        assert_eq!(
            paths.iter().filter(|p| p.contains("freestyle")).count(),
            2,
            "{paths:?}"
        );
    }

    /// A provider on canned answers with the disk cache `dir`.
    fn cached_system(
        dir: &std::path::Path,
        routes: Vec<(&'static str, u16, &'static str)>,
    ) -> (
        crate::CachedProvider<AdtProvider>,
        std::sync::mpsc::Receiver<String>,
    ) {
        let (url, requests) = serve(routes);
        let mut config = AdtConfig::new(&url, "user", "secret");
        config.proxy = AdtProxy::Off;
        (
            crate::CachedProvider::new(dir, AdtProvider::new(config)),
            requests,
        )
    }

    const PREVIEW_ONLY: &str = "<app:collection href=\"/sap/bc/adt/datapreview/freestyle\"><atom:title>x</atom:title></app:collection>";

    #[test]
    fn a_lookup_not_available_is_kept_for_no_program() {
        let dir = std::env::temp_dir().join(format!("abap-cache-750-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let routes = || vec![("/sap/bc/adt/discovery", 200, PREVIEW_ONLY)];
        let (first, _requests) = cached_system(&dir, routes());
        for program in ["ZONE", "ZTWO", "ZTHREE"] {
            assert!(first
                .enhancements(&[program.to_string()], &[])
                .unwrap()
                .is_empty());
        }
        assert_eq!(first.notes().len(), 1);
        assert!(!dir.join("lookups").exists());
        // a later run on another program than the first says so too
        let (later, _requests) = cached_system(&dir, routes());
        later.enhancements(&["ZTWO".to_string()], &[]).unwrap();
        assert!(
            later.notes()[0].starts_with("enhancements: not available"),
            "{:?}",
            later.notes()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_of_the_system_are_no_answers_to_keep() {
        let dir = std::env::temp_dir().join(format!("abap-cache-down-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ask = |p: &crate::CachedProvider<AdtProvider>| {
            (
                p.subclasses("zcl_base").unwrap().len(),
                p.badi("zbadi").unwrap().is_some(),
                p.data_definition("zview").unwrap(),
                p.enhancements(&["ZPROG".to_string()], &[]).unwrap().len(),
                p.fetch(&SourceRef::table_type("ztt")).unwrap().is_some(),
            )
        };
        let discovery = "<app:collection href=\"/sap/bc/adt/datapreview/freestyle\"><atom:title>x</atom:title></app:collection><app:collection href=\"/sap/bc/adt/enhancements/enhoxhh\"><atom:title>x</atom:title></app:collection>";
        for status in [500, 403] {
            let (down, _requests) = cached_system(
                &dir,
                vec![
                    ("/sap/bc/adt/discovery", 200, discovery),
                    ("/sap/bc/adt/datapreview/freestyle", status, ""),
                ],
            );
            // an error of a source is one of the result
            if status == 500 {
                assert_eq!(ask(&down), (0, false, None, 0, false));
                assert_eq!(
                    down.notes(),
                    [
                        "class relations: not available (HTTP 500)",
                        "BAdIs: not available (HTTP 500)",
                        "data definitions: not available (HTTP 500)",
                        "enhancements: not available (HTTP 500)",
                        "table types: not available (HTTP 500)",
                    ]
                );
            } else {
                assert!(down.subclasses("zcl_base").unwrap().is_empty());
                assert!(down.badi("zbadi").unwrap().is_none());
                assert_eq!(
                    down.notes(),
                    [
                        "class relations: not available (not authorized)",
                        "BAdIs: not available (not authorized)",
                    ]
                );
            }
            assert!(!dir.exists(), "{status}: something is kept");
        }
        // the system is back: the same cache has the answers now
        let row = "<dataPreview:tableData><dataPreview:dataSet><dataPreview:data>ZX</dataPreview:data></dataPreview:dataSet></dataPreview:tableData>";
        let up = || {
            vec![
                ("/sap/bc/adt/discovery", 200, discovery),
                ("/sap/bc/adt/datapreview/freestyle", 200, row),
            ]
        };
        let (back, _requests) = cached_system(&dir, up());
        let answers = ask(&back);
        assert_eq!((answers.0, answers.1, answers.4), (1, true, true));
        assert_eq!(answers.2.as_deref(), Some("ZX"));
        assert!(back.notes().is_empty(), "{:?}", back.notes());
        // complete answers are kept, "none" of the enhancements too
        let (again, requests) = cached_system(&dir, up());
        assert_eq!(ask(&again), answers);
        assert_eq!(requests.try_iter().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refused_queries_are_not_asked_again() {
        assert_eq!(
            query_shape("SELECT a FROM t WHERE b = 'X' AND c IN ( 'A',\n'B' )"),
            query_shape("SELECT a FROM t WHERE b = 'Y' AND c IN ( 'C' )")
        );
        assert_ne!(
            query_shape("SELECT a FROM t WHERE b = 'X'"),
            query_shape("SELECT a FROM t WHERE c = 'X'")
        );
        let dir = std::env::temp_dir().join(format!("abap-cache-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (status, asked) in [(403, 1), (400, 1), (500, 3)] {
            let (p, requests) = cached_system(
                &dir,
                vec![
                    ("/sap/bc/adt/discovery", 200, PREVIEW_ONLY),
                    ("/sap/bc/adt/datapreview/freestyle", status, ""),
                ],
            );
            for class in ["ZCL_A", "ZCL_B", "ZCL_C"] {
                assert!(p.subclasses(class).unwrap().is_empty());
            }
            assert_eq!(p.notes().len(), 1, "{:?}", p.notes());
            let previews = requests
                .try_iter()
                .filter(|r| r.contains("datapreview"))
                .count();
            assert_eq!(previews, asked, "HTTP {status}");
        }
        assert!(!dir.exists());
    }

    /// A data preview answer with `n` classes.
    fn classes(n: usize) -> &'static str {
        let rows: String = (0..n)
            .map(|i| format!("<dataPreview:data>ZCL_{i}</dataPreview:data>"))
            .collect();
        Box::leak(
            format!("<dataPreview:tableData><dataPreview:dataSet>{rows}</dataPreview:dataSet></dataPreview:tableData>")
                .into_boxed_str(),
        )
    }

    #[test]
    fn full_answers_of_the_data_preview_are_asked_again() {
        const FIRST: &str = "/sap/bc/adt/datapreview/freestyle?rowNumber=1000";
        const MORE: &str = "/sap/bc/adt/datapreview/freestyle?rowNumber=10000";
        let system = |more: usize| {
            let (url, requests) = serve(vec![
                ("/sap/bc/adt/discovery", 200, ""),
                (MORE, 200, classes(more)),
                (FIRST, 200, classes(1000)),
            ]);
            let mut config = AdtConfig::new(&url, "user", "secret");
            config.proxy = AdtProxy::Off;
            (AdtProvider::new(config), requests)
        };
        let previews = |requests: &std::sync::mpsc::Receiver<String>| {
            requests
                .try_iter()
                .filter(|p| p.contains("datapreview"))
                .count()
        };
        let dir = std::env::temp_dir().join(format!("abap-cache-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // more than the first answer had: all of them, and kept
        let (adt, requests) = system(1200);
        let cached = crate::CachedProvider::new(dir.join("all"), adt);
        assert_eq!(cached.implementations("zif_x").unwrap().len(), 1200);
        assert!(cached.notes().is_empty(), "{:?}", cached.notes());
        assert_eq!(previews(&requests), 2);
        assert!(dir.join("all/lookups/implementations/ZIF_X.json").exists());

        // still cut, by our limit or one of the system: a note, never
        // kept, also when the provider repeats its answer without a new note
        for limit in [10_000, 5_000, 1_000] {
            let (adt, _requests) = system(limit);
            let cached = crate::CachedProvider::new(dir.join("cut"), adt);
            for _ in 0..2 {
                assert_eq!(cached.implementations("zif_x").unwrap().len(), limit);
            }
            let notes = cached.notes();
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert!(
                notes[0].starts_with(&format!("data preview: only the first {limit} rows read"))
                    && notes[0].contains("refclsname = 'ZIF_X'"),
                "{notes:?}"
            );
            assert!(!dir.join("cut/lookups").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The table preview gives one row more than asked for: 10,001 are cut.
    #[test]
    fn cut_answers_of_the_table_preview_are_noted() {
        for (rows, cut) in [(1200, false), (1001, true), (10_001, true)] {
            let (url, _requests) = serve(vec![
                ("/sap/bc/adt/discovery", 200, ""),
                ("/sap/bc/adt/datapreview/freestyle", 400, REJECTED),
                (
                    "/sap/bc/adt/datapreview/ddic?rowNumber=10000",
                    200,
                    classes(rows),
                ),
                (
                    "/sap/bc/adt/datapreview/ddic?rowNumber=1000",
                    200,
                    classes(1001),
                ),
            ]);
            let mut config = AdtConfig::new(&url, "user", "secret");
            config.proxy = AdtProxy::Off;
            let adt = AdtProvider::new(config);
            assert_eq!(adt.implementations("zif_x").unwrap().len(), rows);
            let notes = adt.notes();
            assert_eq!(
                notes.iter().any(|n| n.contains("only the first")),
                cut,
                "{rows}: {notes:?}"
            );
        }
    }

    #[test]
    fn data_preview_rows() {
        let xml = "<dataPreview:tableData><dataPreview:columns><dataPreview:metadata dataPreview:name=\"A\"/>            <dataPreview:dataSet><dataPreview:data>X1</dataPreview:data><dataPreview:data/></dataPreview:dataSet>            </dataPreview:columns><dataPreview:columns><dataPreview:metadata dataPreview:name=\"B\"/>            <dataPreview:dataSet><dataPreview:data> y1 </dataPreview:data><dataPreview:data>Y2</dataPreview:data>            </dataPreview:dataSet></dataPreview:columns></dataPreview:tableData>";
        assert_eq!(preview_rows(xml), [["X1", "y1"], ["", "Y2"]]);
        assert_eq!(first_column(preview_rows(xml)), ["X1"]);
        // an empty answer has no rows
        assert!(preview_rows(
            "<dataPreview:tableData><dataPreview:dataSet/></dataPreview:tableData>"
        )
        .is_empty());
    }

    #[test]
    fn badis_from_the_badi_tables() {
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            (
                "/sap/bc/adt/datapreview/freestyle",
                200,
                "<dataPreview:tableData><dataPreview:columns><dataPreview:dataSet><dataPreview:data>ZIF_X</dataPreview:data></dataPreview:dataSet></dataPreview:columns><dataPreview:columns><dataPreview:dataSet><dataPreview:data/></dataPreview:dataSet></dataPreview:columns></dataPreview:tableData>",
            ),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        // every query gets the same answer: the definition row, then one class
        let b = adt.badi("zbadi_x").unwrap().unwrap();
        assert_eq!(b.name, "ZBADI_X");
        assert_eq!(b.interface.as_deref(), Some("ZIF_X"));
        assert_eq!(b.implementations, ["ZIF_X"]);
        assert_eq!(b.fallback, None);
        assert!(!b.classic);
        adt.badi("ZBADI_X").unwrap();
        // names that are no ABAP names are not put into SQL
        assert!(adt.classic_badi("X' OR '1' = '1").unwrap().is_none());
        let paths: Vec<String> = requests.try_iter().collect();
        assert_eq!(
            paths.iter().filter(|p| p.contains("freestyle")).count(),
            2,
            "{paths:?}"
        );
    }

    #[test]
    fn authorization_errors_are_reported() {
        let (url, _) = serve(vec![]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "", ""));
        // the test server rejects requests without credentials only; send none by
        // using a provider whose header the server does not see as basic auth
        let mut bad = adt;
        bad.authorization = String::new();
        match bad.fetch(&SourceRef::program("ZREPORT")) {
            Err(SourceError::Auth { .. }) => {}
            other => panic!("expected auth error, got {other:?}"),
        }
    }

    #[test]
    fn search_result_parsing() {
        let xml =
            r#"<x adtcore:uri="/sap/bc/adt/functions/groups/%2fabc%2fgrp/fmodules/%2fabc%2ffm"/>"#;
        assert_eq!(
            group_from_search(xml, "/ABC/FM").as_deref(),
            Some("/ABC/GRP")
        );
        assert_eq!(group_from_search(xml, "OTHER"), None);
    }

    /// The columns of a data preview answer, each with its values.
    fn preview(columns: &[&[&str]]) -> &'static str {
        let mut xml = String::from("<dataPreview:tableData>");
        for values in columns {
            xml.push_str("<dataPreview:columns><dataPreview:dataSet>");
            for v in *values {
                xml.push_str(&format!("<dataPreview:data>{v}</dataPreview:data>"));
            }
            xml.push_str("</dataPreview:dataSet></dataPreview:columns>");
        }
        xml.push_str("</dataPreview:tableData>");
        Box::leak(xml.into_boxed_str())
    }

    const REJECTED: &str = "<exc:exception><message lang=\"EN\">Field FULL_NAME is a long string</message></exc:exception>";

    #[test]
    fn rejected_free_form_sql_falls_back_to_the_table_preview() {
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            ("/sap/bc/adt/datapreview/freestyle", 400, REJECTED),
            ("/sap/bc/adt/datapreview/ddic", 200, preview(&[&["ZCL_A"]])),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        assert_eq!(
            adt.implementing_classes("zif_x").unwrap(),
            Some(vec!["ZCL_A".to_string()])
        );
        assert!(adt.notes().is_empty());
        let paths: Vec<String> = requests.try_iter().collect();
        assert!(
            paths
                .iter()
                .any(|p| p.contains("ddicEntityName=SEOMETAREL")),
            "{paths:?}"
        );
    }

    #[test]
    fn session_setup_is_kept_with_the_cache() {
        let dir = std::env::temp_dir().join(format!("abap-setup-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let discovery = "<app:collection href=\"/sap/bc/adt/datapreview/freestyle\"><atom:title>x</atom:title></app:collection>";
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, discovery),
            (
                "/sap/bc/adt/system/components",
                200,
                "<atom:entry><atom:id>SAP_BASIS</atom:id><atom:title>750;SAPK-75035INSAPBASIS;0035;SAP Basis Component</atom:title></atom:entry>",
            ),
        ]);
        let note = "enhancements: not available (the ADT discovery has no enhancements/enhoxhh to read their code, SAP_BASIS 750 SP 0035)";
        let first = AdtProvider::new(AdtConfig::new(&url, "user", "secret")).with_setup_cache(&dir);
        assert!(first
            .enhancements(&["ZPROG".to_string()], &[])
            .unwrap()
            .is_empty());
        assert_eq!(first.notes(), [note]);
        let paths: Vec<String> = requests.try_iter().collect();
        assert_eq!(paths.len(), 2, "{paths:?}");

        // a later run: the same answer, no request
        let again = AdtProvider::new(AdtConfig::new(&url, "user", "secret")).with_setup_cache(&dir);
        assert!(again
            .enhancements(&["ZPROG".to_string()], &[])
            .unwrap()
            .is_empty());
        assert_eq!(again.notes(), [note]);
        let paths: Vec<String> = requests.try_iter().collect();
        assert!(paths.is_empty(), "{paths:?}");

        // without a discovery kept, the session that the first POST opens
        // keeps it
        std::fs::remove_file(dir.join(DISCOVERY_FILE)).unwrap();
        let third = AdtProvider::new(AdtConfig::new(&url, "user", "secret")).with_setup_cache(&dir);
        third.capabilities();
        assert!(dir.join(DISCOVERY_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_lookups_become_notes_not_errors() {
        let (url, _) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            ("/sap/bc/adt/datapreview/freestyle", 400, REJECTED),
            (
                "/sap/bc/adt/system/components",
                200,
                "<atom:entry><atom:id>SAP_BASIS</atom:id><atom:title>750;SAPK-75035INSAPBASIS;0035;SAP Basis Component</atom:title></atom:entry>",
            ),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        assert_eq!(adt.implementing_classes("zif_x").unwrap(), None);
        assert_eq!(
            adt.notes(),
            ["class relations: not available (the data preview rejects the query: Field FULL_NAME is a long string, SAP_BASIS 750 SP 0035)"]
        );
    }

    #[test]
    fn table_types_from_their_dictionary_table() {
        let discovery = "<app:collection href=\"/sap/bc/adt/datapreview/freestyle\"><atom:title>x</atom:title></app:collection>";
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, discovery),
            (
                "/sap/bc/adt/datapreview/freestyle",
                200,
                preview(&[&["ZS_ROW"], &["S"], &["STRU"], &["000000"], &[""]]),
            ),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        let s = adt
            .fetch(&SourceRef::table_type("ztt_rows"))
            .unwrap()
            .unwrap();
        assert_eq!(
            s.text,
            "<DD40V><TYPENAME>ZTT_ROWS</TYPENAME><ROWTYPE>ZS_ROW</ROWTYPE><ROWKIND>S</ROWKIND>\
             <DATATYPE>STRU</DATATYPE><LENG>000000</LENG></DD40V>"
        );
        // names that are no ABAP names are not put into SQL
        assert!(adt
            .fetch(&SourceRef::table_type("x' OR '1"))
            .unwrap()
            .is_none());
        let paths: Vec<String> = requests.try_iter().collect();
        assert!(!paths.iter().any(|p| p.contains("tabletypes")), "{paths:?}");
        assert_eq!(paths.iter().filter(|p| p.contains("freestyle")).count(), 1);
    }

    #[test]
    fn discovery_tells_which_lookups_exist() {
        let discovery = "<app:collection href=\"/sap/bc/adt/datapreview/freestyle\"><atom:title>x</atom:title></app:collection><app:collection href=\"/sap/bc/adt/ddic/dataelements\"><app:accept>application/vnd.sap.adt.dataelements.v1+xml</app:accept></app:collection>";
        let c = Capabilities::from_discovery(discovery);
        assert!(c.offers(FREESTYLE));
        assert!(!c.offers(TABLE_PREVIEW));
        assert!(!c.offers(ENHANCEMENT_IMPLEMENTATIONS));
        assert_eq!(
            c.accepts(DATA_ELEMENTS),
            ["application/vnd.sap.adt.dataelements.v1+xml"]
        );
        // a discovery that could not be read assumes everything
        assert!(Capabilities::default().offers(ENHANCEMENT_IMPLEMENTATIONS));

        let (url, requests) = serve(vec![("/sap/bc/adt/discovery", 200, discovery)]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        assert!(adt
            .enhancements(&["ZPROG".to_string()], &[])
            .unwrap()
            .is_empty());
        assert!(adt.notes()[0].starts_with(
            "enhancements: not available (the ADT discovery has no enhancements/enhoxhh"
        ));
        let paths: Vec<String> = requests.try_iter().collect();
        assert!(
            !paths.iter().any(|p| p.contains("datapreview")),
            "{paths:?}"
        );
        // no database tables as source, like SAP_BASIS 7.50: a name that is
        // no structure is not asked as a table
        assert!(adt
            .fetch(&SourceRef::new(ObjectKind::Tabl, "PA0001"))
            .unwrap()
            .is_none());
        let paths: Vec<String> = requests.try_iter().collect();
        assert!(
            paths.iter().any(|p| p.contains("/ddic/structures/")),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.contains("/ddic/tables/")),
            "{paths:?}"
        );
    }

    #[test]
    fn main_program_of_a_function_group() {
        let (url, _) = serve(vec![(
            "/sap/bc/adt/functions/groups/zgrp/source/main",
            200,
            "INCLUDE lzgrptop.",
        )]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        let fetch = |name: &str| adt.fetch(&SourceRef::program(name)).unwrap();
        assert_eq!(fetch("SAPLZGRP").unwrap().text, "INCLUDE lzgrptop.");
        assert!(fetch("ZGRP").is_none());
    }

    #[test]
    fn function_module_hooks_are_matched_on_the_client() {
        let (url, _) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            (
                "/sap/bc/adt/repository/informationsystem/search",
                200,
                r#"<x adtcore:uri="/sap/bc/adt/functions/groups/zgrp/fmodules/zfm"/>"#,
            ),
            // the hook of ZFM, and one of another module of the same group
            (
                "/sap/bc/adt/datapreview/freestyle",
                200,
                preview(&[
                    &["ZENH", "ZOTHER"],
                    &["1", "1"],
                    &["D", "D"],
                    &["\\FU:ZFM\\EI", "\\FU:OTHER\\EI"],
                    &["SAPLZGRP", "SAPLZGRP"],
                ]),
            ),
            (
                "/sap/bc/adt/enhancements/enhoxhh/zenh/source/main",
                200,
                "ENHANCEMENT 1  .\n  x = 1.\nENDENHANCEMENT.",
            ),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        let hooks = adt.enhancements(&[], &["ZFM".to_string()]).unwrap();
        assert_eq!(hooks.len(), 1, "{:?}", adt.notes());
        assert_eq!(hooks[0].enhancement, "ZENH");
        assert!(hooks[0].code.contains("x = 1."));
    }

    #[test]
    fn parallel_lookups_of_a_badi_ask_once() {
        let (url, requests) = serve(vec![
            ("/sap/bc/adt/discovery", 200, ""),
            ("/sap/bc/adt/datapreview/freestyle", 200, preview(&[])),
        ]);
        let adt = AdtProvider::new(AdtConfig::new(&url, "user", "secret"));
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    barrier.wait();
                    assert_eq!(adt.classic_badi("ZIF_EX_X").unwrap(), None);
                });
            }
        });
        let previews = requests
            .try_iter()
            .filter(|p| p.contains("datapreview"))
            .count();
        assert_eq!(previews, 1);
    }

    #[test]
    fn data_elements_in_the_newest_xml_version() {
        let v1 = "application/vnd.sap.adt.dataelements.v1+xml";
        let v2 = "application/vnd.sap.adt.dataelements.v2+xml";
        // SAP_BASIS 816 lists HTML too, which sorts after the XML types
        assert_eq!(data_element_type(&[v2, "text/html"]), v2);
        assert_eq!(data_element_type(&[v1]), v1);
        assert_eq!(data_element_type(&[v1, v2]), v2);
        assert_eq!(data_element_type(&["text/html"]), v2);
        assert_eq!(data_element_type(&[]), v2);
    }

    #[test]
    fn rejection_message_on_one_line() {
        assert_eq!(rejection(REJECTED), "Field FULL_NAME is a long string");
        assert_eq!(rejection("no xml\n here"), "no xml here");
    }
}
