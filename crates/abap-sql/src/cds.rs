//! CDS data definitions (DDL sources): what a view reads, its joins,
//! associations and parameters, and what each element is made of.
//!
//! Tolerant: what is not understood is skipped, the rest still comes out.
//! Covers DEFINE [ROOT] VIEW [ENTITY], projection views, table functions,
//! abstract and custom entities, hierarchies and EXTEND VIEW [ENTITY].

use abap_model as m;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Text,
    Number,
    Punct,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
    start: usize,
    end: usize,
}

impl Token {
    fn is(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    fn punct(&self, p: &str) -> bool {
        self.kind == Kind::Punct && self.text == p
    }
}

fn lex(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() || c == 0x0b {
            i += 1;
        } else if src[i..].starts_with('\u{a0}') {
            // a no-break space, pasted from elsewhere, is a blank for SAP
            i += '\u{a0}'.len_utf8();
        } else if (c == b'/' || c == b'-') && b.get(i + 1) == Some(&c) {
            // `//` and `--` comments
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else if c == b'\'' {
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'\'' {
                    // '' inside a literal
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(token(src, Kind::Text, start, i));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len()
                && (b[i].is_ascii_digit()
                    || b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
            {
                i += 1;
            }
            out.push(token(src, Kind::Number, start, i));
        } else if c.is_ascii_alphabetic()
            || c == b'_'
            || c == b'$'
            || c == b'#'
            || (c == b'/'
                && b.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric())
                && namespace(b, i))
        {
            let start = i;
            if c == b'/' {
                // /ABC/NAME
                i += 1;
                while i < b.len() && b[i] != b'/' {
                    i += 1;
                }
                i += 1;
            } else {
                i += 1;
            }
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(token(src, Kind::Word, start, i));
        } else {
            let two = src.get(i..i + 2).unwrap_or("");
            let len = if matches!(two, ".." | "<=" | ">=" | "<>" | "=>" | "!=") {
                2
            } else {
                // one character, whatever it is
                src[i..].chars().next().map_or(1, char::len_utf8)
            };
            out.push(token(src, Kind::Punct, i, i + len));
            i += len;
        }
    }
    out
}

/// A namespace like `/ABC/` starts here: letters up to the next '/'.
fn namespace(b: &[u8], i: usize) -> bool {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    b.get(j) == Some(&b'/') && j > i + 1
}

fn token(src: &str, kind: Kind, start: usize, end: usize) -> Token {
    Token {
        kind,
        text: src[start..end].to_string(),
        start,
        end,
    }
}

/// Words ending the clause of a view at the top level.
const CLAUSE_END: &[&str] = &[
    "inner",
    "left",
    "right",
    "cross",
    "join",
    "association",
    "composition",
    "where",
    "group",
    "having",
    "union",
    "except",
    "intersect",
    "redirected",
    "with",
    "on",
];

/// Words that may follow a data source or a target and are no alias.
const NO_ALIAS: &[&str] = &["as", "bind", "select", "child", "redefine", "from"];

/// Words a definition may start with, DEFINE being optional.
const START_WORDS: &[&str] = &[
    "define",
    "extend",
    "root",
    "view",
    "abstract",
    "custom",
    "table",
    "hierarchy",
    "transient",
    "writable",
    "external",
];

struct Parser {
    t: Vec<Token>,
}

impl Parser {
    fn text(&self, from: usize, to: usize) -> String {
        if from >= to || from >= self.t.len() {
            return String::new();
        }
        let mut out = String::new();
        let mut end = self.t[from].start;
        for t in &self.t[from..to.min(self.t.len())] {
            // blanks, line breaks and comments
            if t.start > end {
                out.push(' ');
            }
            out.push_str(&t.text);
            end = t.end;
        }
        out
    }

    fn is(&self, i: usize, word: &str) -> bool {
        self.t.get(i).is_some_and(|t| t.is(word))
    }

    fn punct(&self, i: usize, p: &str) -> bool {
        self.t.get(i).is_some_and(|t| t.punct(p))
    }

    /// The index after the bracket closing the one at `i`.
    fn close(&self, i: usize) -> usize {
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            let x = &self.t[j];
            if x.kind == Kind::Punct {
                match x.text.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => {
                        depth -= 1;
                        if depth == 0 {
                            return j + 1;
                        }
                    }
                    _ => {}
                }
            }
            j += 1;
        }
        self.t.len()
    }

    /// Skips an annotation at `i` (`@`), returning its name, its value as
    /// written and the index after it.
    fn annotation(&self, i: usize) -> (String, String, usize) {
        let mut j = i + 1;
        if self.punct(j, "<") {
            j += 1;
        }
        let mut name = String::new();
        while let Some(x) = self.t.get(j).filter(|x| x.kind == Kind::Word) {
            name.push_str(&x.text);
            j += 1;
            // without a dot the next word is no part of it: `@VDM.private
            // define view`, `@UI.hidden field`
            if !self.punct(j, ".") {
                break;
            }
            name.push('.');
            j += 1;
        }
        if !self.punct(j, ":") {
            return (name, String::new(), j);
        }
        j += 1;
        let from = j;
        if self.punct(j, "{") || self.punct(j, "[") {
            j = self.close(j);
        } else if j < self.t.len() {
            // the sign of a number is a token of its own
            j += if self.punct(j, "-") || self.punct(j, "+") {
                2
            } else {
                1
            };
            // #( 'ENUM' )
            if self.t[j - 1].text == "#" && self.punct(j, "(") {
                j = self.close(j);
            }
            // #ENUM.VALUE or a negative number
            while self.punct(j, ".") && self.t.get(j + 1).is_some_and(|x| x.kind == Kind::Word) {
                j += 2;
            }
        }
        (name, self.text(from, j), j)
    }

    /// The alias at `i`, with AS or, in DDIC-based views, without; and the
    /// index after it.
    fn alias(&self, i: usize) -> (Option<String>, usize) {
        let word = |i: usize| self.t.get(i).filter(|x| x.kind == Kind::Word);
        if self.is(i, "as") {
            if let Some(x) = word(i + 1) {
                return (Some(x.text.clone()), i + 2);
            }
        }
        match word(i) {
            Some(x) if !CLAUSE_END.iter().chain(NO_ALIAS).any(|w| x.is(w)) => {
                (Some(x.text.clone()), i + 1)
            }
            _ => (None, i),
        }
    }

    /// The end of a clause starting at `i`: the next top level word of
    /// `ends`, a brace, a closing parenthesis or a semicolon.
    fn clause_end(&self, i: usize, ends: &[&str]) -> usize {
        let mut j = i;
        while j < self.t.len() {
            let x = &self.t[j];
            if x.punct("(") || x.punct("[") {
                j = self.close(j);
                continue;
            }
            // in a list before FROM; its value may have braces
            if x.punct("@") {
                j = self.annotation(j).2;
                continue;
            }
            if [")", "{", "}", ";"].iter().any(|c| x.punct(c)) {
                return j;
            }
            if x.kind == Kind::Word && ends.iter().any(|e| x.is(e)) {
                return j;
            }
            j += 1;
        }
        j
    }
}

