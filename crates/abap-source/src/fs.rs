//! Source files on disk: abapGit layout (`zcl_x.clas.abap`,
//! `zcl_x.clas.locals_imp.abap`, `zgrp.fugr.z_fm.abap`, `#ns#name` for
//! namespaces), or plain `name.abap` files taken as programs; dictionary
//! types from `name.tabl.xml`, `name.dtel.xml`, `name.doma.xml` and
//! `name.ttyp.xml`, type
//! groups from `name.type.abap`, CDS data definitions from
//! `name.ddls.asddls`; BAdIs from enhancement spots and implementations
//! (`.enhs.xml`, `.enho.xml`) and classic ones (`.sxsd.xml`, `.sxci.xml`);
//! code of enhancement implementations from `.enho.<hash>.abap`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::badi::BadiIndex;
use crate::{
    hook_matches, Badi, ClassPart, Hook, ObjectKind, Result, Screen, Source, SourceProvider,
    SourceRef,
};

pub struct FsProvider {
    roots: Vec<PathBuf>,
    index: HashMap<SourceRef, PathBuf>,
    /// function group (upper case) -> function modules
    groups: HashMap<String, Vec<String>>,
    /// function group (upper case) -> its `.fugr.xml`
    group_files: HashMap<String, PathBuf>,
    /// abapGit files that may hold screens, `.prog.xml` and `.fugr.xml`
    /// with `DYNPROS`; the flow logic of one screen with its program and
    /// number, `<prog>.prog.screen_0100.abap`
    dynpro_files: Vec<PathBuf>,
    flow_logic_files: Vec<(String, String, PathBuf)>,
    /// program (upper case) -> screens, read on first use
    screens: OnceLock<HashMap<String, Vec<Screen>>>,
    /// interface -> global classes implementing it, and superclass ->
    /// global classes inheriting from it, upper case; read from the class
    /// sources on first use
    relations: OnceLock<Relations>,
    /// abapGit files of BAdI definitions and implementations with their
    /// object type, read on first use
    enhancements: Vec<(String, PathBuf)>,
    badis: OnceLock<BadiIndex>,
    /// code files of enhancement implementations with the implementation,
    /// read on first use
    hook_files: Vec<(String, PathBuf)>,
    /// views of the ABAP Dictionary, `name.view.xml`
    view_files: Vec<(String, PathBuf)>,
    hooks: OnceLock<Vec<Hook>>,
}

/// abapGit object types holding BAdIs.
const BADI_TYPES: [&str; 4] = ["enhs", "enho", "sxsd", "sxci"];

/// The entity a data definition defines: the name after `DEFINE` and its
/// kind words, upper case; line comments and annotations skipped.
fn cds_entity(text: &str) -> Option<String> {
    const KIND: [&str; 13] = [
        "ROOT",
        "VIEW",
        "ENTITY",
        "TABLE",
        "FUNCTION",
        "CUSTOM",
        "ABSTRACT",
        "HIERARCHY",
        "TRANSIENT",
        "WRITABLE",
        "EXTERNAL",
        "ASPECT",
        "TYPE",
    ];
    let code: Vec<&str> = text
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect();
    let code = code.join("\n");
    let mut words = code
        .split(|c: char| c.is_whitespace() || matches!(c, '{' | '(' | ';' | ':'))
        .filter(|w| !w.is_empty() && !w.starts_with('@'));
    words.find(|w| w.eq_ignore_ascii_case("define"))?;
    let name = words.find(|w| !KIND.iter().any(|k| w.eq_ignore_ascii_case(k)))?;
    Some(name.to_ascii_uppercase())
}

/// The SQL view of a DDIC-based CDS view, upper case: the value of
/// `@AbapCatalog.sqlViewName: 'X'`, also `@AbapCatalog: { sqlViewName: 'X' }`.
fn sql_view(text: &str) -> Option<String> {
    const NAME: &str = "sqlviewname";
    let code: Vec<&str> = text
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect();
    let code = code.join("\n");
    let lower = code.to_ascii_lowercase();
    lower.match_indices(NAME).find_map(|(at, _)| {
        let value = code[at + NAME.len()..].trim_start().strip_prefix(':')?;
        let name = value.trim_start().strip_prefix('\'')?.split('\'').next()?;
        (!name.is_empty()).then(|| name.to_ascii_uppercase())
    })
}

