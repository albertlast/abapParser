//! Where ABAP source code comes from: abapGit style folders, a disk cache,
//! or an SAP system through the ADT REST API.
//!
//! Objects are addressed with [`SourceRef`], written like `PROG:ZREPORT`,
//! `CLAS:ZCL_ORDERS`, `CLAS:ZCL_ORDERS/implementations`, `INTF:ZIF_X`,
//! `FUGR:ZORDERS` or `FUNC:Z_ORDER_CREATE`; dictionary types as
//! `TABL:BAPIRET2` (structures and tables) and `DTEL:XUBNAME`, CDS data
//! definitions as `DDLS:I_COUNTRY`, the code of enhancement implementations
//! as `ENHO:ZENH`.

#[cfg(feature = "adt")]
mod adt;
mod badi;
mod cache;
mod fs;
mod host;
mod mock;
mod options;
mod tables;

#[cfg(feature = "adt")]
pub use adt::{AdtConfig, AdtProvider, AdtProxy};
pub use badi::Badi;
pub use cache::CachedProvider;
pub use fs::FsProvider;
pub use host::{FetchFn, FnProvider, HostFn, QueryFn};
pub use mock::{MockAdtConfig, MockAdtServer, MockRelease};
pub use options::{AdtOptions, ProviderOptions, ProxyOption};
pub use tables::{Query, Rows};

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ObjectKind {
    /// program or include
    Prog,
    Clas,
    Intf,
    /// function group, its main program SAPL<group>
    Fugr,
    /// function module
    Func,
    /// dictionary structure or table: ADT gives its DDL source, abapGit
    /// its `.tabl.xml`
    Tabl,
    /// dictionary data element: ADT and abapGit give XML
    Dtel,
    /// dictionary domain, abapGit XML; ADT gives the type of a domain with
    /// the data element, so it is not fetched from a system
    Doma,
    /// dictionary table type: ADT and abapGit give XML
    Ttyp,
    /// type group, `TYPE-POOL name.`; abapGit `.type.abap`
    Type,
    /// CDS data definition, its DDL source; abapGit `.ddls.asddls`
    Ddls,
    /// enhancement implementation, its code (`ENHANCEMENT 1 ...`) as ADT's
    /// `enhancements/enhoxhh/<name>/source/main` gives it; asked for the
    /// hooks the enhancement index names
    Enho,
}

impl ObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectKind::Prog => "PROG",
            ObjectKind::Clas => "CLAS",
            ObjectKind::Intf => "INTF",
            ObjectKind::Fugr => "FUGR",
            ObjectKind::Func => "FUNC",
            ObjectKind::Tabl => "TABL",
            ObjectKind::Dtel => "DTEL",
            ObjectKind::Doma => "DOMA",
            ObjectKind::Ttyp => "TTYP",
            ObjectKind::Type => "TYPE",
            ObjectKind::Ddls => "DDLS",
            ObjectKind::Enho => "ENHO",
        }
    }
}

/// Source parts of a global class besides the main part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ClassPart {
    /// local type definitions, abapGit `.clas.locals_def.abap`
    Definitions,
    /// local class implementations, abapGit `.clas.locals_imp.abap`
    Implementations,
    Macros,
    TestClasses,
}

impl ClassPart {
    pub const ALL: [ClassPart; 4] = [
        ClassPart::Definitions,
        ClassPart::Implementations,
        ClassPart::Macros,
        ClassPart::TestClasses,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ClassPart::Definitions => "definitions",
            ClassPart::Implementations => "implementations",
            ClassPart::Macros => "macros",
            ClassPart::TestClasses => "testclasses",
        }
    }
}

/// An ABAP source object. Names are kept upper case.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SourceRef {
    pub kind: ObjectKind,
    pub name: String,
    /// class part, only for [`ObjectKind::Clas`]
    pub part: Option<ClassPart>,
}

impl SourceRef {
    pub fn new(kind: ObjectKind, name: &str) -> Self {
        SourceRef {
            kind,
            name: name.trim().to_ascii_uppercase(),
            part: None,
        }
    }

    pub fn program(name: &str) -> Self {
        Self::new(ObjectKind::Prog, name)
    }

