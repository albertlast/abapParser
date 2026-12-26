//! Statement grammars: whether the tokens of a statement form a statement
//! of ABAP.
//!
//! The grammars in [`statements`] and [`expressions`] were generated from
//! the statement matchers of abaplint (<https://github.com/abaplint/abaplint>,
//! MIT) by `tools/gen-grammar.mjs`, and are maintained by hand since; that
//! script, run into another folder, shows what changed in abaplint. Rules
//! are written with the building blocks of [`dsl`] and compiled by [`run`],
//! whose engine follows abaplint's combinators: a rule takes the positions
//! where it may start and returns every position where it may end. The
//! priority variants keep only some of them, so they decide like abaplint
//! does. One difference: a permutation (`per!`) takes each of its rules at
//! most once, in any order; abaplint's may repeat one and miss orders.
//!
//! The check is for the newest release and standard ABAP: release and
//! language version annotations of the rules are kept as information,
//! dating is done by [`crate::release`].

mod cds;
mod expressions;
mod run;
mod sqlscript;
mod statements;

use crate::{StatementKind as K, Token, TokenKind};
use expressions::E;

/// A grammar rule.
pub(crate) enum Rule {
    /// a keyword, case-insensitive
    Word(&'static str),
    Tok(Tok),
    Regex(Box<Pattern>),
    Seq(Vec<Rule>),
    /// all alternatives
    Alt(Vec<Rule>),
    /// the first alternative that matches
    AltPrio(Vec<Rule>),
    Opt(Box<Rule>),
    /// with the rule when it matches
    OptPrio(Box<Rule>),
    Star(Box<Rule>),
    /// as often as possible
    StarPrio(Box<Rule>),
    Plus(Box<Rule>),
    PlusPrio(Box<Rule>),
    /// each at most once, in any order, at least one
    Per(Vec<Rule>),
    Expr(E),
    /// a rule of another language version than standard ABAP
    Never(Box<Rule>),
    /// the statement does not match
    Fail,
    /// ends the enclosing [`Rule::Star`]
    FailStar,
    /// not before these two words
    StopBefore(&'static str, &'static str),
    /// not before any of these words
    StopBeforeAny(&'static [&'static str]),
}

/// A regular expression on the text of a token, but not these words.
pub(crate) struct Pattern {
    /// a regular expression of the `regex` crate, for bytes, `w` as ASCII
    re: &'static str,
    not: &'static [&'static str],
}

/// ABAP language versions besides standard ABAP.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Lang {
    Cloud,
    KeyUser,
}

macro_rules! tokens {
    ($($kind:ident: $plain:ident $w:ident $after:ident $both:ident;)* $(; $($single:ident),*)?) => {
        /// A token by kind and, for some kinds, whitespace before (`W...`)
        /// and after (`...W`); abaplint's token classes.
        /// Not every class is used by the rules.
        #[allow(clippy::enum_variant_names, dead_code)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Tok {
            $($plain, $w, $after, $both,)*
            $($($single,)*)?
        }

        impl Tok {
            const ALL: &'static [Tok] = &[$(Tok::$plain, Tok::$w, Tok::$after, Tok::$both,)* $($(Tok::$single,)*)?];

            /// The class of a token.
            fn of(t: &Token) -> Tok {
                match t.kind {
                    $(
                        TokenKind::$kind => match (t.ws_before, t.ws_after) {
                            (false, false) => Tok::$plain,
                            (true, false) => Tok::$w,
                            (false, true) => Tok::$after,
                            (true, true) => Tok::$both,
                        },
                    )*
                    $($(TokenKind::$single => Tok::$single,)*)?
                }
            }
        }
    };
}

tokens! {
    ParenLeft: ParenLeft WParenLeft ParenLeftW WParenLeftW;
    ParenRight: ParenRight WParenRight ParenRightW WParenRightW;
    BracketLeft: BracketLeft WBracketLeft BracketLeftW WBracketLeftW;
    BracketRight: BracketRight WBracketRight BracketRightW WBracketRightW;
    Dash: Dash WDash DashW WDashW;
    Plus: Plus WPlus PlusW WPlusW;
    At: At WAt AtW WAtW;
    InstanceArrow: InstanceArrow WInstanceArrow InstanceArrowW WInstanceArrowW;
    StaticArrow: StaticArrow WStaticArrow StaticArrowW WStaticArrowW;
    ; Identifier, String, StringTemplate, StringTemplateBegin, StringTemplateMiddle,
    StringTemplateEnd, Comment, Pragma, Punctuation, AssociationName
}