#[derive(Default)]
pub(crate) struct Relations {
    /// the classes whose definition names the interface
    pub implementers: HashMap<String, Vec<String>>,
    /// the interfaces that include the interface
    pub including: HashMap<String, Vec<String>>,
    pub subclasses: HashMap<String, Vec<String>>,
    /// CDS entities and the SQL views of DDIC-based views: to the data
    /// definition, upper case
    pub data_definitions: HashMap<String, String>,
    /// tables of the views of the ABAP Dictionary, upper case
    pub views: HashMap<String, Vec<String>>,
}

impl FsProvider {
    /// Indexes all `.abap` files and dictionary types below the given folders.
    pub fn new(roots: Vec<PathBuf>) -> Result<Self> {
        let mut p = FsProvider {
            roots: roots.clone(),
            index: HashMap::new(),
            groups: HashMap::new(),
            group_files: HashMap::new(),
            dynpro_files: Vec::new(),
            flow_logic_files: Vec::new(),
            screens: OnceLock::new(),
            relations: OnceLock::new(),
            enhancements: Vec::new(),
            badis: OnceLock::new(),
            hook_files: Vec::new(),
            view_files: Vec::new(),
            hooks: OnceLock::new(),
        };
        for root in &roots {
            p.scan(root)?;
        }
        Ok(p)
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// All indexed objects.
    pub fn references(&self) -> impl Iterator<Item = &SourceRef> {
        self.index.keys()
    }

    fn scan(&mut self, dir: &Path) -> Result<()> {
        if dir.is_file() {
            self.add_file(dir);
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let hidden = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.') || n == "node_modules" || n == "target");
            if path.is_dir() && !hidden {
                self.scan(&path)?;
            } else if path.extension().is_some_and(|e| {
                ["abap", "xml", "asddls"]
                    .iter()
                    .any(|x| e.eq_ignore_ascii_case(x))
            }) {
                self.add_file(&path);
            }
        }
        Ok(())
    }

    fn add_file(&mut self, path: &Path) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let lower = name.to_ascii_lowercase();
        if let Some(kind) = BADI_TYPES
            .iter()
            .find(|k| lower.ends_with(&format!(".{k}.xml")))
        {
            self.enhancements
                .push((kind.to_string(), path.to_path_buf()));
            return;
        }
        // name.enho.<hash>.abap: one position of an enhancement implementation
        if let [name, "enho", _, "abap"] = lower.split('.').collect::<Vec<_>>().as_slice() {
            self.hook_files.push((decode(name), path.to_path_buf()));
            return;
        }
        match lower.split('.').collect::<Vec<_>>().as_slice() {
            [group, "fugr", "xml"] => {
                self.group_files.insert(decode(group), path.to_path_buf());
                self.dynpro_files.push(path.to_path_buf());
                return;
            }
            [_, "prog", "xml"] => {
                self.dynpro_files.push(path.to_path_buf());
                return;
            }
            [view, "view", "xml"] => {
                self.view_files.push((decode(view), path.to_path_buf()));
                return;
            }
            [program, "prog", screen, "abap"] if screen.starts_with("screen_") => {
                self.flow_logic_files.push((
                    decode(program),
                    screen["screen_".len()..].to_string(),
                    path.to_path_buf(),
                ));
                return;
            }
            _ => {}
        }
        if let Some((reference, group)) = parse_file_name(name) {
            if let Some(group) = group {
                self.groups
                    .entry(group)
                    .or_default()
                    .push(reference.name.clone());
            }
            // a later root does not override an earlier one
            self.index
                .entry(reference)
                .or_insert_with(|| path.to_path_buf());
        }
    }
}