    pub fn class(name: &str) -> Self {
        Self::new(ObjectKind::Clas, name)
    }

    pub fn interface(name: &str) -> Self {
        Self::new(ObjectKind::Intf, name)
    }

    pub fn function_group(name: &str) -> Self {
        Self::new(ObjectKind::Fugr, name)
    }

    pub fn function_module(name: &str) -> Self {
        Self::new(ObjectKind::Func, name)
    }

    pub fn table(name: &str) -> Self {
        Self::new(ObjectKind::Tabl, name)
    }

    pub fn data_element(name: &str) -> Self {
        Self::new(ObjectKind::Dtel, name)
    }

    pub fn domain(name: &str) -> Self {
        Self::new(ObjectKind::Doma, name)
    }

    pub fn table_type(name: &str) -> Self {
        Self::new(ObjectKind::Ttyp, name)
    }

    pub fn type_group(name: &str) -> Self {
        Self::new(ObjectKind::Type, name)
    }

    pub fn data_definition(name: &str) -> Self {
        Self::new(ObjectKind::Ddls, name)
    }

    pub fn with_part(mut self, part: ClassPart) -> Self {
        self.part = Some(part);
        self
    }

    /// The object without a class part.
    pub fn object(&self) -> SourceRef {
        SourceRef {
            part: None,
            ..self.clone()
        }
    }
}

impl fmt::Display for SourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.name)?;
        if let Some(p) = self.part {
            write!(f, "/{}", p.as_str())?;
        }
        Ok(())
    }
}

impl FromStr for SourceRef {
    type Err = String;

    /// `KIND:NAME[/part]`, kind one of PROG, CLAS, INTF, FUGR, FUNC, TABL, DTEL, DOMA,
    /// TTYP, TYPE, DDLS, ENHO
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let (kind, rest) = s
            .split_once(':')
            .ok_or_else(|| format!("expected KIND:NAME, got {s:?}"))?;
        let kind = match kind.trim().to_ascii_uppercase().as_str() {
            "PROG" => ObjectKind::Prog,
            "CLAS" => ObjectKind::Clas,
            "INTF" => ObjectKind::Intf,
            "FUGR" => ObjectKind::Fugr,
            "FUNC" => ObjectKind::Func,
            "TABL" => ObjectKind::Tabl,
            "DTEL" => ObjectKind::Dtel,
            "DOMA" => ObjectKind::Doma,
            "TTYP" => ObjectKind::Ttyp,
            "TYPE" => ObjectKind::Type,
            "DDLS" => ObjectKind::Ddls,
            "ENHO" => ObjectKind::Enho,
            other => return Err(format!("unknown object kind {other:?}")),
        };
        // names may contain namespaces like /ABC/ZCL_X; a part follows the
        // last '/', and without one a name starting with '/' is a namespace
        let (name, part) = match rest.rsplit_once('/') {
            Some((n, p)) if kind == ObjectKind::Clas && !n.is_empty() && !n.ends_with('/') => {
                match ClassPart::ALL
                    .into_iter()
                    .find(|x| x.as_str().eq_ignore_ascii_case(p))
                {
                    Some(part) => (n, Some(part)),
                    None if rest.trim_start().starts_with('/') => (rest, None),
                    None => return Err(format!("unknown class part {p:?}")),
                }
            }
            _ => (rest, None),
        };
        if name.trim().is_empty() {
            return Err(format!("missing name in {s:?}"));
        }
        Ok(SourceRef {
            kind,
            name: name.trim().to_ascii_uppercase(),
            part,
        })
    }
}

/// Code an enhancement implementation adds to a program: at an
/// enhancement point, or implicitly at the begin or end of a form, function
/// module, method or include.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    /// the enhancement implementation, upper case
    pub enhancement: String,
    /// where the code goes, as SAP writes it, like
    /// `\PR:ZREPORT\EX:ZPOINT\EI` or `\PR:ZREPORT\FO:SAVE\SE:END\EI`
    pub position: String,
    /// `ENHANCEMENT n ...` to `ENDENHANCEMENT.`
    pub code: String,
    /// file path or URL the code came from
    pub origin: String,
}