/// Parses a DDL source.
pub fn parse(src: &str) -> m::CdsDefinition {
    let mut d = definition(src);
    let need = abap_syntax::cds::release(src);
    d.release = Some(m::ReleaseNeed {
        release: need.release.name().to_string(),
        id: need.release.id().to_string(),
        construct: need.construct.to_string(),
    });
    d.error = abap_syntax::cds::syntax_error(src).map(|e| m::CdsError {
        message: e.message.to_string(),
        start: m::Position {
            row: e.start.row,
            col: e.start.col,
        },
        text: e.text,
    });
    d
}

fn definition(src: &str) -> m::CdsDefinition {
    let p = Parser { t: lex(src) };
    let mut d = m::CdsDefinition {
        schema_version: m::SCHEMA_VERSION,
        kind: String::new(),
        name: String::new(),
        sql_view: None,
        label: None,
        parameters: Vec::new(),
        sources: Vec::new(),
        associations: Vec::new(),
        elements: Vec::new(),
        where_text: None,
        group_by_text: None,
        having_text: None,
        branches: Vec::new(),
        implemented_by: None,
        release: None,
        error: None,
        span: span_of(src, 0, src.len()),
    };
    let mut i = 0;
    // annotations of the entity
    while i < p.t.len() && !START_WORDS.iter().any(|w| p.is(i, w)) {
        if p.punct(i, "@") {
            let (name, value, next) = p.annotation(i);
            let value = value.trim_matches('\'').to_string();
            if name.eq_ignore_ascii_case("AbapCatalog.sqlViewName") {
                d.sql_view = Some(value.to_ascii_uppercase());
            } else if name.eq_ignore_ascii_case("EndUserText.label") {
                d.label = Some(value);
            } else if name.eq_ignore_ascii_case("AbapCatalog") {
                let view = member(&value, "sqlViewName").map(|v| v.to_ascii_uppercase());
                d.sql_view = view.or(d.sql_view.take());
            } else if name.eq_ignore_ascii_case("EndUserText") {
                d.label = member(&value, "label").or(d.label.take());
            }
            i = next;
        } else {
            i += 1;
        }
    }
    let Some(start) = p.t.get(i) else {
        return d;
    };
    d.span = span_of(src, start.start, src.len());
    let extend = start.is("extend");
    if extend || start.is("define") {
        i += 1;
    }
    // the kind: the words up to the name
    const KIND_WORDS: &[&str] = &[
        "root",
        "view",
        "entity",
        "table",
        "function",
        "abstract",
        "custom",
        "hierarchy",
        "transient",
        "writable",
        "external",
        "projection",
    ];
    let mut kind = vec![if extend { "extend" } else { "" }.to_string()];
    while let Some(x) = p.t.get(i) {
        if x.kind == Kind::Word
            && KIND_WORDS.iter().any(|w| x.is(w))
            && p.t.get(i + 1).is_some_and(|n| n.kind == Kind::Word)
        {
            kind.push(x.text.to_ascii_lowercase());
            i += 1;
        } else {
            break;
        }
    }
    d.kind = kind
        .into_iter()
        .filter(|k| !k.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let Some(name) = p.t.get(i) else { return d };
    d.name = name.text.clone();
    i += 1;
    if extend {
        // EXTEND VIEW [ENTITY] name WITH associations { elements }, and the
        // elements for each select of a view with UNION
        let first = m::CdsBranch {
            sources: vec![m::CdsSource {
                name: d.name.to_ascii_uppercase(),
                alias: None,
                role: "extended".to_string(),
                on: None,
            }],
            ..select("")
        };
        selects(&p, i, first, &mut d);
        return d;
    }
    // names of the elements: VIEW name( a, b ) AS SELECT
    let mut names = Vec::new();
    if p.punct(i, "(") {
        let close = p.close(i);
        names = p.t[i..close]
            .iter()
            .filter(|x| x.kind == Kind::Word)
            .map(|x| x.text.clone())
            .collect();
        i = close;
    }
    // WITH PARAMETERS p : type, ...
    if p.is(i, "with") && p.is(i + 1, "parameters") {
        i += 2;
        loop {
            while p.punct(i, "@") {
                i = p.annotation(i).2;
            }
            let Some(n) = p.t.get(i).filter(|x| x.kind == Kind::Word) else {
                break;
            };
            if !p.punct(i + 1, ":") {
                break;
            }
            let end = (i + 2..p.t.len())
                .find(|j| {
                    p.punct(*j, ",") || p.is(*j, "as") || p.is(*j, "returns") || p.punct(*j, "{")
                })
                .unwrap_or(p.t.len());
            d.parameters.push(m::CdsParameter {
                name: n.text.clone(),
                typing: p.text(i + 2, end),
            });
            i = end;
            if p.punct(i, ",") {
                i += 1;
            } else {
                break;
            }
        }
    }
    // table function: RETURNS { fields } IMPLEMENTED BY METHOD cl=>m
    if p.is(i, "returns") {
        if let Some(open) = (i..p.t.len()).find(|j| p.punct(*j, "{")) {
            let close = p.close(open);
            d.elements = elements(&p, open + 1, close - 1, false, &mut d.associations);
            i = close;
        }
        if let Some(k) = (i..p.t.len()).find(|j| p.is(*j, "method")) {
            let end = (k + 1..p.t.len())
                .find(|j| p.punct(*j, ";"))
                .unwrap_or(p.t.len());
            d.implemented_by = Some(p.text(k + 1, end).replace(' ', ""));
        }
        return d;
    }
    // EXTERNAL ENTITY name EXTERNAL NAME x { fields }
    if d.kind.contains("external") {
        while i < p.t.len() && !p.punct(i, "{") {
            i += 1;
        }
    }
    // abstract, custom, table and external entities: { fields }
    if p.punct(i, "{") {
        let close = p.close(i);
        d.elements = elements(&p, i + 1, close - 1, false, &mut d.associations);
        return d;
    }
    // PROVIDER CONTRACT ... AS SELECT / AS PROJECTION ON / AS PARENT CHILD HIERARCHY
    while i < p.t.len() && !p.is(i, "as") {
        i += 1;
    }
    selects(&p, i, select(""), &mut d);
    for (e, name) in d.elements.iter_mut().zip(names) {
        e.name = name;
    }
    d
}

/// The text of a member of an annotation's object: `X` for `a` in
/// `{ a: 'X', b: 1 }`.
fn member(object: &str, name: &str) -> Option<String> {
    let t = lex(object);
    let at = (0..t.len()).find(|&i| {
        t[i].is(name)
            && t.get(i + 1).is_some_and(|x| x.punct(":"))
            && (i == 0 || t[i - 1].punct("{") || t[i - 1].punct(","))
    })?;
    let value = t.get(at + 2).filter(|x| x.kind == Kind::Text)?;
    Some(value.text.trim_matches('\'').to_string())
}

/// A select nothing is known of yet.
fn select(operator: &str) -> m::CdsBranch {
    m::CdsBranch {
        operator: operator.to_string(),
        depth: 0,
        sources: Vec::new(),
        elements: Vec::new(),
        where_text: None,
        group_by_text: None,
        having_text: None,
    }
}

/// The selects of a view from `i` on, with the clauses of a projection view
/// or a hierarchy: the first goes to the definition itself, those after
/// UNION, EXCEPT and INTERSECT to its branches.
fn selects(p: &Parser, mut i: usize, first: m::CdsBranch, d: &mut m::CdsDefinition) {
    const SET_OPERATORS: &[&str] = &["union", "except", "intersect"];
    const AFTER_WHERE: &[&str] = &["group", "having", "union", "except", "intersect", "with"];
    const AFTER_GROUP_BY: &[&str] = &["having", "union", "except", "intersect", "with"];
    let mut done: Vec<m::CdsBranch> = Vec::new();
    let mut s = first;
    // an extension of an abstract or custom entity has fields with types
    let of_select = !d.kind.contains("abstract") && !d.kind.contains("custom");
    // open parentheses, and those around the first select
    let mut open = 0i32;
    let mut outer = None;
    while i < p.t.len() {
        if p.is(i, "as") && p.is(i + 1, "projection") && p.is(i + 2, "on") {
            i = source(p, i + 3, "projection", &mut s.sources);
        } else if p.is(i, "select") {
            s.depth = (open - *outer.get_or_insert(open)).max(0) as u32;
            i += 1;
            if p.is(i, "distinct") {
                i += 1;
            }
            // SELECT a, b FROM source, without braces
            let from = p.clause_end(i, &["from"]);
            if from > i && p.is(from, "from") {
                s.elements = elements(p, i, from, true, &mut d.associations);
                i = from;
            }
            if p.is(i, "from") {
                i += 1;
                // joins in parentheses
                while p.punct(i, "(") {
                    open += 1;
                    i += 1;
                }
                i = source(p, i, "from", &mut s.sources);
            }
        } else if d.kind.contains("hierarchy")
            && p.is(i, "source")
            && p.t.get(i + 1).is_some_and(|x| x.kind == Kind::Word)
        {
            // hierarchy: SOURCE name CHILD TO PARENT ASSOCIATION _x
            i = source(p, i + 1, "from", &mut s.sources);
            if p.is(i, "child") && p.is(i + 3, "association") {
                i += 5;
            }
        } else if let Some((kind, mut at)) = join_at(p, i) {
            while p.punct(at, "(") {
                open += 1;
                at += 1;
            }
            i = source(p, at, &kind, &mut s.sources);
        } else if p.is(i, "on") {
            // of the last join without one: in `a JOIN ( b JOIN c ON x ) ON
            // y` the second belongs to b
            let end = p.clause_end(i + 1, CLAUSE_END);
            let waiting = s.sources.iter_mut().rev().find(|x| {
                x.on.is_none() && x.role.ends_with("join") && !x.role.starts_with("cross")
            });
            if let Some(join) = waiting {
                join.on = Some(p.text(i + 1, end));
            }
            i = end;
        } else if p.is(i, "redefine") {
            // REDEFINE ASSOCIATION source._x REDIRECTED TO y
            i += 2;
        } else if p.is(i, "association") || p.is(i, "composition") {
            i = association(p, i, None, &mut d.associations);
        } else if p.punct(i, "{") {
            let close = p.close(i);
            s.elements.extend(elements(
                p,
                i + 1,
                close - 1,
                of_select,
                &mut d.associations,
            ));
            i = close;
        } else if p.is(i, "where") {
            let end = p.clause_end(i + 1, AFTER_WHERE);
            // START WHERE of a hierarchy names its root nodes, it leaves
            // out no rows
            if !(i > 0 && p.is(i - 1, "start")) {
                s.where_text = Some(p.text(i + 1, end));
            }
            i = end;
        } else if p.is(i, "group") && p.is(i + 1, "by") {
            let end = p.clause_end(i + 2, AFTER_GROUP_BY);
            s.group_by_text = Some(p.text(i + 2, end));
            i = end;
        } else if p.is(i, "having") {
            let end = p.clause_end(i + 1, AFTER_GROUP_BY);
            s.having_text = Some(p.text(i + 1, end));
            i = end;
        } else if SET_OPERATORS.iter().any(|w| p.is(i, w)) {
            let all = p.is(i + 1, "all");
            let word = p.t[i].text.to_ascii_lowercase();
            i += 1 + usize::from(all);
            done.push(std::mem::replace(
                &mut s,
                select(&if all { word + " all" } else { word }),
            ));
        } else {
            open += i32::from(p.punct(i, "(")) - i32::from(p.punct(i, ")"));
            i += 1;
        }
    }
    done.push(s);
    for s in &mut done {
        resolve_fields(s, &d.associations);
    }
    let mut done = done.into_iter();
    let Some(first) = done.next() else { return };
    d.sources = first.sources;
    d.elements = first.elements;
    d.where_text = first.where_text;
    d.group_by_text = first.group_by_text;
    d.having_text = first.having_text;
    d.branches = done.collect();
    for s in d.branches.iter().flat_map(|b| &b.sources) {
        let mut s = s.clone();
        if s.role == "from" {
            s.role = "union".to_string();
        }
        d.sources.push(s);
    }
}

/// A join at `i`: its kind and where its data source starts.
fn join_at(p: &Parser, i: usize) -> Option<(String, usize)> {
    let mut words = Vec::new();
    let mut j = i;
    while j < p.t.len() && j < i + 8 {
        let x = &p.t[j];
        if x.is("join") {
            if words.is_empty() {
                words.push("inner".to_string());
            }
            // the cardinality of a join says nothing about where data comes from
            let kind: Vec<String> = words
                .into_iter()
                .filter(|w| matches!(w.as_str(), "inner" | "left" | "right" | "cross" | "outer"))
                .collect();
            return Some((format!("{} join", kind.join(" ")), j + 1));
        }
        let allowed = [
            "inner", "left", "right", "cross", "outer", "to", "one", "many", "exact",
        ];
        if x.kind != Kind::Word || !allowed.iter().any(|a| x.is(a)) {
            return None;
        }
        words.push(x.text.to_ascii_lowercase());
        j += 1;
    }
    None
}

/// A data source at `i`: name, parameters in parentheses, alias.
fn source(p: &Parser, i: usize, role: &str, sources: &mut Vec<m::CdsSource>) -> usize {
    let Some(name) = p.t.get(i).filter(|x| x.kind == Kind::Word) else {
        return i;
    };
    let mut j = i + 1;
    while p.punct(j, "(") || p.punct(j, "[") {
        j = p.close(j);
    }
    // a path as the source: `FROM I_Travel._Booking`, by the name it has
    let mut text = name.text.to_ascii_uppercase();
    while p.punct(j, ".") && p.t.get(j + 1).is_some_and(|x| x.kind == Kind::Word) {
        text = format!("{text}.{}", p.t[j + 1].text.to_ascii_uppercase());
        j += 2;
        while p.punct(j, "(") || p.punct(j, "[") {
            j = p.close(j);
        }
    }
    let (alias, j) = p.alias(j);
    sources.push(m::CdsSource {
        name: text,
        alias,
        role: role.to_string(),
        on: None,
    });
    j
}

/// ASSOCIATION [card] TO [PARENT] target AS _x ON cond, COMPOSITION [card]
/// OF target AS _x, and the newer ASSOCIATION OF EXACT ONE TO MANY target.
/// `name` is that of an element defined as an association.
fn association(
    p: &Parser,
    i: usize,
    name: Option<&str>,
    out: &mut Vec<m::CdsAssociation>,
) -> usize {
    let composition = p.is(i, "composition");
    let mut j = i + 1;
    let mut cardinality = None;
    if p.punct(j, "[") {
        let close = p.close(j);
        cardinality = Some(p.text(j, close).replace(' ', ""));
        j = close;
    }
    let mut kind = if composition {
        "composition"
    } else {
        "association"
    }
    .to_string();
    // the words up to the target: TO, OF, PARENT, EXACT ONE TO MANY ...
    let skip = ["to", "of", "exact", "one", "many", "redirected"];
    while let Some(x) = p.t.get(j) {
        if x.is("parent") {
            kind = "to parent".to_string();
            j += 1;
        } else if x.kind == Kind::Word && skip.iter().any(|s| x.is(s)) {
            j += 1;
        } else if x.punct("[") {
            // OF [0..1] TO [0..*]
            let close = p.close(j);
            cardinality = Some(p.text(j, close).replace(' ', ""));
            j = close;
        } else {
            break;
        }
    }
    let Some(target) = p.t.get(j).filter(|x| x.kind == Kind::Word) else {
        return j;
    };
    j += 1;
    let (alias, next) = p.alias(j);
    j = next;
    let name = name
        .map(str::to_string)
        .or(alias)
        .unwrap_or_else(|| target.text.clone());
    let mut on = None;
    if p.is(j, "on") {
        let end = p.clause_end(j + 1, CLAUSE_END);
        on = Some(p.text(j + 1, end));
        j = end;
    }
    out.push(m::CdsAssociation {
        name,
        target: target.text.to_ascii_uppercase(),
        cardinality,
        kind,
        on,
    });
    j
}

/// The elements between `from` and `to`, split at top level commas and
/// semicolons: those of a select, or the fields of an entity. Associations
/// defined as elements go to `associations`.
fn elements(
    p: &Parser,
    from: usize,
    to: usize,
    of_select: bool,
    associations: &mut Vec<m::CdsAssociation>,
) -> Vec<m::CdsElement> {
    let mut out = Vec::new();
    let mut start = from;
    let mut j = from;
    while j <= to {
        // fields of entities and table functions end with ';'
        let end_here = j == to || p.punct(j, ",") || p.punct(j, ";");
        if end_here {
            out.extend(element(p, start, j, of_select, associations));
            start = j + 1;
            j += 1;
            continue;
        }
        if p.punct(j, "(") || p.punct(j, "[") || p.punct(j, "{") {
            j = p.close(j);
            continue;
        }
        if p.punct(j, "@") {
            j = p.annotation(j).2;
            continue;
        }
        j += 1;
    }
    out
}

fn element(
    p: &Parser,
    from: usize,
    to: usize,
    of_select: bool,
    associations: &mut Vec<m::CdsAssociation>,
) -> Option<m::CdsElement> {
    let mut i = from;
    while i < to && p.punct(i, "@") {
        i = p.annotation(i).2;
    }
    let (mut key, mut is_virtual) = (false, false);
    while i + 1 < to && (p.is(i, "key") || p.is(i, "virtual")) {
        key |= p.is(i, "key");
        is_virtual |= p.is(i, "virtual");
        i += 1;
    }
    if i >= to {
        return None;
    }
    // trailing annotations `@<...`
    let mut end = to;
    if let Some(k) = (i..to).find(|k| p.punct(*k, "@")) {
        end = k;
    }
    // elements of an aspect, or of the extensions: no field of a source
    let include = p.is(i, "include") && p.t.get(i + 1).is_some_and(|x| x.kind == Kind::Word);
    if include && !p.is(i + 1, "as") || p.is(i, "$extension") {
        return Some(m::CdsElement {
            name: p.t[if include { i + 1 } else { i }].text.clone(),
            key,
            text: p.text(i, end),
            fields: Vec::new(),
            association: false,
        });
    }
    // `name : type`, `_x : redirected to y`, `field : localized`
    let mut expr_end = end;
    let mut association_element = false;
    let mut suffix = None;
    if let Some(colon) = suffix_colon(p, i, end) {
        expr_end = colon;
        let defines = p.is(colon + 1, "association") || p.is(colon + 1, "composition");
        association_element = defines || p.is(colon + 1, "redirected");
        let typed = is_virtual || !of_select;
        if association_element || typed {
            suffix = Some(p.text(colon + 1, end));
        }
        if defines {
            association(p, colon + 1, Some(&p.t[colon - 1].text), associations);
        }
    }
    // expression [AS alias]
    let mut alias = None;
    if expr_end >= i + 2
        && p.is(expr_end - 2, "as")
        && p.t[expr_end - 1].kind == Kind::Word
        && depth_at(p, i, expr_end - 2) == 0
    {
        alias = Some(p.t[expr_end - 1].text.clone());
        expr_end -= 2;
    }
    let text = p.text(i, expr_end);
    let paths = paths(p, i, expr_end);
    let name = alias.unwrap_or_else(|| {
        paths
            .last()
            .map(|x| x.rsplit('.').next().unwrap_or(x).to_string())
            .unwrap_or_else(|| text.clone())
    });
    Some(m::CdsElement {
        name,
        key,
        fields: if suffix.is_some() { Vec::new() } else { paths },
        text: suffix.unwrap_or(text),
        association: association_element,
    })
}

/// The colon after `field`, `source.field` or `expression AS alias` at `i`;
/// not the one of a parameter, like in `case :p when`.
fn suffix_colon(p: &Parser, i: usize, end: usize) -> Option<usize> {
    let word = |i: usize| p.t.get(i).is_some_and(|x| x.kind == Kind::Word);
    let mut j = i;
    while j < end {
        if p.punct(j, "(") || p.punct(j, "[") {
            j = p.close(j);
            continue;
        }
        if p.punct(j, ":") && j > i && word(j - 1) {
            let path = (i..j).all(|k| {
                if (k - i).is_multiple_of(2) {
                    word(k)
                } else {
                    p.punct(k, ".")
                }
            });
            let alias = j >= i + 2 && p.is(j - 2, "as");
            return (alias || path && !p.is(i, "case")).then_some(j);
        }
        j += 1;
    }
    None
}

/// Bracket depth of `at` counted from `from`.
fn depth_at(p: &Parser, from: usize, at: usize) -> i32 {
    let mut depth = 0;
    for x in &p.t[from..at] {
        if x.punct("(") || x.punct("[") {
            depth += 1;
        } else if x.punct(")") || x.punct("]") {
            depth -= 1;
        }
    }
    depth
}

/// Words of expressions that are no fields.
const EXPRESSION_WORDS: &[&str] = &[
    "case", "when", "then", "else", "end", "and", "or", "not", "is", "null", "initial", "between",
    "like", "escape", "distinct", "all", "true", "false", "as", "key",
];

/// The fields an expression reads, as written: `alias.field`, `field`,
/// `_assoc.field`, `$parameters.p`, also for `:p`.
fn paths(p: &Parser, from: usize, to: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    let word = |i: usize| p.t.get(i).is_some_and(|x| x.kind == Kind::Word);
    let keyword = |i: usize| EXPRESSION_WORDS.iter().any(|w| p.is(i, w));
    let mut j = from;
    while j < to {
        let x = &p.t[j];
        // CAST( x AS type ): the type is no field
        if x.is("as") {
            while j < to && !p.punct(j, ")") {
                j = if p.punct(j, "(") { p.close(j) } else { j + 1 };
            }
            continue;
        }
        if x.punct(":") {
            // `:p`, but in `name : value` the value
            let named = j > from && word(j - 1) && !keyword(j - 1);
            if !named && word(j + 1) {
                add(format!("$parameters.{}", p.t[j + 1].text));
                j += 1;
            }
            j += 1;
            continue;
        }
        // the name of an argument: `amount => x`, `( p_lang : x )`
        let argument = p.punct(j + 1, "=>")
            || p.punct(j + 1, ":") && j > from && (p.punct(j - 1, "(") || p.punct(j - 1, ","));
        if x.kind != Kind::Word || x.text.starts_with('#') || keyword(j) || argument {
            j += 1;
            continue;
        }
        let mut path = x.text.clone();
        let mut k = j + 1;
        loop {
            // a filter or parameters of a path: `_x[ ... ].field`,
            // `_x( p : 1 ).field`
            let mut next = k;
            while p.punct(next, "[") || p.punct(next, "(") {
                next = p.close(next);
            }
            if !p.punct(next, ".") || !word(next + 1) {
                // a filter without a field after it: an association
                if p.punct(k, "[") {
                    k = p.close(k);
                }
                break;
            }
            path.push('.');
            path.push_str(&p.t[next + 1].text);
            k = next + 2;
        }
        // a function, a typed literal like abap.int4'1', an enumerated
        // constant
        let function = p.punct(k, "(");
        let literal = p.t.get(k).is_some_and(|n| n.kind == Kind::Text);
        if !function && !literal && !path.contains('#') {
            add(path);
        }
        j = k;
    }
    out
}

/// Fields as `SOURCE.FIELD`: aliases resolved, unqualified fields given the
/// only source of the select.
fn resolve_fields(s: &mut m::CdsBranch, associations: &[m::CdsAssociation]) {
    // the fields of an extension are those of the sources of the view
    // extended, which are not known here
    let sources: Vec<&m::CdsSource> = s.sources.iter().filter(|s| s.role != "extended").collect();
    let lookup = |first: &str| -> Option<String> {
        let by_alias = sources.iter().find(|s| {
            s.alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(first))
        });
        by_alias
            .or_else(|| sources.iter().find(|s| s.name.eq_ignore_ascii_case(first)))
            .map(|s| s.name.clone())
    };
    let single = (sources.len() == 1).then(|| sources[0].name.clone());
    for e in &mut s.elements {
        let mut fields = Vec::new();
        for path in &e.fields {
            let upper = path.to_ascii_uppercase();
            let resolved = match upper.split_once('.') {
                Some((first, rest)) => match lookup(first) {
                    Some(s) => format!("{s}.{rest}"),
                    None => upper.clone(),
                },
                None if associations
                    .iter()
                    .any(|a| a.name.eq_ignore_ascii_case(&upper)) =>
                {
                    e.association = true;
                    upper.clone()
                }
                None => match &single {
                    Some(s) => format!("{s}.{upper}"),
                    None => upper.clone(),
                },
            };
            if !fields.contains(&resolved) {
                fields.push(resolved);
            }
        }
        e.fields = fields;
    }
}

