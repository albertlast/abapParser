//! ABAP statements: splits a token stream into statements, expands chained
//! statements (`DATA: a, b.`) and classifies each statement.
//!
//! Splitting follows abaplint (<https://github.com/abaplint/abaplint>, MIT).

pub mod cds;
pub mod check;
mod classify;
pub mod decl;
pub mod expr;
mod grammar;
mod kind;
pub mod operands;
pub mod release;
pub mod sqlscript;
pub mod structure;
pub mod system;

pub use abap_lexer::{lex, Lexed, Position, Token, TokenKind};
pub use kind::StatementKind;

use std::collections::HashMap;

/// A macro, `DEFINE name. ... END-OF-DEFINITION.`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroDef {
    /// upper case
    pub name: String,
    /// the source text between DEFINE and END-OF-DEFINITION
    pub body: String,
}

/// Joins tokens to text, with a blank where the source has whitespace.
pub fn join_tokens<'a>(tokens: impl IntoIterator<Item = &'a Token>) -> String {
    let mut out = String::new();
    let mut prev: Option<&Token> = None;
    for t in tokens {
        if let Some(p) = prev {
            let gap = if t.expanded || p.expanded {
                t.ws_before
            } else {
                p.span.end != t.span.start
            };
            if gap {
                out.push(' ');
            }
        }
        out.push_str(&t.text);
        prev = Some(t);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Statement {
    pub kind: StatementKind,
    /// Indices into [`File::tokens`]. For a chained statement this includes
    /// the shared prefix before the colon, so tokens are not always adjacent.
    pub tokens: Vec<usize>,
    /// The colon of a chained statement.
    pub colon: Option<usize>,
    /// Pragmas (`##NEEDED`) of a recognized statement, not part of `tokens`.
    pub pragmas: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct File {
    pub lexed: Lexed,
    pub statements: Vec<Statement>,
}

impl File {
    pub fn source(&self) -> &str {
        &self.lexed.source
    }

    pub fn tokens(&self) -> &[Token] {
        &self.lexed.tokens
    }

    pub fn statement_tokens<'a>(
        &'a self,
        s: &'a Statement,
    ) -> impl Iterator<Item = &'a Token> + 'a {
        s.tokens.iter().map(move |i| &self.lexed.tokens[*i])
    }

    /// Statement text with tokens joined by single spaces.
    pub fn statement_text(&self, s: &Statement) -> String {
        join_tokens(self.statement_tokens(s))
    }

    /// The table work areas this file declares with `TABLES`, upper case,
    /// like `TPARA`; `TABLES *tpara` gives `*TPARA`.
    pub fn table_work_areas(&self) -> Vec<String> {
        self.statements
            .iter()
            .filter(|s| s.kind == StatementKind::Tables)
            .filter_map(|s| {
                let words: Vec<&Token> = self.statement_tokens(s).skip(1).collect();
                let star = words.first().is_some_and(|t| t.text == "*");
                let name = words.get(usize::from(star))?.upper();
                Some(if star { format!("*{name}") } else { name })
            })
            .collect()
    }

    /// The obsolete short forms `MODIFY dbtab.` and `DELETE dbtab.` on a
    /// table work area: by their words they change the header line of an
    /// internal table, unless `dbtab` is one of `work_areas` (upper case),
    /// declared with `TABLES` here or in another include of the program.
    pub fn short_forms_on_work_areas(&mut self, work_areas: &[String]) {
        use StatementKind as K;
        if work_areas.is_empty() {
            return;
        }
        for i in 0..self.statements.len() {
            let s = &self.statements[i];
            if !matches!(s.kind, K::ModifyInternal | K::DeleteInternal) {
                continue;
            }
            if self
                .short_form_name(s)
                .is_some_and(|n| work_areas.contains(&n))
            {
                self.statements[i].kind = match s.kind {
                    K::DeleteInternal => K::DeleteDatabase,
                    _ => K::ModifyDatabase,
                };
            }
        }
    }

    /// The name of a statement of two words, like `tpara` of `MODIFY tpara.`,
    /// upper case.
    pub fn short_form_name(&self, s: &Statement) -> Option<String> {
        let mut words = self
            .statement_tokens(s)
            .filter(|t| t.kind != TokenKind::Punctuation);
        let (_, name, None) = (words.next()?, words.next()?, words.next()) else {
            return None;
        };
        Some(name.upper())
    }

    /// Macros defined in this file, in source order.
    pub fn macros(&self) -> Vec<MacroDef> {
        let mut out = Vec::new();
        let mut current: Option<(String, Vec<usize>)> = None;
        for (i, s) in self.statements.iter().enumerate() {
            match s.kind {
                StatementKind::Define => {
                    let name = s.tokens.get(1).map(|t| self.lexed.tokens[*t].upper());
                    current = name.map(|n| (n, Vec::new()));
                }
                StatementKind::EndOfDefinition => {
                    if let Some((name, body)) = current.take() {
                        out.push(MacroDef {
                            name,
                            body: self.raw_text(&body),
                        });
                    }
                }
                _ => {
                    if let Some((_, body)) = current.as_mut() {
                        body.push(i);
                    }
                }
            }
        }
        out
    }

    /// Source text from the first to the last token of the statements.
    fn raw_text(&self, statements: &[usize]) -> String {
        let tokens = &self.lexed.tokens;
        let real = |i: &usize| {
            self.statements[*i]
                .tokens
                .iter()
                .map(|t| &tokens[*t])
                .filter(|t| !t.expanded)
                .collect::<Vec<_>>()
        };
        let first = statements
            .iter()
            .flat_map(&real)
            .map(|t| t.span.start)
            .min();
        let last = statements.iter().flat_map(&real).map(|t| t.span.end).max();
        match (first, last) {
            (Some(a), Some(b)) if a < b => self.lexed.source[a..b].to_string(),
            _ => String::new(),
        }
    }
}

/// Lexes and splits ABAP source into classified statements; macro calls are
/// followed by the statements of their expansion.
pub fn parse(source: &str) -> File {
    parse_with_macros(source, &[])
}

/// Like [`parse`], with macros defined elsewhere, e.g. in the macros include
/// of a class or an earlier include of the program.
pub fn parse_with_macros(source: &str, macros: &[MacroDef]) -> File {
    let lexed = lex(source);
    let mut table: MacroTable = HashMap::new();
    for m in macros {
        table
            .entry(m.name.clone())
            .or_default()
            .push((0, m.body.clone()));
    }
    let statements = statements_of(&lexed.tokens, &lexed.source, &mut table);
    let mut file = File { lexed, statements };
    expand_macros(&mut file, &table, 0);
    native_sql(&file.lexed.tokens, &mut file.statements);
    declared_tables(&mut file);
    file
}

/// `DELETE x FROM y` and `MODIFY x FROM y` change an internal table when `x`
/// is a data object declared in the file: `DELETE mapping FROM idx` of an
/// exporting table parameter is no database access. The kind of the
/// statement guessed it from names like `lt_x` only. Data declared with a
/// type of its own name, like `DATA mara TYPE mara`, and work areas of
/// `TABLES` stay database tables.
fn declared_tables(file: &mut File) {
    use StatementKind as K;
    let work_areas = file.table_work_areas();
    file.short_forms_on_work_areas(&work_areas);
    let ambiguous = |file: &File, s: &Statement| {
        matches!(s.kind, K::DeleteDatabase | K::ModifyDatabase)
            && file
                .statement_tokens(s)
                .nth(2)
                .is_some_and(|t| t.is("FROM"))
    };
    if !file.statements.iter().any(|s| ambiguous(file, s)) {
        return;
    }
    let mut declared: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut own_type: std::collections::HashSet<String> = std::collections::HashSet::new();
    for s in &file.statements {
        let t: Vec<&Token> = file.statement_tokens(s).collect();
        let word = |i: usize| t.get(i).map(|t| t.upper()).unwrap_or_default();
        match s.kind {
            K::Data | K::ClassData | K::Static => {
                let name = word(1);
                if matches!(word(2).as_str(), "TYPE" | "LIKE") && word(3) == name {
                    own_type.insert(name.clone());
                }
                declared.insert(name);
            }
            K::DataBegin | K::ClassDataBegin | K::StaticBegin => {
                declared.insert(word(3));
            }
            K::MethodDef | K::Form | K::FunctionModule => {
                // parameters: VALUE(p), REFERENCE(p), p TYPE|LIKE|STRUCTURE,
                // TABLES p
                let mut tables = false;
                for i in 1..t.len() {
                    let w = word(i);
                    match w.as_str() {
                        "TABLES" => tables = true,
                        "USING" | "CHANGING" | "IMPORTING" | "EXPORTING" | "RAISING"
                        | "EXCEPTIONS" | "RETURNING" => tables = false,
                        "VALUE" | "REFERENCE" if word(i + 1) == "(" => {
                            declared.insert(word(i + 2));
                        }
                        "TYPE" | "LIKE" | "STRUCTURE" if i > 1 => {
                            declared.insert(word(i - 1));
                        }
                        _ if tables && s.kind == K::Form => {
                            declared.insert(w);
                        }
                        _ => {}
                    }
                }
            }
            K::Comment => {
                // the interface of a function module in comments, as
                // abapGit stores it: `*"     VALUE(ET_X) TYPE ...`
                for c in t.iter().filter(|c| c.text.starts_with("*\"")) {
                    let mut words = c.text[2..]
                        .split(|ch: char| ch.is_whitespace() || ch == '(' || ch == ')')
                        .filter(|w| !w.is_empty());
                    match (words.next(), words.next()) {
                        (Some(v), Some(name))
                            if v.eq_ignore_ascii_case("VALUE")
                                || v.eq_ignore_ascii_case("REFERENCE") =>
                        {
                            declared.insert(name.to_ascii_uppercase());
                        }
                        (Some(name), Some(k))
                            if ["TYPE", "LIKE", "STRUCTURE"]
                                .iter()
                                .any(|x| k.eq_ignore_ascii_case(x)) =>
                        {
                            declared.insert(name.to_ascii_uppercase());
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    for i in 0..file.statements.len() {
        if !ambiguous(file, &file.statements[i]) {
            continue;
        }
        let s = &file.statements[i];
        let name = file
            .statement_tokens(s)
            .nth(1)
            .map(|t| t.upper())
            .unwrap_or_default();
        if declared.contains(&name) && !own_type.contains(&name) {
            file.statements[i].kind = match s.kind {
                K::DeleteDatabase => K::DeleteInternal,
                _ => K::ModifyInternal,
            };
        }
    }
}

/// Macro name -> definitions as (source offset where it becomes valid, body).
/// A macro is valid after its END-OF-DEFINITION; a later definition replaces it.
type MacroTable = HashMap<String, Vec<(usize, String)>>;

/// The definition valid at a source offset.
/// The name at the start of `tokens`, upper case: identifiers joined by
/// dashes without blanks, like `RP-PROVIDE-FROM-LAST`; with the number of
/// tokens it takes.
fn dashed_name(tokens: &[&Token]) -> (String, usize) {
    let Some(first) = tokens.first() else {
        return (String::new(), 0);
    };
    let mut name = first.upper();
    let mut n = 1;
    while n + 1 < tokens.len()
        && tokens[n].kind == TokenKind::Dash
        && !tokens[n].ws_before
        && !tokens[n + 1].ws_before
        && tokens[n + 1].kind == TokenKind::Identifier
    {
        name.push('-');
        name.push_str(&tokens[n + 1].upper());
        n += 2;
    }
    (name, n)
}

fn macro_at<'a>(table: &'a MacroTable, name: &str, offset: usize) -> Option<&'a String> {
    table
        .get(name)?
        .iter()
        .rev()
        .find(|(valid_from, _)| *valid_from <= offset)
        .map(|(_, body)| body)
}

fn statements_of(tokens: &[Token], source: &str, macros: &mut MacroTable) -> Vec<Statement> {
    let mut statements = split(tokens);
    classify_all(tokens, &mut statements);
    mark_macros(tokens, source, &mut statements, macros);
    let mut statements = lazy_unknown(tokens, statements);
    extract_pragmas(tokens, &mut statements);
    statements
}

/// Nested macro calls deeper than this are not expanded.
const MAX_MACRO_DEPTH: usize = 10;

/// Inserts the expansion of every macro call after the call.
fn expand_macros(file: &mut File, macros: &MacroTable, depth: usize) {
    if depth >= MAX_MACRO_DEPTH || macros.is_empty() {
        return;
    }
    let statements = std::mem::take(&mut file.statements);
    let mut out = Vec::with_capacity(statements.len());
    for s in statements {
        let call = s.kind == StatementKind::MacroCall;
        out.push(s);
        if !call {
            continue;
        }
        let s = out.last().unwrap();
        let tokens: Vec<&Token> = s.tokens.iter().map(|t| &file.lexed.tokens[*t]).collect();
        let at = tokens[0].clone();
        let (name, used) = dashed_name(&tokens);
        let Some(body) = macro_at(macros, &name, at.span.start) else {
            continue;
        };
        let text = substitute(body, &macro_arguments(&tokens[used..]));
        // inside the expansion, the definitions valid at the call apply
        let mut inner_macros: MacroTable = macros
            .keys()
            .filter_map(|name| {
                macro_at(macros, name, at.span.start).map(|b| (name.clone(), vec![(0, b.clone())]))
            })
            .collect();
        let mut inner = {
            let lexed = lex(&text);
            let statements = statements_of(&lexed.tokens, &lexed.source, &mut inner_macros);
            File { lexed, statements }
        };
        expand_macros(&mut inner, &inner_macros, depth + 1);
        // move the tokens into the file, positioned at the call
        let offset = file.lexed.tokens.len();
        for mut t in inner.lexed.tokens {
            t.start = at.start;
            t.span = at.span.start..at.span.start;
            t.expanded = true;
            file.lexed.tokens.push(t);
        }
        for mut st in inner.statements {
            if st.kind == StatementKind::Comment {
                continue;
            }
            st.tokens.iter_mut().for_each(|t| *t += offset);
            st.pragmas.iter_mut().for_each(|t| *t += offset);
            st.colon = st.colon.map(|c| c + offset);
            out.push(st);
        }
    }
    file.statements = out;
}

/// Arguments of a macro call: blank separated, `ls_x-comp` is one argument.
fn macro_arguments(tokens: &[&Token]) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for t in tokens {
        if matches!(t.kind, TokenKind::Punctuation | TokenKind::Pragma) {
            continue;
        }
        match args.last_mut() {
            Some(last) if !t.ws_before => last.push_str(&t.text),
            _ => args.push(t.text.clone()),
        }
    }
    args
}

/// Replaces the placeholders &1 ... &9 in a macro body. Literals are kept.
fn substitute(body: &str, args: &[String]) -> String {
    let lexed = lex(body);
    let mut out = String::with_capacity(body.len());
    let mut pos = 0;
    for t in &lexed.tokens {
        out.push_str(&lexed.source[pos..t.span.start]);
        let literal = matches!(t.kind, TokenKind::String | TokenKind::Comment);
        if !literal && t.text.contains('&') {
            // in one pass: an argument like '[&1..&2]' keeps its text
            let mut rest = t.text.as_str();
            while let Some(at) = rest.find('&') {
                out.push_str(&rest[..at]);
                rest = &rest[at + 1..];
                match rest.chars().next().and_then(|c| c.to_digit(10)) {
                    Some(n @ 1..=9) => {
                        // a placeholder without argument becomes empty
                        out.push_str(args.get(n as usize - 1).map_or("", String::as_str));
                        rest = &rest[1..];
                    }
                    _ => out.push('&'),
                }
            }
            out.push_str(rest);
        } else {
            out.push_str(&lexed.source[t.span.clone()]);
        }
        pos = t.span.end;
    }
    out.push_str(&lexed.source[pos..]);
    out
}

fn new_statement(kind: StatementKind, tokens: Vec<usize>, colon: Option<usize>) -> Statement {
    Statement {
        kind,
        tokens,
        colon,
        pragmas: Vec::new(),
    }
}

/// Splits tokens into statements at "." and, inside chains, at ",".
/// Additional colons after the first one in a statement are dropped.
fn split(tokens: &[Token]) -> Vec<Statement> {
    let mut statements = Vec::new();
    let mut add: Vec<usize> = Vec::new();
    let mut pre: Vec<usize> = Vec::new();
    let mut colon: Option<usize> = None;
    // inside EXEC SQL and AMDP bodies ":" marks host variables, not chaining
    let mut native = false;

    let unknown = |pre: &[usize], add: &[usize], colon| {
        let mut t = pre.to_vec();
        t.extend_from_slice(add);
        new_statement(StatementKind::Unknown, t, colon)
    };

    for (i, token) in tokens.iter().enumerate() {
        if token.kind == TokenKind::Comment {
            statements.push(new_statement(StatementKind::Comment, vec![i], None));
            continue;
        }
        add.push(i);
        match token.text.as_str() {
            "." => {
                native = native_after(tokens, native, &add, colon);
                statements.push(unknown(&pre, &add, colon));
                add.clear();
                pre.clear();
                colon = None;
            }
            "," if !pre.is_empty() => {
                statements.push(unknown(&pre, &add, colon));
                add.clear();
            }
            ":" if !native => {
                add.pop();
                if colon.is_none() {
                    colon = Some(i);
                    pre.append(&mut add);
                }
            }
            _ => {}
        }
    }
    if !add.is_empty() {
        statements.push(unknown(&pre, &add, colon));
    }
    statements
}

/// Whether the statement that just ended opens or closes a native SQL region.
fn native_after(tokens: &[Token], native: bool, add: &[usize], colon: Option<usize>) -> bool {
    let words: Vec<String> = add
        .iter()
        .map(|i| &tokens[*i])
        .filter(|t| t.kind != TokenKind::Pragma)
        .map(|t| t.upper())
        .collect();
    let n = words.len();
    if n >= 2 && (words[n - 2] == "ENDEXEC" || words[n - 2] == "ENDMETHOD") {
        return false;
    }
    if colon.is_some() {
        return native;
    }
    if n >= 2 && words[0] == "EXEC" && words[1] == "SQL" {
        return true;
    }
    if is_amdp_method(&words) {
        return true;
    }
    native
}

fn is_amdp_method(words: &[String]) -> bool {
    words.first().is_some_and(|w| w == "METHOD")
        && ["BY", "DATABASE", "LANGUAGE"]
            .iter()
            .all(|k| words.iter().any(|w| w == k))
}

fn classify_all(tokens: &[Token], statements: &mut [Statement]) {
    for s in statements.iter_mut() {
        if s.kind == StatementKind::Unknown {
            s.kind = classify_tokens(tokens, &s.tokens);
        }
    }
}

fn classify_tokens(tokens: &[Token], indices: &[usize]) -> StatementKind {
    let last = &tokens[*indices.last().unwrap()];
    let terminated = last.kind == TokenKind::Punctuation;
    if indices.len() == 1 && (terminated || last.kind == TokenKind::Pragma) {
        return StatementKind::Empty;
    }
    if !terminated {
        return StatementKind::Unknown;
    }
    let body: Vec<&Token> = indices[..indices.len() - 1]
        .iter()
        .map(|i| &tokens[*i])
        .filter(|t| t.kind != TokenKind::Pragma)
        .collect();
    if body.is_empty() {
        StatementKind::Empty
    } else {
        classify::classify(&body)
    }
}

/// Splits an Unknown statement at the first line break after which the rest
/// is a known statement; typical while typing, when the period is still missing.
fn lazy_unknown(tokens: &[Token], statements: Vec<Statement>) -> Vec<Statement> {
    const SKIP: &[&str] = &[
        "CALL METHOD ",
        "RAISE EXCEPTION TYPE ",
        "READ TABLE ",
        "LOOP AT ",
        "SELECT SINGLE ",
        "CALL FUNCTION ",
    ];
    let mut result = Vec::with_capacity(statements.len());
    // native SQL is not ABAP, like abaplint its statements are not split
    let mut native = false;
    for mut s in statements {
        let words = || {
            s.tokens
                .iter()
                .map(|t| tokens[*t].upper())
                .collect::<Vec<_>>()
        };
        match s.kind {
            StatementKind::ExecSQL => native = true,
            StatementKind::MethodImplementation if is_amdp_method(&words()) => native = true,
            StatementKind::EndExec | StatementKind::EndMethod => native = false,
            _ => {}
        }
        if s.kind == StatementKind::Unknown && !native {
            let concat: String = s.tokens.iter().map(|i| tokens[*i].upper() + " ").collect();
            if !SKIP.iter().any(|p| concat.starts_with(p)) {
                for i in 1..s.tokens.len() {
                    let row = |k: usize| tokens[s.tokens[k]].start.row;
                    if row(i) == row(i - 1) || s.tokens.len() - i == 1 {
                        continue;
                    }
                    let kind = classify_tokens(tokens, &s.tokens[i..]);
                    if !matches!(kind, StatementKind::Unknown | StatementKind::Empty) {
                        result.push(new_statement(
                            StatementKind::Unknown,
                            s.tokens[..i].to_vec(),
                            None,
                        ));
                        s = new_statement(kind, s.tokens[i..].to_vec(), None);
                        break;
                    }
                }
            }
        }
        result.push(s);
    }
    result
}

/// Moves pragmas out of the tokens of recognized statements, like abaplint.
fn extract_pragmas(tokens: &[Token], statements: &mut [Statement]) {
    for s in statements.iter_mut() {
        if matches!(
            s.kind,
            StatementKind::Unknown | StatementKind::Empty | StatementKind::Comment
        ) {
            continue;
        }
        let last = s.tokens.len() - 1;
        let (pragmas, rest): (Vec<_>, Vec<_>) = s
            .tokens
            .iter()
            .enumerate()
            .partition(|(i, t)| *i != last && tokens[**t].kind == TokenKind::Pragma);
        if !pragmas.is_empty() {
            s.pragmas = pragmas.into_iter().map(|(_, t)| *t).collect();
            s.tokens = rest.into_iter().map(|(_, t)| *t).collect();
        }
    }
}

/// Macros of SAP standard that programs call without defining them: those
/// of the logical database PNP (include DBPNPMAC), which reports on it get
/// with the database. Their calls are MacroCall statements; the names only,
/// what they expand to is in the SAP system. The abaplint oracle
/// (`tools/oracle.mjs`) gets the same list as global macros.
pub const SAP_MACROS: &[&str] = &[
    "RP-PROVIDE-FROM-LAST",
    "RP-PROVIDE-FROM-FRST",
    "RP-READ-INFOTYPE",
    "RP-SET-DATA-INTERVAL",
];

/// The macro of [`SAP_MACROS`] a MacroCall statement calls, with the number
/// of tokens its name takes; its arguments follow.
pub fn sap_macro(file: &File, s: &Statement) -> Option<(&'static str, usize)> {
    if s.kind != StatementKind::MacroCall {
        return None;
    }
    let tokens: Vec<&Token> = s.tokens.iter().map(|i| &file.tokens()[*i]).collect();
    let (name, used) = dashed_name(&tokens);
    SAP_MACROS.iter().find(|m| **m == name).map(|m| (*m, used))
}

/// Statements inside DEFINE ... END-OF-DEFINITION become MacroContent, and
/// unknown statements starting with a defined macro name become MacroCall.
/// Definitions are added to `macros`; a later definition replaces an earlier one.
fn mark_macros(
    tokens: &[Token],
    source: &str,
    statements: &mut [Statement],
    macros: &mut MacroTable,
) {
    let mut current: Option<(String, Option<usize>, usize)> = None; // name, body start, body end
    for s in statements.iter_mut() {
        match s.kind {
            StatementKind::Define => {
                let after: Vec<&Token> = s.tokens.iter().skip(1).map(|i| &tokens[*i]).collect();
                current = (!after.is_empty()).then(|| (dashed_name(&after).0, None, 0));
            }
            StatementKind::EndOfDefinition if current.is_some() => {
                let (name, start, end) = current.take().unwrap();
                let body = start
                    .map(|a| source[a..end].to_string())
                    .unwrap_or_default();
                let valid_from = s.tokens.last().map(|t| tokens[*t].span.end).unwrap_or(end);
                macros.entry(name).or_default().push((valid_from, body));
            }
            _ if current.is_some() => {
                let (_, start, end) = current.as_mut().unwrap();
                for t in s.tokens.iter().map(|i| &tokens[*i]) {
                    if start.is_none() {
                        *start = Some(t.span.start);
                    }
                    *end = (*end).max(t.span.end);
                }
                if s.kind != StatementKind::Comment {
                    s.kind = StatementKind::MacroContent;
                }
            }
            StatementKind::Unknown | StatementKind::MacroCall => {
                let first = &tokens[s.tokens[0]];
                let words: Vec<&Token> = s.tokens.iter().map(|i| &tokens[*i]).collect();
                let name = dashed_name(&words).0;
                if macro_at(macros, &name, first.span.start).is_some()
                    || SAP_MACROS.contains(&name.as_str())
                {
                    s.kind = StatementKind::MacroCall;
                }
            }
            _ => {}
        }
    }
}

/// Statements inside EXEC SQL ... ENDEXEC and AMDP method bodies are native SQL.
fn native_sql(tokens: &[Token], statements: &mut Vec<Statement>) {
    let mut sql = false;
    let mut i = 0;
    while i < statements.len() {
        let s = &statements[i];
        let words = || {
            s.tokens
                .iter()
                .map(|t| tokens[*t].upper())
                .collect::<Vec<_>>()
        };
        if s.kind == StatementKind::ExecSQL
            || (s.kind == StatementKind::MethodImplementation && is_amdp_method(&words()))
        {
            sql = true;
        } else if sql {
            if matches!(s.kind, StatementKind::EndExec | StatementKind::EndMethod) {
                sql = false;
            } else {
                let w = words();
                let n = w.len();
                let end = match w.get(n.wrapping_sub(2)).map(String::as_str) {
                    Some("ENDMETHOD") => Some(StatementKind::EndMethod),
                    Some("ENDEXEC") => Some(StatementKind::EndExec),
                    _ => None,
                };
                if let (Some(end), true) = (end, n > 2 && w[n - 1] == ".") {
                    let toks = statements[i].tokens.clone();
                    statements[i] =
                        new_statement(StatementKind::NativeSQL, toks[..n - 2].to_vec(), None);
                    statements.insert(i + 1, new_statement(end, toks[n - 2..].to_vec(), None));
                    sql = false;
                    i += 1;
                } else {
                    statements[i].kind = StatementKind::NativeSQL;
                }
            }
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<&'static str> {
        parse(src)
            .statements
            .iter()
            .map(|s| s.kind.as_str())
            .collect()
    }

    #[test]
    fn chained_statements_share_prefix() {
        let f = parse("DATA: a TYPE i, b TYPE c.");
        assert_eq!(f.statements.len(), 2);
        assert_eq!(f.statement_text(&f.statements[0]), "DATA a TYPE i,");
        assert_eq!(f.statement_text(&f.statements[1]), "DATA b TYPE c.");
        assert!(f.statements.iter().all(|s| s.kind == StatementKind::Data));
        assert!(f.statements.iter().all(|s| s.colon == Some(1)));
    }

    #[test]
    fn declared_data_is_no_database_table() {
        // SAP_BASIS 7.50: `DELETE mapping FROM idx` of an
        // exporting table parameter was a database delete
        let deletes = |src: &str| -> Vec<&'static str> {
            kinds(src)
                .into_iter()
                .filter(|k| k.starts_with("Delete") || k.starts_with("Modify"))
                .collect()
        };
        assert_eq!(
            deletes(
                "METHODS m EXPORTING mapping TYPE ztt_map.\n\
                 DELETE mapping FROM idx.\n\
                 MODIFY mapping FROM ls_x.\n\
                 DELETE zlog FROM ls_log."
            ),
            ["DeleteInternal", "ModifyInternal", "DeleteDatabase"]
        );
        assert_eq!(
            deletes(
                "FORM f TABLES mapping USING VALUE(p) TYPE i.\n\
                 DELETE mapping FROM idx.\n\
                 DELETE p FROM idx.\n\
                 ENDFORM."
            ),
            ["DeleteInternal", "DeleteInternal"]
        );
        // the interface of a function module in comments
        assert_eq!(
            deletes(
                "FUNCTION z_f.\n\
                 *\"  TABLES\n\
                 *\"      MAPPING STRUCTURE  ZMAP\n\
                 DELETE mapping FROM idx.\n\
                 ENDFUNCTION."
            ),
            ["DeleteInternal"]
        );
        // a work area named like its table, TABLES: the database table
        assert_eq!(
            deletes("DATA mara TYPE mara.\nTABLES t100.\nDELETE mara FROM mara.\nDELETE t100 FROM t100."),
            ["DeleteDatabase", "DeleteDatabase"]
        );
        // the short forms on a TABLES work area, not on a header line
        assert_eq!(
            deletes("TABLES: tpara, *tpara.\nMODIFY tpara.\nDELETE tpara.\nMODIFY *tpara.\nMODIFY itab.\nDELETE itab."),
            ["ModifyDatabase", "DeleteDatabase", "ModifyDatabase", "ModifyInternal", "DeleteInternal"]
        );
    }

    #[test]
    fn chain_with_call_prefix() {
        let f = parse("WRITE: / 'a', / 'b'.");
        assert_eq!(kinds("WRITE: / 'a', / 'b'."), ["Write", "Write"]);
        assert_eq!(f.statement_text(&f.statements[1]), "WRITE / 'b'.");
    }

    #[test]
    fn comments_are_separate_statements() {
        assert_eq!(
            kinds("* header\nDATA a TYPE i. \" note\n"),
            ["Comment", "Data", "Comment"]
        );
    }

    #[test]
    fn empty_statement_and_pragmas() {
        assert_eq!(kinds("."), ["Empty"]);
        assert_eq!(kinds("DATA a TYPE c ##NEEDED."), ["Data"]);
    }

    #[test]
    fn call_statements_on_constructor_expressions() {
        assert_eq!(
            kinds(
                "NEW zcl( )->run( ).
CAST zcl( lo_any )->m( CHANGING ct = lt ).
CAST zcl( lo_any )->a->m( ).
lo = CAST zcl( lo_any ).
CAST zcl( lo_any )->a = 1."
            ),
            ["Call", "Call", "Call", "Move", "Move"]
        );
    }

    #[test]
    fn unterminated_statement_is_unknown() {
        assert_eq!(kinds("DATA a TYPE i"), ["Unknown"]);
    }

    #[test]
    fn exec_sql_body_is_native() {
        assert_eq!(
            kinds("EXEC SQL.\n  SELECT a INTO :lv FROM t\nENDEXEC."),
            ["ExecSQL", "NativeSQL", "EndExec"]
        );
    }

    #[test]
    fn amdp_body_is_native() {
        let src = "METHOD m BY DATABASE PROCEDURE FOR HDB LANGUAGE SQLSCRIPT.\n\
                   et = SELECT * FROM t WHERE a = :iv;\nENDMETHOD.";
        assert_eq!(
            kinds(src),
            ["MethodImplementation", "NativeSQL", "EndMethod"]
        );
    }

    #[test]
    fn macros_with_dashes_and_those_of_sap() {
        let src = "DEFINE my-mac.\n  WRITE &1.\nEND-OF-DEFINITION.\nmy-mac 'x'.";
        let file = parse(src);
        let write = file.statements.last().unwrap();
        assert_eq!(write.kind, StatementKind::Write);
        assert_eq!(file.statement_text(write), "WRITE 'x'.");
        // defined in the logical database PNP, not in the program
        assert_eq!(
            kinds("rp-provide-from-last p0001 space pn-begda pn-endda."),
            ["MacroCall"]
        );
        assert_eq!(kinds("rp-unknown p0001."), ["Unknown"]);
    }

    #[test]
    fn macros() {
        let src = "DEFINE m.\n  WRITE &1.\nEND-OF-DEFINITION.\nm 'x'.";
        assert_eq!(
            kinds(src),
            [
                "Define",
                "MacroContent",
                "EndOfDefinition",
                "MacroCall",
                "Write"
            ]
        );
    }

    #[test]
    fn macro_expansion() {
        let src = "DEFINE fill.\n  ls_x-a = &1.\n  APPEND ls_x TO &2.\n  \" note\n  SELECT SINGLE * FROM &3 INTO ls_y.\nEND-OF-DEFINITION.\n\
                   fill: 'A' lt_a ztab, ls_z-val lt_b ztab2.";
        let f = parse(src);
        let expanded: Vec<_> = f
            .statements
            .iter()
            .filter(|s| s.tokens.iter().all(|t| f.tokens()[*t].expanded))
            .map(|s| f.statement_text(s))
            .collect();
        assert_eq!(
            expanded,
            [
                "ls_x-a = 'A'.",
                "APPEND ls_x TO lt_a.",
                "SELECT SINGLE * FROM ztab INTO ls_y.",
                "ls_x-a = ls_z-val.",
                "APPEND ls_x TO lt_b.",
                "SELECT SINGLE * FROM ztab2 INTO ls_y.",
            ]
        );
        let call = f
            .statements
            .iter()
            .find(|s| s.kind == StatementKind::MacroCall)
            .unwrap();
        let first_expanded = f
            .statements
            .iter()
            .find(|s| s.kind == StatementKind::Move)
            .unwrap();
        assert_eq!(
            f.tokens()[first_expanded.tokens[0]].start,
            f.tokens()[call.tokens[0]].start
        );
    }

    /// SAP's CL_FDT_XL_SPREADSHEET passes texts with placeholders of their own.
    #[test]
    fn placeholders_in_macro_arguments_stay() {
        let file = parse(
            "DEFINE m.\n  a&1b = &3 && &9 && c.\nEND-OF-DEFINITION.\nm '14' '2' '[&1..&2]'.\nm x '2' '&1'.",
        );
        let texts: Vec<String> = file
            .statements
            .iter()
            .filter(|s| s.kind == StatementKind::Move)
            .map(|s| join_tokens(file.statement_tokens(s)))
            .collect();
        assert_eq!(texts[1], "axb = '&1' && && c.");
        assert!(texts[0].contains("'[&1..&2]'"), "{texts:?}");
    }

    #[test]
    fn macros_from_elsewhere_and_nesting() {
        let defs = [MacroDef {
            name: "LOG".to_string(),
            body: "CALL FUNCTION 'Z_LOG' EXPORTING text = &1.".to_string(),
        }];
        let f = parse_with_macros(
            "DEFINE twice.\n  log &1. log &1.\nEND-OF-DEFINITION.\ntwice 'x'.",
            &defs,
        );
        let calls = f
            .statements
            .iter()
            .filter(|s| s.kind == StatementKind::CallFunction)
            .count();
        assert_eq!(calls, 2);
        assert_eq!(f.macros()[0].name, "TWICE");
    }

    #[test]
    fn redefined_macro_applies_from_its_definition() {
        let src = "DEFINE m.\n  WRITE &1.\nEND-OF-DEFINITION.\nm 'a'.\n\
                   DEFINE m.\n  CLEAR &1.\nEND-OF-DEFINITION.\nm lv.";
        let k = kinds(src);
        let expanded: Vec<_> = k
            .iter()
            .filter(|x| **x == "Write" || **x == "Clear")
            .collect();
        assert_eq!(expanded, [&"Write", &"Clear"]);
    }
}