impl Hook {
    /// A part of the position by its key, like `FO` for the form; upper case.
    pub fn part(&self, key: &str) -> Option<String> {
        self.position.split('\\').find_map(|p| {
            p.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.trim().to_ascii_uppercase())
        })
    }
}

/// A screen (dynpro) of a program with its flow logic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// the number, four digits like `0100`
    pub number: String,
    /// `PROCESS BEFORE OUTPUT.` and what follows, empty where not known
    pub flow_logic: String,
    /// where the flow logic is from
    pub origin: String,
}

#[derive(Debug, Clone)]
pub struct Source {
    pub reference: SourceRef,
    pub text: String,
    /// file path or URL the text came from
    pub origin: String,
    /// read from a disk cache, not from the system
    pub cached: bool,
}

#[derive(Debug)]
pub enum SourceError {
    Io(std::io::Error),
    /// HTTP status other than 404
    Http {
        status: u16,
        url: String,
    },
    /// authentication failed, HTTP 401 or 403
    Auth {
        url: String,
    },
    /// no answer: connection, timeout, proxy, or the answer broke off
    Network(String),
    Other(String),
}

impl SourceError {
    /// Whether trying again may succeed: network failures, HTTP 408, 429
    /// and 5xx.
    pub fn retryable(&self) -> bool {
        match self {
            SourceError::Network(_) => true,
            SourceError::Http { status, .. } => matches!(status, 408 | 429 | 500..=599),
            _ => false,
        }
    }