/// A path of a CDS view, upper case: the data source it names first, if
/// any, and the parts after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    pub source: Option<String>,
    pub parts: Vec<String>,
}

/// Splits a path like `alias._text.name` of a select with these sources.
fn split_path(sources: &[m::CdsSource], path: &str) -> Path {
    let upper = path.to_ascii_uppercase();
    let upper = upper.strip_prefix("$PROJECTION.").unwrap_or(&upper);
    let parts = |rest: &str| rest.split('.').map(str::to_string).collect();
    for s in sources {
        let alias = s.alias.as_ref().map(|a| a.to_ascii_uppercase());
        for name in alias.iter().chain([&s.name]) {
            let rest = upper.strip_prefix(name.as_str());
            if let Some(rest) = rest.and_then(|r| r.strip_prefix('.')) {
                return Path {
                    source: Some(s.name.clone()),
                    parts: parts(rest),
                };
            }
        }
    }
    Path {
        source: None,
        parts: parts(upper),
    }
}

/// Where the single field of an element comes from, like the association
/// `_text` exposed by `alias._text as _mytext`.
pub fn element_path(d: &m::CdsDefinition, e: &m::CdsElement) -> Option<Path> {
    let [field] = e.fields.as_slice() else {
        return None;
    };
    Some(split_path(&d.sources, field))
}