impl From<&'static str> for Rule {
    /// A keyword, or several separated by blanks or dashes like abaplint's
    /// `"ACCORDING TO"` and `"READ-ONLY"`.
    fn from(s: &'static str) -> Rule {
        let several = s[1.min(s.len())..].contains([' ', '-']);
        if !several {
            return Rule::Word(s);
        }
        let mut words = Vec::new();
        for part in s.split(' ') {
            let mut rest = part;
            while let Some(i) = rest.find('-') {
                if i > 0 {
                    words.push(Rule::Word(&rest[..i]));
                }
                words.push(Rule::Word("-"));
                rest = &rest[i + 1..];
            }
            if !rest.is_empty() || part.is_empty() {
                words.push(Rule::Word(rest));
            }
        }
        Rule::Seq(words)
    }
}

impl From<E> for Rule {
    fn from(e: E) -> Rule {
        Rule::Expr(e)
    }
}

impl From<Tok> for Rule {
    fn from(t: Tok) -> Rule {
        Rule::Tok(t)
    }
}

/// The building blocks of the grammars, named like abaplint's.
mod dsl {
    use super::Pattern;
    pub(crate) use super::{Lang, Rule, Tok};

    macro_rules! seq {
        ($($x:expr),+ $(,)?) => { Rule::Seq(vec![$(Rule::from($x)),+]) };
    }
    macro_rules! alt {
        ($($x:expr),+ $(,)?) => { Rule::Alt(vec![$(Rule::from($x)),+]) };
    }
    macro_rules! alt_prio {
        ($($x:expr),+ $(,)?) => { Rule::AltPrio(vec![$(Rule::from($x)),+]) };
    }
    macro_rules! per {
        ($($x:expr),+ $(,)?) => { Rule::Per(vec![$(Rule::from($x)),+]) };
    }
    pub(crate) use {alt, alt_prio, per, seq};

    pub(crate) fn opt(x: impl Into<Rule>) -> Rule {
        Rule::Opt(Box::new(x.into()))
    }
    pub(crate) fn opt_prio(x: impl Into<Rule>) -> Rule {
        Rule::OptPrio(Box::new(x.into()))
    }
    pub(crate) fn star(x: impl Into<Rule>) -> Rule {
        Rule::Star(Box::new(x.into()))
    }
    pub(crate) fn star_prio(x: impl Into<Rule>) -> Rule {
        Rule::StarPrio(Box::new(x.into()))
    }
    pub(crate) fn plus(x: impl Into<Rule>) -> Rule {
        Rule::Plus(Box::new(x.into()))
    }
    pub(crate) fn plus_prio(x: impl Into<Rule>) -> Rule {
        Rule::PlusPrio(Box::new(x.into()))
    }

    /// A token whose text matches the regular expression.
    pub(crate) fn re(pattern: &'static str) -> Rule {
        re_not(pattern, &[])
    }

    /// Like [`re`], but not the words (case-insensitive).
    pub(crate) fn re_not(pattern: &'static str, not: &'static [&'static str]) -> Rule {
        Rule::Regex(Box::new(Pattern { re: pattern, not }))
    }

    /// Available from the release on; information only.
    pub(crate) fn ver(_release: &'static str, x: impl Into<Rule>) -> Rule {
        x.into()
    }

    /// Not available in the language version; standard ABAP has it.
    pub(crate) fn not_in(_lang: Lang, x: impl Into<Rule>) -> Rule {
        x.into()
    }

    /// Only available in the language version, not in standard ABAP.
    pub(crate) fn only_in(_lang: Lang, x: impl Into<Rule>) -> Rule {
        Rule::Never(Box::new(x.into()))
    }

    pub(crate) fn fail() -> Rule {
        Rule::Fail
    }
    pub(crate) fn fail_star() -> Rule {
        Rule::FailStar
    }
    pub(crate) fn stop_before(a: &'static str, b: &'static str) -> Rule {
        Rule::StopBefore(a, b)
    }
    pub(crate) fn stop_before_any(words: &'static [&'static str]) -> Rule {
        Rule::StopBeforeAny(words)
    }
}