    /// The error a function of the host reports for `what`, like `fetch
    /// CLAS:ZCL_X`: by its HTTP `status` (401 and 403 authorization, others
    /// HTTP; 404 and 410 are no error but not found, `None`), else by its
    /// `code`: `network`, or one of Node.js and the operating system like
    /// `ECONNREFUSED`, `ETIMEDOUT`, `ENOTFOUND`, `UND_ERR_...` or
    /// `TimeoutError` is a network error; `io`, or another `E...` code like
    /// `ENOENT` or `EACCES`, a file error; anything else is other.
    pub fn from_host(
        what: &str,
        message: &str,
        status: Option<u16>,
        code: Option<&str>,
    ) -> Option<SourceError> {
        let detail = format!("{what}: {message}");
        match status {
            Some(404 | 410) => return None,
            Some(401 | 403) => return Some(SourceError::Auth { url: detail }),
            Some(status @ 100..=599) => {
                return Some(SourceError::Http {
                    status,
                    url: detail,
                })
            }
            _ => {}
        }
        let code = code.unwrap_or_default().trim();
        const NETWORK: [&str; 13] = [
            "ECONNREFUSED",
            "ECONNRESET",
            "ECONNABORTED",
            "ETIMEDOUT",
            "ESOCKETTIMEDOUT",
            "ENOTFOUND",
            "EAI_AGAIN",
            "EHOSTUNREACH",
            "EHOSTDOWN",
            "ENETUNREACH",
            "ENETDOWN",
            "EPIPE",
            "TimeoutError",
        ];
        if code.eq_ignore_ascii_case("network")
            || NETWORK.contains(&code)
            || code.starts_with("UND_ERR")
        {
            return Some(SourceError::Network(detail));
        }
        // errno names; Node.js' own codes are ERR_...
        let errno = code.len() > 1
            && code.starts_with('E')
            && !code.starts_with("ERR_")
            && code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if code.eq_ignore_ascii_case("io") || errno {
            let kind = match code {
                "ENOENT" => std::io::ErrorKind::NotFound,
                "EACCES" | "EPERM" => std::io::ErrorKind::PermissionDenied,
                _ => std::io::ErrorKind::Other,
            };
            return Some(SourceError::Io(std::io::Error::new(kind, detail)));
        }
        Some(SourceError::Other(detail))
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::Io(e) => write!(f, "{e}"),
            SourceError::Http { status, url } => write!(f, "HTTP {status} for {url}"),
            SourceError::Auth { url } => write!(f, "not authorized for {url}"),
            SourceError::Network(m) | SourceError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for SourceError {}

impl From<std::io::Error> for SourceError {
    fn from(e: std::io::Error) -> Self {
        SourceError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, SourceError>;

/// Delivers source code of ABAP objects; `Ok(None)` when the object does not exist.
pub trait SourceProvider: Send + Sync {
    fn fetch(&self, reference: &SourceRef) -> Result<Option<Source>>;

    /// Function modules of a function group, when the provider can list them.
    /// Needed where the group's include structure is not available, e.g. abapGit.
    fn function_modules(&self, _group: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The screens of a program, a function group's by its main program
    /// `SAPL<group>`, with their flow logic, when the provider knows them.
    fn screens(&self, _program: &str) -> Result<Vec<Screen>> {
        Ok(Vec::new())
    }

    /// The abapGit XML of the function group of a function module
    /// (`<group>.fugr.xml`), which has its signature also where the source
    /// has none, like generated table maintenance modules.
    fn function_interface(&self, _function: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// The function group of a function module, upper case, when the
    /// provider knows it, like `ZGRP` or `/ABC/GRP`.
    fn function_group(&self, _function: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Global classes implementing an interface, also through an interface
    /// that includes it, upper case, when the provider can list them. May name more classes, e.g. an SAP system
    /// answers with its where-used list; callers check the class sources.
    fn implementations(&self, _interface: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Global classes inheriting directly from a class, upper case, when the
    /// provider can list them.
    fn subclasses(&self, _class: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Code of enhancement implementations active in the programs named
    /// (main programs, includes, class pools like `ZCL_X=====...CP`) and in
    /// the function modules named, when the provider knows them.
    fn enhancements(
        &self,
        _programs: &[String],
        _function_modules: &[String],
    ) -> Result<Vec<Hook>> {
        Ok(Vec::new())
    }

    /// A BAdI of an enhancement spot by its name, when the provider knows it.
    fn badi(&self, _name: &str) -> Result<Option<Badi>> {
        Ok(None)
    }

    /// A classic BAdI by its interface, like `IF_EX_<name>`, when the
    /// provider knows it.
    fn classic_badi(&self, _interface: &str) -> Result<Option<Badi>> {
        Ok(None)
    }

    /// The interface of a classic BAdI by its name, the exit name of
    /// `CL_EXITHANDLER`, upper case, when the provider knows it: most are
    /// `IF_EX_<name>`, not all.
    fn exit_interface(&self, _exit: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// The database tables of HR infotypes by infotype number (T777D);
    /// `None` when the provider cannot tell.
    fn infotype_tables(&self) -> Result<Option<std::collections::HashMap<String, InfotypeTables>>> {
        Ok(None)
    }

    /// The data definition (DDLS) that defines a CDS entity, upper case,
    /// when the provider knows it: DDIC-based views and table functions may
    /// have another name than their data definition, like the entity
    /// `CDSFRWK_TF_FLIGHT_DETAILS` of `CDS_TF_FLIGHT_DETAILS`. Also for the
    /// SQL view of a DDIC-based view, `IFICOUNTRY` of `I_COUNTRY`.
    fn data_definition(&self, _entity: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// The data definitions of several CDS entities at once, entity to data
    /// definition, upper case; an entity without one is left out. `None`
    /// when the provider cannot tell which have none: then each is asked
    /// by itself.
    fn data_definitions(
        &self,
        _entities: &[String],
    ) -> Result<Option<std::collections::HashMap<String, String>>> {
        Ok(None)
    }

    /// The tables of the views of the ABAP Dictionary (SE11) among the
    /// names, upper case; a name that is no such view is left out. `None`
    /// when the provider cannot tell.
    fn view_tables(
        &self,
        _names: &[String],
    ) -> Result<Option<std::collections::HashMap<String, Vec<String>>>> {
        Ok(None)
    }

    /// Lookups this provider could not do on its system, like
    /// `enhancements: not available (...)`. Not errors: the analysis goes on
    /// without them.
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Short description for messages, e.g. the folder or URL.
    fn describe(&self) -> String;
}

/// The database tables of an HR infotype, upper case.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InfotypeTables {
    /// of employees, or of the objects of personnel planning: `PA0001`,
    /// `HRP1000` or a table of another name
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub table: Option<String>,
    /// of applicants: `PB0002`
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub applicants: Option<String>,
}

/// Asks providers in order; the first one that has the object wins.
pub struct ChainProvider {
    providers: Vec<Box<dyn SourceProvider>>,
}

impl ChainProvider {
    pub fn new(providers: Vec<Box<dyn SourceProvider>>) -> Self {
        ChainProvider { providers }
    }
}

impl SourceProvider for ChainProvider {
    fn fetch(&self, reference: &SourceRef) -> Result<Option<Source>> {
        for p in &self.providers {
            if let Some(s) = p.fetch(reference)? {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    fn function_modules(&self, group: &str) -> Result<Vec<String>> {
        for p in &self.providers {
            let fms = p.function_modules(group)?;
            if !fms.is_empty() {
                return Ok(fms);
            }
        }
        Ok(Vec::new())
    }

    fn function_interface(&self, function: &str) -> Result<Option<String>> {
        for p in &self.providers {
            if let Some(x) = p.function_interface(function)? {
                return Ok(Some(x));
            }
        }
        Ok(None)
    }

    fn function_group(&self, function: &str) -> Result<Option<String>> {
        for p in &self.providers {
            if let Some(g) = p.function_group(function)? {
                return Ok(Some(g));
            }
        }
        Ok(None)
    }

    fn screens(&self, program: &str) -> Result<Vec<Screen>> {
        for p in &self.providers {
            let screens = p.screens(program)?;
            if !screens.is_empty() {
                return Ok(screens);
            }
        }
        Ok(Vec::new())
    }

    fn implementations(&self, interface: &str) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.providers {
            for c in p.implementations(interface)? {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        Ok(out)
    }

    fn subclasses(&self, class: &str) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.providers {
            for c in p.subclasses(class)? {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
        }
        Ok(out)
    }

    fn enhancements(&self, programs: &[String], function_modules: &[String]) -> Result<Vec<Hook>> {
        let mut out: Vec<Hook> = Vec::new();
        for p in &self.providers {
            for h in p.enhancements(programs, function_modules)? {
                let known = out
                    .iter()
                    .any(|o| o.enhancement == h.enhancement && o.position == h.position);
                if !known {
                    out.push(h);
                }
            }
        }
        Ok(out)
    }

    fn badi(&self, name: &str) -> Result<Option<Badi>> {
        merged(self.providers.iter().map(|p| p.badi(name)))
    }

    fn classic_badi(&self, interface: &str) -> Result<Option<Badi>> {
        merged(self.providers.iter().map(|p| p.classic_badi(interface)))
    }

    fn exit_interface(&self, exit: &str) -> Result<Option<String>> {
        for p in &self.providers {
            if let Some(i) = p.exit_interface(exit)? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    fn infotype_tables(&self) -> Result<Option<std::collections::HashMap<String, InfotypeTables>>> {
        for p in &self.providers {
            if let Some(t) = p.infotype_tables()? {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    fn data_definition(&self, entity: &str) -> Result<Option<String>> {
        for p in &self.providers {
            if let Some(d) = p.data_definition(entity)? {
                return Ok(Some(d));
            }
        }
        Ok(None)
    }

    /// Only when every provider can tell, the first one's answer first.
    fn data_definitions(
        &self,
        entities: &[String],
    ) -> Result<Option<std::collections::HashMap<String, String>>> {
        let mut out = std::collections::HashMap::new();
        for p in &self.providers {
            let Some(found) = p.data_definitions(entities)? else {
                return Ok(None);
            };
            for (entity, ddls) in found {
                out.entry(entity).or_insert(ddls);
            }
        }
        Ok(Some(out))
    }

    /// What the providers that can tell know, the first one's answer first.
    fn view_tables(
        &self,
        names: &[String],
    ) -> Result<Option<std::collections::HashMap<String, Vec<String>>>> {
        let mut out: Option<std::collections::HashMap<String, Vec<String>>> = None;
        for p in &self.providers {
            for (view, tables) in p.view_tables(names)?.into_iter().flatten() {
                out.get_or_insert_default().entry(view).or_insert(tables);
            }
        }
        Ok(out)
    }

    fn notes(&self) -> Vec<String> {
        self.providers.iter().flat_map(|p| p.notes()).collect()
    }

    fn describe(&self) -> String {
        self.providers
            .iter()
            .map(|p| p.describe())
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

/// Whether a hook is in one of the programs or function modules: by the
/// program, include, function module or, for class pools, class of its
/// position.
pub(crate) fn hook_matches(h: &Hook, programs: &[String], function_modules: &[String]) -> bool {
    let named = |names: &[String], value: Option<String>| {
        value.is_some_and(|v| names.iter().any(|n| n.eq_ignore_ascii_case(&v)))
    };
    let classes: Vec<String> = programs.iter().filter_map(|p| class_of_pool(p)).collect();
    named(programs, h.part("PR"))
        || named(programs, h.part("IC"))
        || named(function_modules, h.part("FU"))
        || named(&classes, h.part("TY"))
}

/// The class of a class pool name like `ZCL_X=========================CP`.
pub fn class_of_pool(program: &str) -> Option<String> {
    let name = program.strip_suffix("CP")?;
    name.ends_with('=')
        .then(|| name.trim_end_matches('=').to_ascii_uppercase())
}

/// The name of the class pool of a class, its main program.
pub fn class_pool(class: &str) -> String {
    format!("{:=<30}CP", class.to_ascii_uppercase())
}

/// What all providers know of a BAdI, e.g. the definition from an SAP
/// system and more implementations from a folder.
fn merged(answers: impl Iterator<Item = Result<Option<Badi>>>) -> Result<Option<Badi>> {
    let mut out: Option<Badi> = None;
    for b in answers {
        if let Some(b) = b? {
            match &mut out {
                Some(o) => o.merge(b),
                None => out = Some(b),
            }
        }
    }
    Ok(out)
}

/// A provider with fixed sources, for tests and for sources passed in by callers.
#[derive(Default)]
pub struct MemoryProvider {
    sources: std::collections::HashMap<SourceRef, String>,
    badis: Vec<Badi>,
    hooks: Vec<Hook>,
    /// function module -> function group, upper case
    groups: std::collections::HashMap<String, String>,
}

impl MemoryProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, reference: SourceRef, text: impl Into<String>) {
        self.sources.insert(reference, text.into());
    }

    /// The function group of a function module.
    pub fn insert_function_group(&mut self, function: &str, group: &str) {
        self.groups
            .insert(function.to_ascii_uppercase(), group.to_ascii_uppercase());
    }

    /// A BAdI, classic or of an enhancement spot.
    pub fn insert_badi(&mut self, badi: Badi) {
        self.badis.push(badi);
    }

    /// Code of an enhancement implementation.
    pub fn insert_hook(&mut self, hook: Hook) {
        self.hooks.push(hook);
    }

    /// Global classes whose main source matches, sorted.
    fn classes(&self, matches: impl Fn(&str, &str) -> bool) -> Vec<String> {
        self.objects(ObjectKind::Clas, matches)
    }

    fn objects(&self, kind: ObjectKind, matches: impl Fn(&str, &str) -> bool) -> Vec<String> {
        let mut out: Vec<String> = self
            .sources
            .iter()
            .filter(|(r, text)| r.kind == kind && r.part.is_none() && matches(text, &r.name))
            .map(|(r, _)| r.name.clone())
            .collect();
        out.sort();
        out
    }
}

impl SourceProvider for MemoryProvider {
    fn fetch(&self, reference: &SourceRef) -> Result<Option<Source>> {
        Ok(self.sources.get(reference).map(|t| Source {
            reference: reference.clone(),
            text: t.clone(),
            origin: format!("memory:{reference}"),
            cached: false,
        }))
    }

    fn function_modules(&self, _group: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn function_group(&self, function: &str) -> Result<Option<String>> {
        Ok(self.groups.get(&function.to_ascii_uppercase()).cloned())
    }

    fn implementations(&self, interface: &str) -> Result<Vec<String>> {
        let naming = |kind| {
            move |i: &str| {
                self.objects(kind, |text, _| {
                    fs::interfaces_of(text).iter().any(|x| x == i)
                })
            }
        };
        Ok(fs::implementers(
            interface,
            naming(ObjectKind::Clas),
            naming(ObjectKind::Intf),
        ))
    }

    fn subclasses(&self, class: &str) -> Result<Vec<String>> {
        Ok(self.classes(|text, name| {
            fs::superclass_of(text, name).is_some_and(|s| s.eq_ignore_ascii_case(class))
        }))
    }

    fn enhancements(&self, programs: &[String], function_modules: &[String]) -> Result<Vec<Hook>> {
        Ok(self
            .hooks
            .iter()
            .filter(|h| hook_matches(h, programs, function_modules))
            .cloned()
            .collect())
    }

    fn badi(&self, name: &str) -> Result<Option<Badi>> {
        Ok(self
            .badis
            .iter()
            .find(|b| !b.classic && b.name.eq_ignore_ascii_case(name))
            .cloned())
    }

    fn classic_badi(&self, interface: &str) -> Result<Option<Badi>> {
        Ok(self
            .badis
            .iter()
            .find(|b| {
                b.classic
                    && b.interface
                        .as_deref()
                        .is_some_and(|i| i.eq_ignore_ascii_case(interface))
            })
            .cloned())
    }

    fn exit_interface(&self, exit: &str) -> Result<Option<String>> {
        Ok(self
            .badis
            .iter()
            .find(|b| b.classic && b.name.eq_ignore_ascii_case(exit))
            .and_then(|b| b.interface.clone()))
    }

    fn describe(&self) -> String {
        "memory".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_from_a_function() {
        let p = FnProvider::new("host", |r| {
            Ok((r.name == "ZREPORT").then(|| format!("REPORT {}.", r.name.to_lowercase())))
        });
        let s = p.fetch(&SourceRef::program("zreport")).unwrap().unwrap();
        assert_eq!(s.text, "REPORT zreport.");
        assert_eq!(s.origin, "host:PROG:ZREPORT");
        assert!(p.fetch(&SourceRef::program("ZOTHER")).unwrap().is_none());
    }

    #[test]
    fn errors_of_the_host_by_status_and_code() {
        let e = |status, code| SourceError::from_host("fetch X", "m", status, code);
        assert!(e(Some(404), None).is_none());
        assert!(e(Some(410), Some("ECONNRESET")).is_none());
        assert!(matches!(e(Some(403), None), Some(SourceError::Auth { .. })));
        assert!(matches!(
            e(Some(503), None),
            Some(SourceError::Http { status: 503, .. })
        ));
        assert!(e(Some(503), None).unwrap().retryable());
        for code in [
            "ECONNRESET",
            "ETIMEDOUT",
            "UND_ERR_SOCKET",
            "TimeoutError",
            "network",
        ] {
            assert!(
                matches!(e(None, Some(code)), Some(SourceError::Network(_))),
                "{code}"
            );
        }
        let Some(SourceError::Io(io)) = e(None, Some("ENOENT")) else {
            panic!("ENOENT is a file error");
        };
        assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
        assert!(matches!(e(None, Some("io")), Some(SourceError::Io(_))));
        assert!(matches!(
            e(None, Some("ERR_X")),
            Some(SourceError::Other(_))
        ));
        assert!(matches!(e(None, None), Some(SourceError::Other(_))));
        assert_eq!(e(None, None).unwrap().to_string(), "fetch X: m");
    }

    #[test]
    fn source_ref_roundtrip() {
        for s in [
            "PROG:ZREPORT",
            "CLAS:ZCL_X",
            "CLAS:ZCL_X/implementations",
            "CLAS:/ABC/CL_X/testclasses",
            "CLAS:/ABC/CL_X",
            "INTF:/ABC/IF_X",
            "FUNC:Z_FM",
        ] {
            let r: SourceRef = s.parse().unwrap();
            assert_eq!(r.to_string(), s);
        }
        let r: SourceRef = "clas:zcl_x".parse().unwrap();
        assert_eq!(r, SourceRef::class("ZCL_X"));
        assert!("XYZ:A".parse::<SourceRef>().is_err());
        assert!("CLAS:ZCL_X/nope".parse::<SourceRef>().is_err());
    }
}