/// The associations the elements and conditions of a view read fields
/// through, `_text` of `_text.name`, and those its data sources are paths
/// of; not those it only exposes.
pub fn association_paths(d: &m::CdsDefinition) -> Vec<Path> {
    let own = d.sources.len() - d.branches.iter().map(|b| b.sources.len()).sum::<usize>();
    let mut out: Vec<Path> = Vec::new();
    let mut add = |mut path: Path, field: bool| {
        if field {
            path.parts.pop();
        }
        let named = path.parts.first().is_some_and(|p| !p.starts_with('$'));
        if named && !out.contains(&path) {
            out.push(path);
        }
    };
    let first = (
        &d.sources[..own],
        &d.elements,
        [&d.where_text, &d.group_by_text, &d.having_text],
    );
    let others = d.branches.iter().map(|b| {
        (
            &b.sources[..],
            &b.elements,
            [&b.where_text, &b.group_by_text, &b.having_text],
        )
    });
    for (sources, elements, texts) in std::iter::once(first).chain(others) {
        for s in sources {
            // FROM entity._association
            if let Some((entity, rest)) = s.name.split_once('.') {
                let path = Path {
                    source: Some(entity.to_string()),
                    parts: rest.split('.').map(str::to_string).collect(),
                };
                add(path, false);
            }
        }
        for f in elements
            .iter()
            .filter(|e| !e.association)
            .flat_map(|e| &e.fields)
        {
            add(split_path(sources, f), true);
        }
        let ons = sources.iter().map(|s| &s.on);
        for text in texts.into_iter().chain(ons).flatten() {
            let p = Parser { t: lex(text) };
            for path in paths(&p, 0, p.t.len()) {
                add(split_path(sources, &path), true);
            }
        }
    }
    out
}