/// Statements longer than this are not checked, like abaplint.
const MAX_TOKENS: usize = 20000;

/// Statements longer than this many tokens are matched in a thread of their
/// own, with a stack of [`STACK_PER_TOKEN`] bytes per token: rules recurse
/// about three levels deep per token (`a && b && ...`), more than the stack
/// of the caller may hold.
const LONG: usize = 128;
/// Frames of a debug build are several times larger.
const STACK_PER_TOKEN: usize = if cfg!(debug_assertions) { 32768 } else { 4096 };

/// Whether the statement does not match its kind's grammar nor that of any
/// other statement starting with its first word: the position in
/// [`Statement::tokens`](crate::Statement::tokens) of the token where the
/// grammar of its kind got stuck. `None` also for kinds without a grammar.
pub(crate) fn mismatch(tokens: &[&Token], kind: K) -> Option<usize> {
    let g = run::grammar();
    if !g.has(kind) {
        return None;
    }
    let last = tokens.last()?;
    if last.kind != TokenKind::Punctuation {
        return None;
    }
    // without the period and pragmas, like abaplint
    let at: Vec<usize> = (0..tokens.len() - 1)
        .filter(|&i| tokens[i].kind != TokenKind::Pragma)
        .collect();
    if at.is_empty() || at.len() > MAX_TOKENS {
        return None;
    }
    let body: Vec<&Token> = at.iter().map(|&i| tokens[i]).collect();
    let far = if body.len() <= LONG {
        g.stuck(kind, &body)?
    } else {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size((2 << 20) + body.len() * STACK_PER_TOKEN)
                .spawn_scoped(s, || g.stuck(kind, &body))
                .ok()?
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e))
        })?
    };
    Some(at.get(far).copied().unwrap_or(tokens.len() - 1))
}

/// Whether the tokens of a SQLScript body, without comments, do not form
/// one: the position where its grammar got stuck.
pub(crate) fn sqlscript_mismatch(tokens: &[&Token]) -> Option<usize> {
    if tokens.is_empty() {
        return None;
    }
    let g = run::grammar();
    let far = if tokens.len() <= LONG {
        g.sqlscript_stuck(tokens)?
    } else {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size((2 << 20) + tokens.len() * STACK_PER_TOKEN)
                .spawn_scoped(s, || g.sqlscript_stuck(tokens))
                .ok()?
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e))
        })?
    };
    Some(far.min(tokens.len() - 1))
}

/// The words CDS forbids as names.
pub(crate) use cds::RESERVED as CDS_RESERVED;