/// The code without comments, statements separated by '.'.
fn code_of(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with('*'))
        .map(|l| l.split('"').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The classes implementing an interface, sorted: those naming it and those
/// naming an interface that includes it, at any depth.
pub(crate) fn implementers(
    interface: &str,
    naming: impl Fn(&str) -> Vec<String>,
    including: impl Fn(&str) -> Vec<String>,
) -> Vec<String> {
    let mut interfaces = vec![interface.to_ascii_uppercase()];
    let mut classes = std::collections::BTreeSet::new();
    let mut at = 0;
    while let Some(i) = interfaces.get(at).cloned() {
        classes.extend(naming(&i));
        for outer in including(&i) {
            if !interfaces.contains(&outer) {
                interfaces.push(outer);
            }
        }
        at += 1;
    }
    classes.into_iter().collect()
}

/// The superclass in the definition of a class, upper case.
pub(crate) fn superclass_of(text: &str, class: &str) -> Option<String> {
    for statement in code_of(text).split('.') {
        let words: Vec<&str> = statement.split_whitespace().collect();
        let defines = words.len() > 2
            && words[0].eq_ignore_ascii_case("CLASS")
            && words[1].eq_ignore_ascii_case(class)
            && words[2].eq_ignore_ascii_case("DEFINITION");
        if !defines {
            continue;
        }
        let at = words.windows(2).position(|w| {
            w[0].eq_ignore_ascii_case("INHERITING") && w[1].eq_ignore_ascii_case("FROM")
        })?;
        return words.get(at + 2).map(|s| s.to_ascii_uppercase());
    }
    None
}

impl FsProvider {
    pub(crate) fn badis(&self) -> &BadiIndex {
        self.badis.get_or_init(|| {
            let mut index = BadiIndex::default();
            for (kind, path) in &self.enhancements {
                if let Ok(xml) = std::fs::read_to_string(path) {
                    index.add(kind, &xml);
                }
            }
            index
        })
    }

    /// The code files of enhancement implementations; abapGit writes the
    /// position into the first line, `"Name: \PR:ZREPORT\EX:ZPOINT\EI`.
    pub(crate) fn hooks(&self) -> &[Hook] {
        self.hooks.get_or_init(|| {
            let mut out = Vec::new();
            for (enhancement, path) in &self.hook_files {
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                let Some(position) = text
                    .lines()
                    .next()
                    .and_then(|l| l.trim().strip_prefix("\"Name:"))
                else {
                    continue;
                };
                let code: Vec<&str> = text
                    .lines()
                    .skip_while(|l| {
                        !l.trim_start()
                            .to_ascii_uppercase()
                            .starts_with("ENHANCEMENT ")
                    })
                    .collect();
                out.push(Hook {
                    enhancement: enhancement.clone(),
                    position: position.trim().to_string(),
                    code: code.join("\n"),
                    origin: path.display().to_string(),
                });
            }
            out
        })
    }

    /// The screens of all programs: from the `DYNPROS` of the XML files,
    /// with their flow logic there or in a file of its own.
    pub(crate) fn all_screens(&self) -> &HashMap<String, Vec<Screen>> {
        self.screens.get_or_init(|| {
            let mut index: HashMap<String, Vec<Screen>> = HashMap::new();
            for path in &self.dynpro_files {
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                for (program, screen) in dynpros(&text, &path.display().to_string()) {
                    index.entry(program).or_default().push(screen);
                }
            }
            for (program, number, path) in &self.flow_logic_files {
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                let screens = index.entry(program.clone()).or_default();
                let at = match screens.iter().position(|s| &s.number == number) {
                    Some(at) => at,
                    None => {
                        screens.push(Screen {
                            number: number.clone(),
                            flow_logic: String::new(),
                            origin: String::new(),
                        });
                        screens.len() - 1
                    }
                };
                screens[at].flow_logic = text;
                screens[at].origin = path.display().to_string();
            }
            for screens in index.values_mut() {
                screens.sort_by(|a, b| a.number.cmp(&b.number));
            }
            index
        })
    }

    pub(crate) fn relations(&self) -> &Relations {
        self.relations.get_or_init(|| {
            let mut index = Relations::default();
            for (view, path) in &self.view_files {
                let text = std::fs::read_to_string(path).unwrap_or_default();
                let mut tables: Vec<String> = Vec::new();
                for row in text.split("<DD26V>").skip(1) {
                    if let Some(t) = tag(row, "TABNAME").map(|t| t.to_ascii_uppercase()) {
                        if !tables.contains(&t) {
                            tables.push(t);
                        }
                    }
                }
                if !tables.is_empty() {
                    index.views.entry(view.clone()).or_insert(tables);
                }
            }
            for (r, path) in &self.index {
                if r.kind == ObjectKind::Ddls {
                    let text = std::fs::read_to_string(path).unwrap_or_default();
                    // the entity may have another name than its data
                    // definition, and a table the name of that
                    let entity = cds_entity(&text).unwrap_or_else(|| r.name.clone());
                    for name in std::iter::once(entity).chain(sql_view(&text)) {
                        index.data_definitions.insert(name, r.name.clone());
                    }
                    continue;
                }
                if !matches!(r.kind, ObjectKind::Clas | ObjectKind::Intf) || r.part.is_some() {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(path) else {
                    continue;
                };
                if r.kind == ObjectKind::Intf {
                    for i in interfaces_of(&text) {
                        index.including.entry(i).or_default().push(r.name.clone());
                    }
                    continue;
                }
                for i in interfaces_of(&text) {
                    index
                        .implementers
                        .entry(i)
                        .or_default()
                        .push(r.name.clone());
                }
                if let Some(s) = superclass_of(&text, &r.name) {
                    index.subclasses.entry(s).or_default().push(r.name.clone());
                }
            }
            for classes in index
                .implementers
                .values_mut()
                .chain(index.including.values_mut())
                .chain(index.subclasses.values_mut())
            {
                classes.sort();
            }
            index
        })
    }
}

/// The screens in the `DYNPROS` of an abapGit XML file with their program,
/// upper case; the flow logic from the lines of `FLOW_LOGIC`.
fn dynpros(xml: &str, origin: &str) -> Vec<(String, Screen)> {
    let Some(list) = xml
        .split("<DYNPROS>")
        .nth(1)
        .and_then(|l| l.split("</DYNPROS>").next())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list.split("<item>").skip(1) {
        let item = item.split("</item>").next().unwrap_or_default();
        let (Some(program), Some(number)) = (tag(item, "PROGRAM"), tag(item, "SCREEN")) else {
            continue;
        };
        // <RPY_DYFLOW/> is an empty line
        let lines: Vec<String> = item
            .split("<FLOW_LOGIC>")
            .nth(1)
            .and_then(|f| f.split("</FLOW_LOGIC>").next())
            .map(|f| {
                f.split("<RPY_DYFLOW")
                    .skip(1)
                    .map(|l| tag(l, "LINE").unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default();
        let flow_logic = if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n") + "\n"
        };
        out.push((
            program.trim().to_ascii_uppercase(),
            Screen {
                number: number.trim().to_string(),
                flow_logic,
                origin: origin.to_string(),
            },
        ));
    }
    out
}

/// The text of `<name>...</name>`, XML entities decoded and not trimmed,
/// as flow logic keeps its indentation; `None` if missing or blank.
fn tag(text: &str, name: &str) -> Option<String> {
    let start = text.find(&format!("<{name}>"))? + name.len() + 2;
    let end = start + text[start..].find(&format!("</{name}>"))?;
    let value = &text[start..end];
    (!value.trim().is_empty()).then(|| {
        value
            .replace("&apos;", "'")
            .replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    })
}

/// Interfaces named by the INTERFACES statements of a source, upper case.
pub(crate) fn interfaces_of(text: &str) -> Vec<String> {
    let code = code_of(text);
    let mut out = Vec::new();
    for statement in code.split('.') {
        let statement = statement.trim();
        let Some(rest) = statement
            .get(..10)
            .filter(|k| k.eq_ignore_ascii_case("INTERFACES"))
            .map(|_| &statement[10..])
        else {
            continue;
        };
        if !rest.starts_with(|c: char| c == ':' || c.is_whitespace()) {
            continue;
        }
        for part in rest.trim_start_matches([' ', ':']).split(',') {
            if let Some(name) = part.split_whitespace().next() {
                let name = name.trim_start_matches(':').to_ascii_uppercase();
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// abapGit encodes '/' of namespaces as '#'.
fn decode(name: &str) -> String {
    name.replace('#', "/").to_ascii_uppercase()
}

/// Strips a namespace prefix like /ABC/.
fn local_name(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix('/') {
        if let Some(p) = rest.find('/') {
            return &rest[p + 1..];
        }
    }
    name
}

/// The function group of its main program: `ZGRP` for `SAPLZGRP`, `/ABC/GRP`
/// for `/ABC/SAPLGRP`; none for other programs.
pub(crate) fn group_of_main_program(program: &str) -> Option<String> {
    let local = local_name(program);
    let group = local.strip_prefix("SAPL").filter(|g| !g.is_empty())?;
    let prefix = &program[..program.len() - local.len()];
    Some(format!("{prefix}{group}"))
}

/// The object of a file name, and for function modules their group.
fn parse_file_name(file: &str) -> Option<(SourceRef, Option<String>)> {
    let lower = file.to_ascii_lowercase();
    if let Some(name) = lower.strip_suffix(".ddls.asddls") {
        return Some((SourceRef::data_definition(&decode(name)), None));
    }
    if let Some(stem) = lower.strip_suffix(".xml") {
        return match stem.split('.').collect::<Vec<_>>().as_slice() {
            [name, "tabl"] => Some((SourceRef::table(&decode(name)), None)),
            [name, "dtel"] => Some((SourceRef::data_element(&decode(name)), None)),
            [name, "doma"] => Some((SourceRef::domain(&decode(name)), None)),
            [name, "ttyp"] => Some((SourceRef::table_type(&decode(name)), None)),
            _ => None,
        };
    }
    let stem = lower.strip_suffix(".abap")?;
    let parts: Vec<&str> = stem.split('.').collect();
    let r = match parts.as_slice() {
        [name] => SourceRef::program(&decode(name)),
        [name, "prog"] => SourceRef::program(&decode(name)),
        [name, "clas"] => SourceRef::class(&decode(name)),
        [name, "clas", part] => {
            let part = match *part {
                "locals_def" => ClassPart::Definitions,
                "locals_imp" => ClassPart::Implementations,
                "macros" => ClassPart::Macros,
                "testclasses" => ClassPart::TestClasses,
                _ => return None,
            };
            SourceRef::class(&decode(name)).with_part(part)
        }
        [name, "intf"] => SourceRef::interface(&decode(name)),
        [name, "type"] => SourceRef::type_group(&decode(name)),
        [group, "fugr", include] => {
            let group = decode(group);
            let include = decode(include);
            let local_group = local_name(&group);
            let local_include = local_name(&include);
            if local_include == format!("SAPL{local_group}") {
                SourceRef::function_group(&group)
            } else if local_include.starts_with(&format!("L{local_group}")) {
                SourceRef::program(&include)
            } else {
                return Some((SourceRef::function_module(&include), Some(group)));
            }
        }
        _ => return None,
    };
    Some((r, None))
}

impl SourceProvider for FsProvider {
    fn fetch(&self, reference: &SourceRef) -> Result<Option<Source>> {
        let mut path = self.index.get(reference);
        // the main program of a function group is also a program
        if path.is_none() && reference.kind == ObjectKind::Prog {
            if let Some(group) = group_of_main_program(&reference.name) {
                path = self.index.get(&SourceRef::function_group(&group));
            }
        }
        let Some(path) = path else {
            return Ok(None);
        };
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(Some(Source {
            reference: reference.clone(),
            text,
            origin: path.display().to_string(),
            cached: false,
        }))
    }

    fn function_modules(&self, group: &str) -> Result<Vec<String>> {
        let mut fms = self
            .groups
            .get(&group.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default();
        fms.sort();
        Ok(fms)
    }

    fn screens(&self, program: &str) -> Result<Vec<Screen>> {
        Ok(self
            .all_screens()
            .get(&program.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default())
    }

    fn function_group(&self, function: &str) -> Result<Option<String>> {
        let function = function.to_ascii_uppercase();
        Ok(self
            .groups
            .iter()
            .find(|(_, fms)| fms.contains(&function))
            .map(|(g, _)| g.clone()))
    }

    fn function_interface(&self, function: &str) -> Result<Option<String>> {
        let function = function.to_ascii_uppercase();
        let Some(group) = self
            .groups
            .iter()
            .find(|(_, fms)| fms.contains(&function))
            .map(|(g, _)| g)
        else {
            return Ok(None);
        };
        match self.group_files.get(group) {
            Some(path) => Ok(Some(
                String::from_utf8_lossy(&std::fs::read(path)?).into_owned(),
            )),
            None => Ok(None),
        }
    }

    fn implementations(&self, interface: &str) -> Result<Vec<String>> {
        let relations = self.relations();
        let of = |map: &HashMap<String, Vec<String>>, name: &str| {
            map.get(name).cloned().unwrap_or_default()
        };
        Ok(implementers(
            interface,
            |i| of(&relations.implementers, i),
            |i| of(&relations.including, i),
        ))
    }

    fn subclasses(&self, class: &str) -> Result<Vec<String>> {
        Ok(self
            .relations()
            .subclasses
            .get(&class.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default())
    }

    fn data_definition(&self, entity: &str) -> Result<Option<String>> {
        Ok(self
            .relations()
            .data_definitions
            .get(&entity.to_ascii_uppercase())
            .cloned())
    }

    fn data_definitions(&self, entities: &[String]) -> Result<Option<HashMap<String, String>>> {
        let known = &self.relations().data_definitions;
        Ok(Some(
            entities
                .iter()
                .map(|e| e.to_ascii_uppercase())
                .filter_map(|e| known.get(&e).map(|d| (e, d.clone())))
                .collect(),
        ))
    }

    /// From the `.view.xml` files.
    fn view_tables(&self, names: &[String]) -> Result<Option<HashMap<String, Vec<String>>>> {
        let views = &self.relations().views;
        Ok(Some(
            names
                .iter()
                .map(|n| n.to_ascii_uppercase())
                .filter_map(|n| views.get(&n).map(|t| (n, t.clone())))
                .collect(),
        ))
    }

    fn enhancements(&self, programs: &[String], function_modules: &[String]) -> Result<Vec<Hook>> {
        Ok(self
            .hooks()
            .iter()
            .filter(|h| hook_matches(h, programs, function_modules))
            .cloned()
            .collect())
    }

    fn badi(&self, name: &str) -> Result<Option<Badi>> {
        Ok(self.badis().by_name(name))
    }

    fn classic_badi(&self, interface: &str) -> Result<Option<Badi>> {
        Ok(self.badis().classic(interface))
    }

    fn exit_interface(&self, exit: &str) -> Result<Option<String>> {
        Ok(self
            .badis()
            .all()
            .find(|b| b.classic && b.name.eq_ignore_ascii_case(exit))
            .and_then(|b| b.interface.clone()))
    }

    fn describe(&self) -> String {
        self.roots
            .iter()
            .map(|r| r.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_of_data_definitions() {
        assert_eq!(
            cds_entity("@AbapCatalog.sqlViewName: 'CDSFRWKFLD'\n// define view x\ndefine view CdsFrwk_flight_details\n  as select from t"),
            Some("CDSFRWK_FLIGHT_DETAILS".into())
        );
        assert_eq!(
            cds_entity("define table function ZTF_X with parameters p : abap.char(1) returns { a : abap.char(1); }"),
            Some("ZTF_X".into())
        );
        assert_eq!(
            cds_entity("define root view entity /DMO/I_Travel as select from t { key a }"),
            Some("/DMO/I_TRAVEL".into())
        );
    }

    #[test]
    fn sql_views_of_data_definitions() {
        for (text, view) in [
            ("// @AbapCatalog.sqlViewName: 'ZOLD'\n@AbapCatalog.sqlViewName : 'ZiFlight'\ndefine view ZI_F", Some("ZIFLIGHT")),
            ("@AbapCatalog: { compiler.compareFilter: true,\n  sqlViewName: 'ZX' }\ndefine view ZI_F", Some("ZX")),
            ("define view entity ZI_F as select from t { SQLViewName, b }", None),
        ] {
            assert_eq!(sql_view(text).as_deref(), view, "{text}");
        }
    }

    #[test]
    fn abapgit_file_names() {
        let p = |f: &str| parse_file_name(f).map(|(r, g)| (r.to_string(), g));
        assert_eq!(p("zreport.prog.abap"), Some(("PROG:ZREPORT".into(), None)));
        assert_eq!(p("zcl_a.clas.abap"), Some(("CLAS:ZCL_A".into(), None)));
        assert_eq!(
            p("zcl_a.clas.locals_imp.abap"),
            Some(("CLAS:ZCL_A/implementations".into(), None))
        );
        assert_eq!(
            p("#abc#cl_x.clas.testclasses.abap"),
            Some(("CLAS:/ABC/CL_X/testclasses".into(), None))
        );
        assert_eq!(p("zif_a.intf.abap"), Some(("INTF:ZIF_A".into(), None)));
        assert_eq!(
            p("zgrp.fugr.saplzgrp.abap"),
            Some(("FUGR:ZGRP".into(), None))
        );
        assert_eq!(
            p("zgrp.fugr.lzgrptop.abap"),
            Some(("PROG:LZGRPTOP".into(), None))
        );
        assert_eq!(
            p("zgrp.fugr.z_do_it.abap"),
            Some(("FUNC:Z_DO_IT".into(), Some("ZGRP".into())))
        );
        assert_eq!(
            p("#abc#grp.fugr.#abc#lgrptop.abap"),
            Some(("PROG:/ABC/LGRPTOP".into(), None))
        );
        assert_eq!(p("ZPLAIN.abap"), Some(("PROG:ZPLAIN".into(), None)));
        assert_eq!(p("zs_x.tabl.xml"), Some(("TABL:ZS_X".into(), None)));
        assert_eq!(p("#abc#d.dtel.xml"), Some(("DTEL:/ABC/D".into(), None)));
        assert_eq!(p("ztt_x.ttyp.xml"), Some(("TTYP:ZTT_X".into(), None)));
        assert_eq!(p("zdom.doma.xml"), Some(("DOMA:ZDOM".into(), None)));
        assert_eq!(p("zzaoc.type.abap"), Some(("TYPE:ZZAOC".into(), None)));
        assert_eq!(p("zcl_a.clas.xml"), None);
        assert_eq!(p("zi_x.ddls.asddls"), Some(("DDLS:ZI_X".into(), None)));
        assert_eq!(p("zcl_a.clas.xml"), None);
    }

    #[test]
    fn corpus_folder() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/corpus/abapgit/src");
        if !root.exists() {
            return;
        }
        let p = FsProvider::new(vec![root]).unwrap();
        assert!(p.len() > 500);
        let s = p
            .fetch(&SourceRef::class("ZCL_ABAPGIT_APACK_MIGRATION"))
            .unwrap()
            .unwrap();
        assert!(s
            .text
            .to_ascii_uppercase()
            .contains("CLASS ZCL_ABAPGIT_APACK_MIGRATION"));
        let fms = p.function_modules("ZABAPGIT_PARALLEL").unwrap();
        assert!(fms.contains(&"Z_ABAPGIT_SERIALIZE_PACKAGE".to_string()));
        assert_eq!(
            p.function_group("z_abapgit_serialize_package")
                .unwrap()
                .as_deref(),
            Some("ZABAPGIT_PARALLEL")
        );
        let main = p
            .fetch(&SourceRef::program("SAPLZABAPGIT_PARALLEL"))
            .unwrap();
        assert!(main.is_some());
        let objects = p.implementations("zif_abapgit_object").unwrap();
        assert!(objects.len() > 50, "{objects:?}");
        assert!(objects.contains(&"ZCL_ABAPGIT_OBJECT_CLAS".to_string()));
    }

    #[test]
    fn implementers_through_including_interfaces() {
        let dir = std::env::temp_dir().join(format!("abap-fs-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in [
            ("zif_a.intf.abap", "INTERFACE zif_a PUBLIC.\nENDINTERFACE."),
            // including each other must end
            (
                "zif_b.intf.abap",
                "INTERFACE zif_b PUBLIC.\n  INTERFACES: zif_a, zif_c.\nENDINTERFACE.",
            ),
            (
                "zif_c.intf.abap",
                "INTERFACE zif_c PUBLIC.\n  INTERFACES zif_b.\nENDINTERFACE.",
            ),
            (
                "zcl_a.clas.abap",
                "CLASS zcl_a DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    INTERFACES zif_a.\nENDCLASS.",
            ),
            (
                "zcl_c.clas.abap",
                "CLASS zcl_c DEFINITION PUBLIC.\n  PUBLIC SECTION.\n    INTERFACES zif_c.\nENDCLASS.",
            ),
        ] {
            std::fs::write(dir.join(file), text).unwrap();
        }
        let p = FsProvider::new(vec![dir.clone()]).unwrap();
        assert_eq!(p.implementations("zif_a").unwrap(), ["ZCL_A", "ZCL_C"]);
        assert_eq!(p.implementations("ZIF_B").unwrap(), ["ZCL_C"]);
        assert!(p.implementations("ZIF_NONE").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enhancement_code_files() {
        let dir = std::env::temp_dir().join(format!("abap-fs-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("zenh_orders.enho.1a2b3c4d.abap"),
            "\"Name: \\PR:ZORDERS\\FO:SAVE\\SE:END\\EI\nENHANCEMENT 0 ZENH_ORDERS.\n  x = 1.\nENDENHANCEMENT.\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("zenh_orders.enho.5e6f7a8b.abap"),
            "\"Name: \\FU:Z_POST\\SE:BEGIN\\EI\nENHANCEMENT 0 ZENH_ORDERS.\nENDENHANCEMENT.\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("#abc#enh.enho.11111111.abap"),
            "\"Name: \\TY:/ABC/CL_X\\ME:RUN\\SE:BEGIN\\EI\nENHANCEMENT 0 /ABC/ENH.\nENDENHANCEMENT.\n",
        )
        .unwrap();
        let p = FsProvider::new(vec![dir.clone()]).unwrap();
        // the code files are no objects of their own
        assert!(p.is_empty());
        let hooks = p.enhancements(&["ZORDERS".into()], &[]).unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].enhancement, "ZENH_ORDERS");
        assert_eq!(hooks[0].position, r"\PR:ZORDERS\FO:SAVE\SE:END\EI");
        assert_eq!(
            hooks[0].code,
            "ENHANCEMENT 0 ZENH_ORDERS.\n  x = 1.\nENDENHANCEMENT."
        );
        let hooks = p.enhancements(&[], &["Z_POST".into()]).unwrap();
        assert_eq!(hooks.len(), 1);
        // a class by its class pool
        let pool = crate::class_pool("/ABC/CL_X");
        assert_eq!(pool, "/ABC/CL_X=====================CP");
        let hooks = p.enhancements(&[pool], &[]).unwrap();
        assert_eq!(hooks[0].enhancement, "/ABC/ENH");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interfaces_statements() {
        let src = "CLASS zcl_x DEFINITION PUBLIC.
  PUBLIC SECTION.
    INTERFACES zif_a.
    \"INTERFACES zif_comment.
*   INTERFACES zif_star.
    INTERFACES: zif_b, /abc/if_c ALL METHODS ABSTRACT.
    INTERFACES zif_d DATA VALUES x = 1.
ENDCLASS.";
        assert_eq!(interfaces_of(src), ["ZIF_A", "ZIF_B", "/ABC/IF_C", "ZIF_D"]);
    }

    #[test]
    fn superclass_of_the_definition() {
        let src = "\"! docs
CLASS zcl_x DEFINITION
  PUBLIC
  INHERITING FROM /abc/cl_base
  FINAL.
  PUBLIC SECTION.
ENDCLASS.
CLASS lcl_local DEFINITION INHERITING FROM zcl_other.
ENDCLASS.";
        assert_eq!(superclass_of(src, "ZCL_X").as_deref(), Some("/ABC/CL_BASE"));
        assert_eq!(
            superclass_of(src, "lcl_local").as_deref(),
            Some("ZCL_OTHER")
        );
        assert_eq!(
            superclass_of("CLASS zcl_y DEFINITION PUBLIC.", "zcl_y"),
            None
        );
    }
}