fn span_of(src: &str, start: usize, end: usize) -> m::Span {
    let pos = |at: usize| {
        let before = &src[..at.min(src.len())];
        let row = before.matches('\n').count() as u32 + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) as u32 + 1;
        m::Position { row, col }
    };
    let end = src[..end].trim_end().len();
    m::Span {
        start: pos(start),
        end: pos(end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_with_association() {
        let d = parse(
            "@EndUserText.label: 'Country/Region'
@Analytics: { dataCategory: #DIMENSION, dataExtraction.enabled: true }
@AbapCatalog.sqlViewName: 'IFICOUNTRY'
@ObjectModel.supportedCapabilities: [#SQL_DATA_SOURCE,
                                     #CDS_MODELING_DATA_SOURCE]
define view I_Country
  as select from t005
  association [0..*] to I_CountryText as _Text on $projection.Country = _Text.Country
{
      @Search.defaultSearchElement: true
      @ObjectModel.text.association: '_Text'
  key land1  as Country,
      intca3 as CountryThreeLetterISOCode, // comment
      cast( xegld as abap.char(1) ) as IsEuropeanUnionMember,
      _Text
}",
        );
        assert_eq!(d.kind, "view");
        assert_eq!(d.name, "I_Country");
        assert_eq!(d.sql_view.as_deref(), Some("IFICOUNTRY"));
        assert_eq!(d.label.as_deref(), Some("Country/Region"));
        assert_eq!(d.sources.len(), 1);
        assert_eq!(
            (d.sources[0].name.as_str(), d.sources[0].role.as_str()),
            ("T005", "from")
        );
        let a = &d.associations[0];
        assert_eq!(
            (
                a.name.as_str(),
                a.target.as_str(),
                a.cardinality.as_deref(),
                a.kind.as_str()
            ),
            ("_Text", "I_COUNTRYTEXT", Some("[0..*]"), "association")
        );
        assert_eq!(a.on.as_deref(), Some("$projection.Country = _Text.Country"));
        let e: Vec<(&str, bool, Vec<&str>, bool)> = d
            .elements
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.key,
                    e.fields.iter().map(String::as_str).collect(),
                    e.association,
                )
            })
            .collect();
        assert_eq!(
            e,
            [
                ("Country", true, vec!["T005.LAND1"], false),
                (
                    "CountryThreeLetterISOCode",
                    false,
                    vec!["T005.INTCA3"],
                    false
                ),
                ("IsEuropeanUnionMember", false, vec!["T005.XEGLD"], false),
                ("_Text", false, vec!["_TEXT"], true),
            ]
        );
    }

    #[test]
    fn joins_parameters_where_union() {
        let d = parse(
            "define view entity zdemo_joins
  with parameters p_carrid : s_carr_id, @Consumption.hidden: true p_date : abap.dats
  as select from zdemo_abap_carr as _carr
    inner join zdemo_abap_flsch as _fl on _carr.carrid = _fl.carrid
    left outer to one join zdemo_abap_fli as _f on _f.connid = _fl.connid
  association [1] to zdemo_abap_carr as _c on _c.carrid = _carr.carrid
{
  key _carr.carrid,
      _fl.connid as Connection,
      concat( _carr.carrname, _fl.cityfrom ) as Text,
      case when _f.price > 100 then 'X' else '' end as Expensive,
      $parameters.p_date as KeyDate,
      _c.carrname as Name
}
where _carr.carrid = $parameters.p_carrid
union all select from zother as o { o.carrid, o.connid, o.x, o.y, o.z, o.n }",
        );
        assert_eq!(d.kind, "view entity");
        let params: Vec<(&str, &str)> = d
            .parameters
            .iter()
            .map(|x| (x.name.as_str(), x.typing.as_str()))
            .collect();
        assert_eq!(params, [("p_carrid", "s_carr_id"), ("p_date", "abap.dats")]);
        let sources: Vec<(&str, &str)> = d
            .sources
            .iter()
            .map(|s| (s.name.as_str(), s.role.as_str()))
            .collect();
        assert_eq!(
            sources,
            [
                ("ZDEMO_ABAP_CARR", "from"),
                ("ZDEMO_ABAP_FLSCH", "inner join"),
                ("ZDEMO_ABAP_FLI", "left outer join"),
                ("ZOTHER", "union"),
            ]
        );
        assert_eq!(
            d.sources[1].on.as_deref(),
            Some("_carr.carrid = _fl.carrid")
        );
        assert_eq!(
            d.where_text.as_deref(),
            Some("_carr.carrid = $parameters.p_carrid")
        );
        let fields: Vec<(&str, Vec<&str>)> = d
            .elements
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.fields.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                ("carrid", vec!["ZDEMO_ABAP_CARR.CARRID"]),
                ("Connection", vec!["ZDEMO_ABAP_FLSCH.CONNID"]),
                (
                    "Text",
                    vec!["ZDEMO_ABAP_CARR.CARRNAME", "ZDEMO_ABAP_FLSCH.CITYFROM"]
                ),
                ("Expensive", vec!["ZDEMO_ABAP_FLI.PRICE"]),
                ("KeyDate", vec!["$PARAMETERS.P_DATE"]),
                ("Name", vec!["_C.CARRNAME"]),
            ]
        );
        assert!(d.elements[0].key);
    }

    #[test]
    fn projections_table_functions_entities() {
        let d = parse(
            "define root view entity ZC_Travel provider contract transactional_query
  as projection on ZI_Travel as Travel
{
  key TravelId,
      _Booking : redirected to composition child ZC_Booking
}",
        );
        assert_eq!(d.kind, "root view entity");
        assert_eq!(
            (d.sources[0].name.as_str(), d.sources[0].role.as_str()),
            ("ZI_TRAVEL", "projection")
        );
        assert_eq!(d.elements[0].fields, ["ZI_TRAVEL.TRAVELID"]);
        assert!(d.elements[1].association);

        let d = parse(
            "@EndUserText.label: 'Function'
define table function zdemo_tf
  with parameters @Environment.systemField: #CLIENT p_clnt : abap.clnt
  returns {
    client : abap.clnt;
    carrid : s_carr_id;
  }
  implemented by method zcl_demo_amdp=>get_rows;",
        );
        assert_eq!(d.kind, "table function");
        assert_eq!(d.implemented_by.as_deref(), Some("zcl_demo_amdp=>get_rows"));
        assert_eq!(d.parameters[0].name, "p_clnt");

        let d = parse("define abstract entity zabs { col1: abap.char(25); col2 : abap.int4; }");
        assert_eq!(d.kind, "abstract entity");
        let fields: Vec<(&str, &str)> = d
            .elements
            .iter()
            .map(|e| (e.name.as_str(), e.text.as_str()))
            .collect();
        assert_eq!(fields, [("col1", "abap.char(25)"), ("col2", "abap.int4")]);

        let d = parse(
            "extend view entity zdemo_base with {
  _carr.carrname as CarrierName
}",
        );
        assert_eq!(d.kind, "extend view entity");
        assert_eq!(d.name, "zdemo_base");
        assert_eq!(d.elements[0].name, "CarrierName");

        let d = parse(
            "define view entity zc { key a.x as X }
  -- comment
  /* block */",
        );
        assert_eq!(d.kind, "view entity");
    }

    #[test]
    fn composition_and_parent() {
        let d = parse(
            "define root view entity ZI_Travel as select from ztravel
  composition [0..*] of ZI_Booking as _Booking
  association to parent ZI_Agency as _Agency on $projection.AgencyId = _Agency.AgencyId
{ key travel_id as TravelId, agency_id as AgencyId, _Booking, _Agency }",
        );
        let a: Vec<(&str, &str, &str)> = d
            .associations
            .iter()
            .map(|a| (a.name.as_str(), a.target.as_str(), a.kind.as_str()))
            .collect();
        assert_eq!(
            a,
            [
                ("_Booking", "ZI_BOOKING", "composition"),
                ("_Agency", "ZI_AGENCY", "to parent")
            ]
        );
        assert!(d.elements[2].association && d.elements[3].association);
    }

    fn elements_of(elements: &[m::CdsElement]) -> Vec<(&str, Vec<&str>)> {
        elements
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.fields.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn every_select_of_a_union_has_its_own_clauses() {
        let d = parse(
            "define view entity zall as select from zopen as o
{ key o.id, o.amount as Amount, 'O' as Kind }
where o.state = 'A'
union all select from zdone as d
  left outer join zitem as i on i.id = d.id
{ key d.id, sum( i.value ) as Amount, 'D' as Kind }
where d.state = 'B' group by d.id having sum( i.value ) > 0
except select distinct from zgone { key id, amount as Amount, kind as Kind }",
        );
        assert_eq!(d.error, None);
        assert_eq!(d.where_text.as_deref(), Some("o.state = 'A'"));
        assert_eq!((&d.group_by_text, &d.having_text), (&None, &None));
        assert_eq!(
            elements_of(&d.elements)[1],
            ("Amount", vec!["ZOPEN.AMOUNT"])
        );
        let [all, except] = &d.branches[..] else {
            panic!("{:?}", d.branches)
        };
        assert_eq!((all.operator.as_str(), all.depth), ("union all", 0));
        assert_eq!(all.where_text.as_deref(), Some("d.state = 'B'"));
        assert_eq!(all.group_by_text.as_deref(), Some("d.id"));
        assert_eq!(all.having_text.as_deref(), Some("sum( i.value ) > 0"));
        assert_eq!(
            elements_of(&all.elements),
            [
                ("id", vec!["ZDONE.ID"]),
                ("Amount", vec!["ZITEM.VALUE"]),
                ("Kind", vec![])
            ]
        );
        assert_eq!(all.sources[1].on.as_deref(), Some("i.id = d.id"));
        assert_eq!(except.operator, "except");
        assert_eq!(
            elements_of(&except.elements)[1],
            ("Amount", vec!["ZGONE.AMOUNT"])
        );
        // the definition names the sources of all selects
        let sources: Vec<(&str, &str)> = d
            .sources
            .iter()
            .map(|s| (s.name.as_str(), s.role.as_str()))
            .collect();
        assert_eq!(
            sources,
            [
                ("ZOPEN", "from"),
                ("ZDONE", "union"),
                ("ZITEM", "left outer join"),
                ("ZGONE", "union")
            ]
        );
    }

    #[test]
    fn selects_in_parentheses() {
        let depths = |src: &str| -> Vec<(String, u32)> {
            let d = parse(src);
            assert_eq!(d.error, None, "{src}");
            d.branches
                .iter()
                .map(|b| (b.operator.clone(), b.depth))
                .collect()
        };
        let op = |o: &str, n| (o.to_string(), n);
        // a - ( b - c ) is not a - b - c
        assert_eq!(
            depths(
                "define view entity z as select from a { x } where x = 1
except ( select from b { x } where x = 2 except select from c { x } where x = 3 )"
            ),
            [op("except", 1), op("except", 1)]
        );
        assert_eq!(
            depths(
                "define view entity z as ( select from a { x } union select from b { x } )
except select from c { x }"
            ),
            [op("union", 0), op("except", 0)]
        );
        let d = parse(
            "define view entity z as select from a { x }
union ( select from b { x } where x = 2 )",
        );
        assert_eq!(d.branches[0].where_text.as_deref(), Some("x = 2"));
    }

    #[test]
    fn annotations_without_a_value() {
        let d = parse(
            "@AbapCatalog.sqlViewName: 'ZV'
@VDM.private
define view zv as select from ztab
{
  @UI.hidden
  key id,
  @Semantics.amount
  @DefaultAggregation: #SUM
  value,
  @Offset: -1 other
}",
        );
        assert_eq!(
            (d.kind.as_str(), d.name.as_str(), d.sql_view.as_deref()),
            ("view", "zv", Some("ZV"))
        );
        assert_eq!(
            elements_of(&d.elements),
            [
                ("id", vec!["ZTAB.ID"]),
                ("value", vec!["ZTAB.VALUE"]),
                ("other", vec!["ZTAB.OTHER"])
            ]
        );
        assert!(d.elements[0].key);
    }

    #[test]
    fn definitions_without_define() {
        for (src, kind) in [
            ("view zv as select from t { a }", "view"),
            (
                "@X: 'define' root view entity zv as select from t { a }",
                "root view entity",
            ),
            (
                "define writable view entity zv as select from t { a }",
                "writable view entity",
            ),
            ("abstract entity zv { a : abap.int4; }", "abstract entity"),
            (
                "define external entity zv external name X { a : abap.int4 external name Y; }",
                "external entity",
            ),
            // no-break spaces
            ("define\u{a0}view zv as select\u{a0}from t { a }", "view"),
        ] {
            let d = parse(src);
            assert_eq!((d.kind.as_str(), d.name.as_str()), (kind, "zv"), "{src}");
            assert_eq!(d.elements.len(), 1, "{src}");
        }
    }

    #[test]
    fn joins_in_parentheses_and_aliases_without_as() {
        let d = parse(
            "define view zv as select from a x
inner join ( b y inner join c on y.k = c.k ) on x.k = y.k
{ x.f, y.g, c.h }",
        );
        assert_eq!(d.error, None);
        let sources: Vec<(&str, Option<&str>, Option<&str>)> = d
            .sources
            .iter()
            .map(|s| (s.name.as_str(), s.alias.as_deref(), s.on.as_deref()))
            .collect();
        assert_eq!(
            sources,
            [
                ("A", Some("x"), None),
                ("B", Some("y"), Some("x.k = y.k")),
                ("C", None, Some("y.k = c.k"))
            ]
        );
        assert_eq!(
            elements_of(&d.elements),
            [("f", vec!["A.F"]), ("g", vec!["B.G"]), ("h", vec!["C.H"])]
        );
        // in a view entity the alias needs AS
        let e = parse("define view entity zv as select from ( a x cross join b as y ) { x.f }");
        assert_eq!(e.error.unwrap().text, "x");
        let e = parse("define view entity zv as select from ( a as x cross join b as y ) { x.f }");
        assert_eq!(e.error, None);
    }

    #[test]
    fn what_is_no_field_of_an_expression() {
        let d = parse(
            "define view zv with parameters p_lang : abap.lang, p_unit : abap.unit
as select from ztab association [0..1] to ztext as _t on _t.id = ztab.id
{
  :p_lang as Lang,
  case :p_lang when 'E' then a else b end as Text,
  unit_conversion( quantity => qty, source_unit => unit, target_unit => :p_unit ) as Conv,
  _t( p_l : :p_lang )[ 1: spras = 'E' ].name as Name,
  cast( c as abap.dec( 5, 2 ) preserving type ) as Number,
  count( * ) as Lines,
  sum( 1 ) as Ones
}",
        );
        assert_eq!(d.error, None);
        assert_eq!(
            elements_of(&d.elements),
            [
                ("Lang", vec!["$PARAMETERS.P_LANG"]),
                ("Text", vec!["$PARAMETERS.P_LANG", "ZTAB.A", "ZTAB.B"]),
                ("Conv", vec!["ZTAB.QTY", "ZTAB.UNIT", "$PARAMETERS.P_UNIT"]),
                ("Name", vec!["_T.NAME"]),
                ("Number", vec!["ZTAB.C"]),
                ("Lines", vec![]),
                ("Ones", vec![])
            ]
        );
    }

    #[test]
    fn redirected_localized_and_defined_associations() {
        let d = parse(
            "extend view entity ZC_Agency with
{
  Agency._Review : redirected to composition child ZC_Review,
  Agency.Phone as AgencyPhone
}",
        );
        assert_eq!(d.sources[0].role, "extended");
        assert_eq!(
            elements_of(&d.elements),
            [("_Review", vec![]), ("AgencyPhone", vec!["AGENCY.PHONE"])]
        );
        assert!(d.elements[0].association);
        assert_eq!(
            d.elements[0].text,
            "redirected to composition child ZC_Review"
        );

        let d = parse(
            "define view entity zc as projection on zi
{ key Id, cast( _Text.Name as zname ) as Name : localized, virtual Extra : abap.char(1) }",
        );
        assert_eq!(
            elements_of(&d.elements),
            [
                ("Id", vec!["ZI.ID"]),
                ("Name", vec!["_TEXT.NAME"]),
                ("Extra", vec![])
            ]
        );
        assert_eq!(d.elements[2].text, "abap.char(1)");

        let d = parse(
            "define custom entity zcust { key id : abap.int4;
  _Item : composition [0..*] of ZItem; }",
        );
        assert!(d.elements[1].association);
        let a = &d.associations[0];
        assert_eq!(
            (a.name.as_str(), a.target.as_str(), a.cardinality.as_deref()),
            ("_Item", "ZITEM", Some("[0..*]"))
        );
    }

    #[test]
    fn extension_of_a_view_with_union() {
        let d =
            parse("extend view zu with zu_ext { c as c3 } union { f as c3 } union all { k as c3 }");
        // the sources are those of the view extended, not known here
        assert_eq!(elements_of(&d.elements), [("c3", vec!["C"])]);
        let operators: Vec<&str> = d.branches.iter().map(|b| b.operator.as_str()).collect();
        assert_eq!(operators, ["union", "union all"]);
        assert_eq!(elements_of(&d.branches[0].elements), [("c3", vec!["F"])]);
        assert_eq!(elements_of(&d.branches[1].elements), [("c3", vec!["K"])]);
    }

    #[test]
    fn names_after_the_view_and_a_select_list_before_from() {
        let d = parse("define view zv( x, y ) as select from t { a, b }");
        assert_eq!(
            elements_of(&d.elements),
            [("x", vec!["T.A"]), ("y", vec!["T.B"])]
        );
        let d = parse(
            "define view zv as select distinct a, @X.y: { z: 1 } t.b as c from t where a = 1",
        );
        assert_eq!(
            elements_of(&d.elements),
            [("a", vec!["T.A"]), ("c", vec!["T.B"])]
        );
        assert_eq!(d.where_text.as_deref(), Some("a = 1"));
    }

    #[test]
    fn annotations_as_objects() {
        let d = parse(
            "@AbapCatalog: { compiler.compareFilter: true, sqlViewName: 'ziv' }
@EndUserText: { quickInfo: 'q', label: 'My view' }
define view zv as select from t { a }",
        );
        assert_eq!(d.sql_view.as_deref(), Some("ZIV"));
        assert_eq!(d.label.as_deref(), Some("My view"));
    }

    #[test]
    fn comments_in_conditions() {
        let d = parse(
            "define view zv as select from t { a }
where ( a = 1 or a = 2 ) // only these
  and b = 'x // y' /* and
  this */ and c = 3 -- end",
        );
        assert_eq!(
            d.where_text.as_deref(),
            Some("( a = 1 or a = 2 ) and b = 'x // y' and c = 3")
        );
    }

    #[test]
    fn associations_that_are_read() {
        let d = parse(
            "define view entity zv as select from za as a
  inner join zb as b on b.k = a.k and b._j.x = 1
  association [0..1] to zt as _t on _t.k = a.k
{ key a.k, _t.name, a._c._d.f as F, b._e as _exposed, _t, $projection._t.lang as L,
  concat( 'a.b', $parameters.p ) as P }
where a._w.s = 'X.Y' and a.k > $session.system_date
union select from zc._items as i { key i.k, i._u.name, i.f as F, i._e as _exposed, i._t as _t, i.l as L, i.p as P }",
        );
        assert_eq!(d.error, None);
        let mut paths: Vec<String> = association_paths(&d)
            .iter()
            .map(|p| {
                let source = p.source.as_deref().unwrap_or("-");
                format!("{source} {}", p.parts.join("."))
            })
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "- _T",
                "ZA _C._D",
                "ZA _W",
                "ZB _J",
                "ZC _ITEMS",
                "ZC._ITEMS _U"
            ]
        );
        let exposed = d.elements.iter().find(|e| e.name == "_exposed").unwrap();
        assert_eq!(
            element_path(&d, exposed),
            Some(Path {
                source: Some("ZB".into()),
                parts: vec!["_E".into()]
            })
        );
    }
}