/// Whether the tokens of a CDS data definition, without comments, do not
/// form one: the position where its grammar got stuck.
pub(crate) fn cds_mismatch(tokens: &[&Token]) -> Option<usize> {
    if tokens.is_empty() {
        return Some(0);
    }
    let g = run::grammar();
    let far = if tokens.len() <= LONG {
        g.cds_stuck(tokens)?
    } else {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size((2 << 20) + tokens.len() * STACK_PER_TOKEN)
                .spawn_scoped(s, || g.cds_stuck(tokens))
                .ok()?
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e))
        })?
    };
    Some(far.min(tokens.len() - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(source: &str) -> Option<usize> {
        let file = crate::parse(source);
        let s = file
            .statements
            .iter()
            .find(|s| s.kind != K::Comment)
            .expect("a statement");
        let tokens: Vec<&Token> = file.statement_tokens(s).collect();
        mismatch(&tokens, s.kind)
    }

    #[test]
    fn statements_match() {
        for ok in [
            "ALIASES foo FOR zif_bar~foo.",
            "ADD 2 TO lv_count.",
            "DATA lt_tab TYPE STANDARD TABLE OF string WITH EMPTY KEY.",
            "lv_a = lv_b + 1.",
            "LOOP AT lt_tab ASSIGNING FIELD-SYMBOL(<ls_row>) WHERE id = 1.",
            "CONSTANTS lc_x TYPE c LENGTH 1 VALUE 'X'.",
            "PARAMETERS p_file TYPE string LOWER CASE OBLIGATORY.",
            "lo_obj->method( EXPORTING iv_a = 1 IMPORTING ev_b = lv_b ).",
        ] {
            assert_eq!(check(ok), None, "{ok}");
        }
    }

    /// Syntax abaplint does not know, from SAP's documentation, its ABAP
    /// cheat sheets and the syntax check of the SAP trial 2025.
    #[test]
    fn sap_syntax_beyond_abaplint() {
        for ok in [
            "READ TABLE itab INTO wa WHERE a > 1 AND b IS INITIAL.",
            "READ TABLE itab INTO wa WHERE (cond).",
            "READ TABLE itab ASSIGNING <fs> CASTING ELSE UNASSIGN INDEX 1.",
            "READ TABLE itab INTO wa INDEX 1 TRANSPORTING ('A') ('B').",
            "wa = itab[ TABLE KEY sk COMPONENTS a = 1 ].",
            "wa = itab[ KEY ('SK') ('A') = 1 ].",
            "MODIFY TABLE itab FROM wa USING KEY ('SK') TRANSPORTING ('B').",
            "DELETE TABLE itab WITH TABLE KEY ('SK') COMPONENTS ('A') = 1.",
            "t = VALUE #( FOR w IN itab STEP -1 WHERE (cond) ( w ) ).",
            "SORT itab BY VALUE abap_sortorder_tab( ( name = 'A' ) ).",
            "wa = CORRESPONDING #( DEEP APPENDING ( wa ) wa2 ).",
            "it = CORRESPONDING #( it FROM lookup USING KEY sk c = a ).",
            "f = FILTER #( itab USING KEY sk EXCEPT IN ftab WHERE a = table_line ).",
            "x = COND #( WHEN a = 1 THEN 1 ELSE THROW cx( MESSAGE e005(zd) p = 1 ) ).",
            "s = |{ a TIMEZONE = 'CET' COUNTRY = 'DE ' }|.",
            "n = NEW st( LET k = 2 IN a = k ).",
            "CALL TRANSFORMATION id SOURCE var = num RESULT JSON DATA(json).",
            "REPLACE ALL OCCURRENCES OF 'b' IN TABLE t FROM 1 OFFSET 1 TO 2 WITH 'x' RESULTS DATA(r).",
            "LOOP AT itab INTO wa GROUP BY wa-a DESCENDING.",
            "LOOP AT itab INTO wa WHERE a > 2 EQUIV b < 10.",
            "CONVERT UTCLONG u INTO DATE d TIME t FRACTIONAL SECONDS f TIME ZONE tz.",
            "READ ENTITIES OPERATIONS op_tab.",
            "MODIFY ENTITY zent CREATE AUTO FILL CID FIELDS ( a ) WITH tab.",
            "SELECT SINGLE ceil( decfloat34`1.3` ) AS c FROM t INTO @DATA(x).",
            "SELECT SINGLE like_regexpr( pcre = '.', value = url ) AS c FROM t INTO @DATA(x).",
            "SELECT SINGLE CAST( 1 AS D34N ) AS c FROM t INTO @DATA(x).",
            "SELECT a FROM t WHERE ( a, b ) IN ( ( 1, 'x' ), ( 2, 'y' ) ) INTO TABLE @DATA(x).",
            r"SELECT a, \_assoc[ (*) ]-b AS c FROM t INTO TABLE @DATA(x).",
        ] {
            assert_eq!(check(ok), None, "{ok}");
        }
        // the syntax check of the SAP trial 2025: ELSE UNASSIGN right after
        // ASSIGNING only
        assert!(check("READ TABLE itab ASSIGNING <fs> INDEX 1 ELSE UNASSIGN.").is_some());
        assert!(check("READ TABLE itab INTO wa ELSE UNASSIGN INDEX 1.").is_some());
    }

    /// Additions of internal table statements and others, by SAP's keyword
    /// documentation (2026-12-26).
    #[test]
    fn additions_of_the_documentation() {
        for ok in [
            "APPEND LINES OF a FROM 1 TO 9 STEP 2 USING KEY k TO b.",
            "INSERT LINES OF a STEP 2 USING KEY ('K') INTO TABLE b.",
            "DELETE itab USING KEY k FROM 1 TO 5.",
            "t = VALUE #( ( LINES OF a FROM 1 TO 9 STEP 2 USING KEY k ) ).",
            "t = VALUE #( FOR GROUPS OF w IN a GROUP BY w-a DESCENDING WITHOUT MEMBERS ( w ) ).",
            "t = VALUE #( FOR GROUPS g OF w IN a WHERE ( a = 1 ) GROUP BY w-a ( g ) ).",
            "COLLECT wa INTO itab ASSIGNING <fs>.",
            "COLLECT wa INTO itab REFERENCE INTO DATA(r).",
            "READ TABLE itab INTO wa INDEX 1 COMPARING a+0(2) TRANSPORTING b+1(1).",
            "READ TABLE itab USING KEY k TRANSPORTING NO FIELDS WHERE a = 1.",
            "MODIFY itab INDEX 1 USING KEY k FROM wa TRANSPORTING a REFERENCE INTO r.",
            "MODIFY itab FROM wa USING KEY k TRANSPORTING a b WHERE c = 1.",
            "r = REF #( itab[ 1 ] DEFAULT r2 ).",
            "x = BIT-NOT BIT-NOT y.",
            "IF NOT NOT a = b.",
            "WHILE a < 5 VARY f FROM s-a NEXT s-b RANGE s.",
            "ADD s-a FROM 1 TO 3 GIVING r RANGE s.",
            "NODES n TYPE ztab.",
            "CONVERT KEY OF zi_x FROM TEMPORARY pre TO DATA(k).",
            "COMMIT ENTITIES BEGIN RESPONSE OF zi_x FAILED DATA(f) REPORTED DATA(r).",
            "COMMIT ENTITIES RESPONSES FAILED DATA(f).",
            "COMMIT ENTITIES END.",
            "CLASS-METHODS calc FOR SCALAR FUNCTION /abc/func.",
            "SELECT a FROM t ORDER BY a INTO TABLE @DATA(x) UP TO 10 ROWS OFFSET 5.",
            "SELECT a FROM t ORDER BY b, connection INTO TABLE @DATA(x).",
            "SELECT connection FROM t INTO TABLE @DATA(x).",
            "s = |{ a PAD = '0'}, { `b`}|.",
            "SUBMIT z WITH s IN gt AND RETURN.",
            // the syntax check of the SAP trial 2025 (2026-12-26)
            "INSERT t FROM ( SELECT * FROM u ORDER BY a UP TO 5 ROWS ).",
            "MODIFY t FROM ( SELECT * FROM u ORDER BY a UP TO 5 ROWS OFFSET 2 ).",
            "OPEN CURSOR @c FOR SELECT a FROM t ORDER BY a UP TO 5 ROWS.",
            "SELECT a FROM t WHERE b IN ( SELECT b FROM u ORDER BY b ) INTO TABLE @x.",
            "SELECT a FROM t WHERE b = ( SELECT b FROM u ORDER BY b UP TO 1 ROWS ) INTO TABLE @x.",
            "SELECT a FROM t WHERE EXISTS ( SELECT b FROM u GROUP BY b ORDER BY b UP TO 1 ROWS OFFSET 1 ) INTO TABLE @x.",
            "APPEND LINES OF a STEP 2 FROM 1 TO 9 TO b.",
            "APPEND LINES OF a TO 9 FROM 1 TO b.",
            "APPEND LINES OF a USING KEY k FROM 1 STEP 2 TO b.",
            "READ TABLE itab USING KEY k INTO wa WHERE a = 1.",
            "READ TABLE itab ASSIGNING <fs> ELSE UNASSIGN USING KEY k WHERE a = 1.",
            "SELECT a FROM t INTO TABLE @x UP TO 1 ROWS CONNECTION (con).",
            "SELECT a FROM t ORDER BY a INTO TABLE @x OFFSET 1 CONNECTION (con) UP TO 1 ROWS BYPASSING BUFFER.",
            "SELECT a FROM t INTO TABLE @x UP TO 9 ROWS PACKAGE SIZE 5 CONNECTION (con).",
            "SELECT a FROM t INTO TABLE @x UP TO 1 ROWS CONNECTION (con) WHERE a = 1 ORDER BY a.",
            "SELECT MAX( a ) FROM t INTO @x CONNECTION (con) WHERE a = 1.",
            "SELECT SINGLE MAX( a ), b FROM t INTO @x CONNECTION (con) WHERE a = 1.",
            "SELECT SINGLE a FROM t WHERE a = 1 INTO @x CONNECTION (con) BYPASSING BUFFER.",
            r"LOOP AT m-a\_b[ wa WHERE c = 1 AND d = 2 ] INTO wb.",
            r"LOOP AT s-m-a\_b[ m-a[ 1 ] USING KEY k WHERE c = 1 ] ASSIGNING <fs>.",
            r"t = VALUE #( FOR w IN m-a\_b[ wa WHERE c = 1 ] ( w ) ).",
            r"INSERT VALUE #( c = 1 ) INTO TABLE m-a\_b[ m-a[ 1 ] ].",
            r"INSERT LINES OF t INTO TABLE m-a\_b[ wa ].",
            r"DELETE m-a\_b[ wa WHERE c > 2 ].",
            r"DELETE TABLE m-a\_b[ wa ] FROM wb.",
            r"MODIFY m-a\_b[ wa USING KEY k ] FROM wb TRANSPORTING c.",
            r"MODIFY TABLE m-a\_b[ wa ] FROM wb.",
            r"CLEAR m-a\_b[ wa ].",
            r"m-a\_b[ wa ]-c = 1.",
            "DATA t TYPE TABLE OF s WITH KEY a b VALUE IS INITIAL.",
            "DATA t TYPE SORTED TABLE OF s WITH UNIQUE KEY a WITH NON-UNIQUE SORTED KEY k COMPONENTS b VALUE IS INITIAL.",
            "DATA t TYPE TABLE OF s WITH KEY a VALUE IS INITIAL WITH HEADER LINE.",
            "DATA t LIKE TABLE OF s VALUE IS INITIAL.",
            "DATA t TYPE RANGE OF s VALUE IS INITIAL WITH HEADER LINE.",
            "TYPES t TYPE STANDARD TABLE OF s WITH NON-UNIQUE KEY is value.",
        ] {
            assert_eq!(check(ok), None, "{ok}");
        }
        for wrong in [
            // the table range follows the table
            "REPLACE ALL OCCURRENCES OF 'a' IN TABLE t WITH 'b' FROM 1 TO 2.",
            "REPLACE ALL OCCURRENCES OF 'a' IN s FROM 1 TO 2 WITH 'b'.",
            // WHERE takes no transport options but NO FIELDS
            "READ TABLE itab INTO wa COMPARING a WHERE b = 1.",
            "READ TABLE itab INTO wa TRANSPORTING a WHERE b = 1.",
            "READ TABLE itab INTO wa BINARY SEARCH WHERE b = 1.",
            // one result, and none for several lines
            "MODIFY itab FROM wa ASSIGNING <fs> REFERENCE INTO r.",
            "MODIFY itab FROM wa TRANSPORTING a WHERE b = 1 ASSIGNING <fs>.",
            // a lookup table takes no DISCARDING DUPLICATES
            "t = CORRESPONDING #( t FROM w USING a = b DISCARDING DUPLICATES ).",
            // sel IN takes a table, no expression
            "SUBMIT z WITH s IN VALUE #( ( sign = 'I' ) ) AND RETURN.",
            // rows of a subquery only after ORDER BY, the offset after UP TO
            "SELECT a FROM t WHERE b IN ( SELECT b FROM u UP TO 5 ROWS ) INTO TABLE @x.",
            "SELECT a FROM t WHERE b IN ( SELECT b FROM u ORDER BY b OFFSET 1 ) INTO TABLE @x.",
            "INSERT t FROM ( SELECT * FROM u WHERE a = 1 UP TO 5 ROWS ).",
            "INSERT t FROM ( SELECT * FROM u ORDER BY a OFFSET 2 ).",
            // the target before WHERE, which is last
            "READ TABLE itab WHERE a = 1 INTO wa.",
            "READ TABLE itab WHERE a = 1 TRANSPORTING NO FIELDS.",
            "READ TABLE itab INTO wa WHERE a = 1 USING KEY k.",
            "READ TABLE itab USING KEY k WHERE a = 1.",
            "LOOP AT itab INTO wa WHERE a = 1 STEP 2.",
            // the additions of LINES OF, and one line without them
            "APPEND LINES OF a FROM 1 TO 3.",
            "APPEND LINES OF a STEP 2 STEP 2 TO b.",
            "APPEND wa STEP 2 TO b.",
            "APPEND LINES OF a TO b ASSIGNING <fs>.",
            // statements without mesh paths
            r"SORT m-a\_b[ wa ].",
            r"APPEND wb TO m-a\_b[ wa ].",
            r"DELETE m-a\_b[ wa ] WHERE c = 1.",
            r"INSERT wb INTO TABLE m-a\_b[ wa WHERE c = 1 ].",
            r"x = m-a\_b[ wa WHERE c = 1 ].",
        ] {
            assert!(check(wrong).is_some(), "{wrong}");
        }
    }

    /// Statements abaplint accepts and the syntax check of the SAP trial
    /// 2025 rejects, with names declared, next to the valid forms.
    #[test]
    fn sap_rejects_beyond_abaplint() {
        for ok in [
            // a field named like a word of the statement is an operand
            "PERFORM f USING using CHANGING CHANGING lv.",
            "PERFORM f TABLES lt USING lv CHANGING lv USING lv.",
            "INSERT lv table INTO fg.",
            "SELECT-OPTIONS foo-bar FOR foo-uname.",
            "SHIFT s LEFT DELETING LEADING ' ' IN CHARACTER MODE.",
            "SHIFT s RIGHT BY 2 PLACES CIRCULAR.",
            "WRITE /5(10) lv.",
            "WRITE AT /pos(len) lv.",
            "WRITE / lv.",
            "WRITE c10(5).",
            "ULINE /5(20).",
            "ULINE AT (20).",
            r"x = mesh-node1\_assoc2[ mesh-node1[ 1 ] k = 1 ]\_assoc3[ ]-col.",
        ] {
            assert_eq!(check(ok), None, "{ok}");
        }
        for bad in [
            // A component name was expected after "-".
            "IF foo- = 2.",
            "lv = ls-.",
            "MODIFY t000 FROM TABLE lt-[].",
            // Invalid syntax for a table row selection.
            "lv = lt[ lv tabix = 1 ]-index.",
            // ".", "RESPECTING BLANKS", ... expected after "INTO".
            "CONCATENATE a into INTO b.",
            // "field" expected after "USING" (or "CHANGING").
            "PERFORM f USING changing CHANGING lv.",
            "PERFORM f USING lv lv CHANGING.",
            // Unable to interpret "USING".
            "PERFORM f TABLES using USING lv CHANGING lv.",
            // "field" expected after "FOR", a field named FOR too.
            "SET HANDLER o->h o FOR.",
            "SET HANDLER o->h for FOR o.",
            // "." expected after "RIGHT".
            "SHIFT s RIGHT DELETING LEADING ' '.",
            "SHIFT s DELETING LEADING ' '.",
            "SHIFT s IN CHARACTER MODE LEFT DELETING LEADING ' '.",
            // Unable to interpret "LV": a position that is no literal needs AT.
            "WRITE lv lv.",
            "ULINE c10(5).",
            "ULINE AT(20).",
            // Arithmetic calculation not permitted here.
            "WRITE lv /.",
        ] {
            assert!(check(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn long_statements_do_not_overflow_the_stack() {
        let parts = vec!["`x`"; 2000].join(" && ");
        assert_eq!(check(&format!("lv = {parts}.")), None);
        // the operand is missing at the period
        assert_eq!(check(&format!("lv = {parts} &&.")), Some(4002));
    }

    #[test]
    fn mutants_do_not() {
        for (bad, at) in [
            // FOR can name a field
            ("ALIASES foo FOR FOR zif_bar~foo.", 4),
            ("ADD 2 TO.", 3),
            ("ALIASES foo zif_bar~foo.", 2),
        ] {
            assert_eq!(check(bad), Some(at), "{bad}");
        }
    }
}
