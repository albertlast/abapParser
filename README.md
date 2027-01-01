# abapParser

An ABAP parser and analysis library written in Rust, with bindings for Node.js and Python, a command line tool and an MCP server for language models.
The goal is to answer structured questions about ABAP code, so tools don't have to half-parse it ad hoc, and language models get facts instead of guessing from raw code:

- **Structure and symbols**: classes, methods, forms, function modules, signatures, data and types
- **Database access**: which tables and fields are read or written, Open SQL and native SQL
- **Call graph**: CALL FUNCTION, method calls, PERFORM, INCLUDE, SUBMIT, across objects
- **Logic**: conditions, assignments, data flow, and what each procedure writes from which inputs and tables, followed through calls, SUBMIT, ABAP memory and files
- **CDS views**: data sources, joins, associations, and the fields each element is made of

Includes, referenced objects, dictionary types and SAP standard code that are missing locally are fetched from the SAP system through the ADT REST API. Results come as JSON or as a compact text for language models.

```sh
npm install abap-parser     # Node.js 24+, prebuilt for Windows x64, macOS, Linux x64/arm64
pip install abap-parser           # Python 3.9+, wheels for the same platforms
```

The command line tool `abap` is attached to each [GitHub release](https://github.com/albertlast/abapParser/releases). See [Usage](#usage).

## Status

| Milestone                                                             | State                                          |
| --------------------------------------------------------------------- | ---------------------------------------------- |
| 1. Workspace, corpus, abaplint oracle                                 | done                                           |
| 2. Lexer, statement splitting, chain expansion, statement kinds       | done                                           |
| 3. Declarations + structures → symbols API, Node/Python bindings      | done                                           |
| 4. Open SQL → DB access API                                           | done                                           |
| 5. Source providers (abapGit folders, ADT) + call graph               | done                                           |
| 6. Expressions, control flow, data flow → logic API                   | done                                           |
| 6b. Native SQL (HANA SQL, SQLScript) for EXEC SQL and AMDP            | done                                           |
| 7. Dictionary types (structures, data elements)                       | done, through ADT instead of a HANA connection |
| 8. Tested against a real SAP system (ABAP Cloud Developer Trial 2025) | done                                           |
| 9. MCP server and compact text for language models                    | done                                           |
| 10. CDS data definitions                                              | done                                           |
| 11. BAdIs, enhancements, customer exits                               | done                                           |
| 12. Parallel loading from SAP systems, cached lookups                 | done                                           |
| 13. ABAP releases per statement, syntax errors                        | done                                           |

Results against [abaplint](https://github.com/abaplint/abaplint), the reference implementation:

The corpus is 4,103 files from twenty-two open source projects (MIT/Apache-2.0), three of them classic HR code and four that their CI checks with abaplint against an older ABAP release, see [tests/corpus](tests/corpus/README.md):

- **Tokens:** identical in all files.
- **Statement boundaries:** identical in 99.9% of the files, macro expansion included.
- **Statement kinds:** 99.93% of 552,428 statements classified the same. Most of the rest are statements abaplint cannot parse, or macros defined twice, where we follow the ABAP documentation and abaplint does not.
- **abaplint statement test cases:** all 4,893 classified the same; cases for the ABAP Cloud language versions are left out.
- **Symbols:** identical to abaplint's file information in every compared category across 4,040 files, but for one method of the open-abap dialect with a parameter named `table` after `TYPE any`, which an SAP system rejects: classes, interfaces, methods, parameters, attributes, aliases, implemented interfaces, forms, implementations. Files where abaplint itself fails to parse a statement are skipped.

- **Database access:** for 1,619 of the corpus's 1,621 database statements, tables, INTO targets, joins and FOR ALL ENTRIES are identical to abaplint. The others are `MODIFY lt_x FROM ls_x` in a loop, which abaplint takes for a database statement, and a second work area `*dbtab`. Over abaplint's 1,761 SQL test cases, 99.6% or more agree per category. The remaining differences are intended: joins inside a join count too, a second work area `*dbtab` is the table `dbtab`, and `PROVIDED BY schema` is not a table.

- **Call graph:** each corpus is loaded through the folder provider. 98.1% of 110,214 method calls get a receiver class; most of the rest are SAP standard types that are not in the sources. Every call into a class of the same corpus resolves to an existing method, inherited and interface methods included, unless the class inherits from an SAP standard class; those calls are marked `hierarchy_incomplete`.

- **Data references:** abaplint's syntax check resolves every variable a statement reads or writes. In the 3,558 files whose objects pass that check (295k references), we find 99.90% of abaplint's references, and 98.0% of ours are also abaplint's. Most of the rest are names abaplint cannot resolve, like constants from SAP includes missing in the corpus. abaplint's conventions are translated before comparing, see `crates/abap-syntax/tests/refs_diff.rs`. For example, in `lo->attr = x` abaplint writes `lo`, while we read `lo` and write `attr`.

- **Native SQL:** abaplint does not parse HANA SQL, so AMDP methods are checked against their own declarations instead. ABAP requires every table, view and AMDP method that an AMDP body uses to be listed after `USING`. In all 33 AMDP methods of the corpus, the tables and AMDP calls the parser finds are exactly the 35 entries of their `USING` lists.

- **CDS:** all 47 data definitions of the corpus are read with their kind and name; 312 of 342 view elements get the fields they are made of, the other 30 are constants. The names of the elements were compared with SAP's dictionary for all data definitions of the ABAP trial: apart from the fields of extensions and of aspects, which other objects define, none is missing.
- **CDS syntax:** no syntax error is reported in the corpus's 47 data definitions, in the 12,798 data definitions of the SAP ABAP Cloud Developer Trial 2025 (kept locally, not in the repository), or in abaplint's 355 valid CDS test cases apart from 8 that the trial rejects (`crates/abap-syntax/tests/cds_grammar.rs`). 986 standard views of the trial changed by one token went through its syntax check: of the 821 that SAP reports as syntax errors, 809 are reported here, and none of the 70 that SAP accepts; the other 12 are annotation values that SAP checks against the annotation definitions.
- **SQLScript syntax:** no syntax error is reported in the 33 AMDP methods of the corpus nor in the 601 AMDP methods of 266 standard classes of the SAP ABAP Cloud Developer Trial 2025 (kept locally, not in the repository; `crates/abap-syntax/tests/sqlscript_grammar.rs`), neither by the grammar nor by the rules of USING. 41 bodies on the trial's flight tables and 55 probes the trial accepts, changed by one token (dropped, doubled, swapped, replaced), went through its syntax check: of the 1,055 that SAP's HANA reports as syntax errors, all are reported here, and none of the 138 it accepts; of the 38 it rejects for semantic reasons only `CARDINALITY()` without its argument, for the number of arguments. Of 66 probes of the grammar, 65 are decided as SAP does; a built-in function with a named argument, `LENGTH(a => 'x')`, is not reported, as functions of the system may take them. Of 24 probes of USING, the 4 rules that need no dictionary are met, the 5 errors for objects missing after USING need it. These 1,328 cases, written for this project, are in `tests/corpus/sap-verdicts/sqlscript.json` with the verdict of SAP's syntax check on each, and `sap_verdicts` holds every one against it in CI.
- **Table variables of SQLScript:** in the 266 standard AMDP classes, 2,336 of 2,864 reads of table variables are linked to the statements that filled them; of the others 522 are parameters and 6 tables that are only declared.

Against the SAP ABAP Cloud Developer Trial 2025, through ADT: the call graph of `BAPI_USER_GET_DETAIL` two hops deep loads 126 objects, among them dictionary types and generated lock modules, and resolves all of its 539 calls; with `--tests` it is 158 objects and 593 calls.

- **Releases:** abaplint was run once per on-premise release. Of 473,322 corpus statements, 464,622 get the release abaplint gives. 8,359 are newer syntax that abaplint also reads as older, and 338 are dated by SAP's release news instead, see [Releases](#releases); 3 differ otherwise. Of abaplint's 1,127 release-tagged test cases that apply on premise, 1,125 are met; the other two are `MERGE INTO`, which needs a release after 8.16, newer than the releases known here (the SAP ABAP Cloud Developer Trial 2025 does not know it either).
- **Syntax errors:** all of abaplint's 268 cases that are invalid at every release are reported. Reported are also two errors SAP's documentation describes: `MESSAGE ID` with a method call, and `GET PERMISSIONS` with `FROM` after `ONLY GLOBAL` or without it for instances. Six cases abaplint takes for valid in newer releases are reported because the syntax check of the SAP ABAP Cloud Developer Trial 2025 rejects them too: `SELECT SINGLE` with `ORDER BY`, a SELECT list with blanks and commas mixed (`a b, c`), an alias or a list inside parentheses (`( a AS b )`), a dynamic column in an aggregate (`SUM( (name) )`). The rules of the strict modes of ABAP SQL that need no dictionary are checked as the SAP trial reports them, see [Database access](#database-access). No statement of the corpus is reported, which is all code that compiles, nor any of abaplint's valid test cases apart from 24 an SAP system rejects: a text symbol in the middle of joined literals (`'a'(001) & 'b'`), a dash without a component (`IF foo- = 2.`), SELECT lists with blanks in strict mode, and statements in strict mode with host variables without `@` (`INTO TABLE lt ... PRIVILEGED ACCESS`) or without INTO (`crates/abap-syntax/tests/syntax_errors.rs`).
- **Invalid syntax in general:** 16,332 corpus statements changed by one token (dropped, doubled or swapped), that abaplint takes for no statement, were checked: all of them are unknown to the parser or have a syntax error (`crates/abap-syntax/tests/mutations.rs`). Of the 2,080 changed statements abaplint still accepts, the parser reports 372, which the syntax check of the SAP trial rejects too, like `sy- = 0`, `SET HANDLER h FOR.` or `SELECT FROM t INTO` without FIELDS; SAP accepted none of them.
- **Older releases:** four corpora are checked by their own CI with abaplint against an older release: [abap-wasm](https://github.com/abap-wasm/abap-wasm) and [abapPGP](https://github.com/larshp/abapPGP) against 7.50, [open-abap-gui](https://github.com/open-abap/open-abap-gui) against 7.40 SP08, [abapNTLM](https://github.com/larshp/abapNTLM) against 7.40 SP02. None of their 104,389 statements in 1,391 files needs a newer release, has a syntax error or is unknown to the parser (`crates/abap-syntax/tests/checked_releases.rs`).

Statement kinds are still decided by keywords. Whether a statement is valid ABAP is decided by the grammar of its statement kind: the grammars of all 318 statement kinds of abaplint were generated from its statement matchers by `tools/gen-grammar.mjs` (MIT, see [LICENSE](LICENSE)) and are maintained here since, in `crates/abap-syntax/src/grammar`. Where SAP's ABAP keyword documentation, its ABAP cheat sheets or the syntax check of the SAP ABAP Cloud Developer Trial 2025 allow more than abaplint, the grammars follow SAP: about 25 constructs so far, like `READ TABLE ... WHERE`, `itab[ TABLE KEY ... ]`, `CALL TRANSFORMATION ... RESULT JSON` and typed literals in ABAP SQL. Where the SAP trial rejects what abaplint accepts, they follow SAP too, like a dash without a component (`sy- = 0`), `WRITE a b` without AT or `SHIFT s DELETING LEADING` without LEFT. They check for the newest release and standard ABAP; the release annotations of the rules name the on-premise release that brought a construct, and which release a statement needs is decided separately, see [Releases](#releases). The check takes about 4 µs per statement, in `abap statements` and `abap release`.

## Releases

Each statement gets the oldest on-premise release whose syntax has everything it uses, with the construct that needs it: `DATA(x) = 1.` needs 7.40 SP02 for the inline declaration, `x += 1.` 7.54 for the calculation assignment, `SELECT a, b ...` 7.40 SP05 for the comma-separated list. The releases are 7.00, 7.02, 7.40 SP02, SP05 and SP08, 7.50 to 7.58 and 8.16. Covered:

- string templates, inline declarations, constructor expressions with FOR, LET and table defaults, table expressions, built-in functions like `boolc` and `xsdbool`
- predicate method calls, `IS INSTANCE OF`, `CASE TYPE OF`, enumerated types, meshes, test seams, calculation assignments, dynamic components, `RETURN` with a value
- the strict mode of ABAP SQL (`@`, commas), SQL functions with the release of each, `FIELDS`, `UNION`, `INTERSECT`, common table expressions, `OFFSET`, path expressions, window functions, hierarchies
- operand positions that took only data objects before 7.40 SP02, like `APPEND a + 1 TO itab`
- RAP: EML statements, behavior pools, derived types like `TYPE TABLE FOR CREATE`

The releases follow abaplint's grammar. Constructs abaplint dates by a cloud release count from the on-premise release that shipped it, 7.76 from 7.54. Where we differ:

- abaplint's statement parser also reads `DATA(x)` and `FINAL(x)` as a length access of a field named `DATA` or `FINAL`, `xsdbool( )` and `boolc( )` as a method call, `struc-(name)`, and methods and built-in functions like `contains( )` as conditions of their own, as older syntax. It then gives the older release; here the construct decides. The SAP_BASIS 7.50 system rejects `ASSIGN struc-(name)` with a literal or a variable, so both need 7.57; `ref->(name)` outside ASSIGN needs 7.56; `CALL BADI badi->(name)` and `ASSIGN oref->(name)` are old.
- Built-in predicate functions like `contains( )` and `matches( )` came with the string functions of 7.02, predicate method calls (`IF lo->is_ok( )`) with 7.40 SP08.
- `MERGE` exists only in the cloud (9.17), so no on-premise release has it.
- ABAP SQL by SAP's release news, where abaplint gives an older release: `RIGHT OUTER JOIN` 7.40 SP05, the INTO clause as the last clause of SELECT 7.40 SP08, host expressions `@( ... )` 7.50.
- Constructs abaplint does not know are dated by SAP's release news of their release: AMDP (see [SQLScript syntax and versions](#sqlscript-syntax-and-versions)), `THROW cx( MESSAGE ... )` 7.50, `AMDP OPTIONS` 7.52 (`CLIENT INDEPENDENT` 7.58, `CDS SESSION CLIENT DEPENDENT` 8.16), `FILTER` with the key of the source table and a filter table 7.52, typed literals in ABAP SQL 7.55, `CORRESPONDING ... APPENDING` 7.56, `STEP` of `FOR`, `LINES OF` and `DELETE` and `ELSE UNASSIGN` after `ASSIGNING` 7.57, `CORRESPONDING ... MAPPING ... DEFAULT` and methods `FOR SCALAR FUNCTION` 7.58, `READ TABLE ... WHERE` and `itab[ TABLE KEY ... ]` 8.16. Some newer syntax of SAP's cheat sheets is not in the release news, like `CALL TRANSFORMATION ... RESULT JSON` or `SORT itab BY expr`; it gets the release of the construct around it.

The ABAP Cloud language versions, which restrict what a release allows, are not covered.

```sh
abap release zcl_orders.clas.abap --release 750    # the release the file needs, what needs more than 7.50
abap statements zcl_orders.clas.abap               # each statement with its release and syntax errors
```

`statements` gives `release` (with `id` like `v740sp05` for comparing), `hana` for SQLScript and `error` for each statement where they apply, in the CLI, the Node and Python bindings and the MCP server.

## Symbols

`symbols` returns everything defined in one source file, as JSON with this shape (abridged):

```json
{
  "schema_version": 1,
  "program": {"kind": "report", "name": "zdemo", "span": {...}},
  "classes": [{
    "name": "zcl_demo", "is_global": true, "superclass": "zcl_base",
    "interfaces": [{"name": "zif_demo", ...}],
    "methods": [{"name": "run", "visibility": "public", "is_static": false,
                 "parameters": [{"name": "iv_id", "direction": "importing",
                                 "typing": {"kind": "type", "name": "i", "text": "TYPE i"}}],
                 "raising": ["zcx_error"], ...}],
    "attributes": [...], "types": [...], "events": [...], "aliases": [...],
    "implementation": {"methods": [{"name": "run", "locals": [...], "span": {...}}]}
  }],
  "interfaces": [...], "forms": [...], "function_modules": [...],
  "modules": [...], "event_blocks": [...], "macros": [...], "includes": [...],
  "declarations": [...]
}
```

Function module signatures are read from the statement or from the generated `*"` "Local Interface" comment block.

Each declaration has its type in `data_type`, as far as the sources tell it: built-in types with length and decimals (`c(10)`, `p(8,2)`), local `TYPES` resolved (with their name kept), `LIKE` resolved through the data object it names, components included (`LIKE ls_order-name`), tables and ranges with their line type, references, and system fields. Dictionary types stay names: `matnr`, `mara`, or a column like `mara-matnr`. In a workspace, types declared in one include, like the TOP include, type the declarations of the others.
Structures declared with `BEGIN OF ... END OF` carry their `components`.
`abap schema` prints the full JSON Schema. TypeScript and Python types are generated from it.

## Database access

`db_access` lists every SELECT, INSERT, UPDATE, MODIFY, DELETE, MERGE, OPEN CURSOR and WITH, native SQL, and data clusters in tables: `EXPORT ... TO DATABASE indx(ar) ID id` (`modify`), `IMPORT ... FROM DATABASE` and `IMPORT DIRECTORY` (`select`), `DELETE FROM DATABASE` (`delete`), with area, ID and parameters in `cluster`, the exported data in `source`, the imported data in `target`. For each one it reports:

- the tables, with alias and role (main, join, subquery, CTE, internal table)
- the SELECT list, with the columns each element reads, aggregates and aliases
- joins with their ON conditions, and WHERE and HAVING comparisons
- GROUP BY and ORDER BY
- the INTO/APPENDING target, or the source and SET assignments of DML
- the ABAP data the statement reads (`host_variables`): `@lv_x`, the operands of `@( ... )` and the host variables of the classic syntax
- the strict mode of ABAP SQL the statement is checked in (`strict_mode`), see below
- FOR ALL ENTRIES, UP TO, SINGLE, DISTINCT, set operations, the CLIENT, BYPASSING BUFFER and CONNECTION options, and dynamic parts
- the processing block it is in: method and class, form, function module, module, event

Classic and strict syntax are both supported. As SAP documents it, a statement that uses an ABAP SQL feature of 7.40 SP05 or later is checked in the strict mode of the newest such release, `strict_mode` like `"7.40 SP05"` or `"7.50"`; without one it is classic and `strict_mode` is absent. Among the features are `@` before host variables, comma-separated lists, SQL expressions like `CASE` or `CAST`, `USING CLIENT`, `RIGHT OUTER JOIN`, INTO as the last clause (7.40 SP08), `FIELDS`, `UNION` and host expressions (7.50). In classic syntax a name without a table on the right of a comparison is a host variable; in strict mode it is a column. The syntax check reports the rules of strict mode that need no dictionary, as the SAP ABAP Cloud Developer Trial 2025 reports them: lists separated by commas in the SELECT list, after GROUP BY, ORDER BY and SET; `@` before the targets of INTO and APPENDING, the work area of INSERT, UPDATE, MODIFY and DELETE, the operands of UP TO, OFFSET and PACKAGE SIZE, the table of FOR ALL ENTRIES and components like `wa-field`; and no SELECT without INTO. A plain name like `lv` without `@` is not reported, since only the dictionary tells whether the table has such a column.

Column references are resolved to tables through their aliases. For a dynamic table name like `(c_tabname)`, the value is resolved when it is a literal, `('ZTAB')`, or a constant of the same file. A value holding a whole FROM clause, like `'mara AS m INNER JOIN marc AS c ON ...'`, gives each of its tables: the first in `resolved`, the joined ones as further tables with the same operand. `logic` also resolves a variable: from the literals assigned to it on the way to the statement (`lv_from = '...'`, `MOVE`, `&&` and `CONCATENATE` of literals), one table or FROM clause for each value it can have; `abap db` has no data flow and resolves constants only.

Of a statement with UNION, INTERSECT or EXCEPT, `fields`, `where_text`, `group_by` and `having` are those of the first query. Each further query is in `branches`, with its `operator` (`union`, `union all`, `intersect`, ...), tables, fields and conditions, and in `depth` how many parentheses deeper than the first it is. `tables`, `joins` and `conditions` hold those of all queries.

```json
{
  "operation": "select", "statement": "Select",
  "tables": [{"name": "vbak", "alias": "a", "role": "main"}, {"name": "vbap", "alias": "b", "role": "join"}],
  "fields": [{"text": "a~vbeln", "columns": [{"name": "vbeln", "qualifier": "a", "table": "vbak"}]}],
  "joins": [{"kind": "inner", "table": {...}, "on": [...]}],
  "conditions": [{"left": "a~erdat", "operator": ">=", "right": "@lv_date",
                  "columns": [{"name": "erdat", "qualifier": "a", "table": "vbak"}]}],
  "target": {"targets": ["@DATA(lt_items)"], "kind": "table", "appending": false, "corresponding": false},
  "block": {"kind": "method", "name": "read_items", "class": "zcl_orders"},
  "span": {...}
}
```

### Native SQL

Native SQL is HANA SQL: the statements between `EXEC SQL` and `ENDEXEC`, and the SQLScript bodies of AMDP methods (`METHOD ... BY DATABASE PROCEDURE|FUNCTION FOR HDB LANGUAGE SQLSCRIPT`). It has its own parser. Each statement becomes one database access, with the same details as Open SQL:

- tables, joins, conditions, the SELECT list, GROUP BY, ORDER BY, SET of UPDATE and MERGE
- the target: a table variable (`lt_rows = SELECT ...`), `SELECT ... INTO var`, `RETURN SELECT ...` of a table function, or `INTO :wa` of EXEC SQL
- `host_variables`: the `:name` variables read, which are the ABAP host variables of EXEC SQL, or the parameters and table variables of an AMDP
- `filled_by` of a table variable read (`:lt` in `tables`): where the statements start that may have filled it before in the same method, so a read leads to the tables it came from: `lt = SELECT ...`, `INSERT INTO :lt`, `:lt.INSERT( ... )`, `lt.col[1] = ...`, `lt = :other`, `lt = UNNEST( ... )` and outputs of CALL. Branches of IF each start from what came before, what a loop fills reaches its statements again, an exit handler's fill reaches nothing after it. Which arguments of a CALL are outputs comes from the signature when the AMDP method is in the same file; otherwise from the prefix of a named parameter as SAP's naming guidelines have it (`it_`, `iv_`, `is_`, `i_` import, `et_`, `ev_`, `e_`, `rt_`, `r_` export, `ct_`, `c_` change), else outputs are names (`et => lt`), and a `:name` not used as a table before may be filled. Empty for parameters and tables only declared; the whole lineage is left to downstream tools.

Supported are:

- SELECT with WITH, joins, subqueries, set operations, TOP and LIMIT
- table variables in FROM (role `internal_table`), table functions and the hierarchy functions
- INSERT, UPDATE, DELETE, UPSERT, REPLACE, MERGE, TRUNCATE and CALL
- the operators of table variables: `:lt.INSERT`, `:lt.DELETE`, `:lt.UPDATE` and cells `lt.col[i] = ...`
- `APPLY_FILTER(table, :filter)` (`dynamic`) and the calculation engine operators like `CE_COLUMN_TABLE("T")`
- dynamic SQL: `EXEC` and `EXECUTE IMMEDIATE` are `dynamic`, a statement written as a literal is taken apart, `INTO` gives the target
- cursors
- the SQLScript blocks IF, WHILE, FOR, LOOP, BEGIN ... END and exit handlers, followed to find the statements inside them

Names in quotes keep their case. In AMDP bodies `"` quotes names; in EXEC SQL it starts an ABAP comment.

AMDP methods have more information in other APIs:

- In symbols, the method implementation lists the AMDP kind, language, OPTIONS and USING.
- In calls, calls of other AMDP methods (`CALL "ZCL_X=>M"( ... )`) and their table functions in FROM are method calls.

Not covered: dynamic SQL in a variable (`EXEC :lv_sql`) is a `dynamic` access with its text.

The body of an AMDP method is lexed in its own language up to its `ENDMETHOD`: `||` of SQLScript is no string template of ABAP, `"` no ABAP comment.

### SQLScript syntax and versions

The SQLScript of AMDP methods has a grammar of its own (`crates/abap-syntax/src/grammar/sqlscript.rs`), written from SAP's SQLScript Reference and SQL Reference Guide for SAP HANA 2.0 SPS 08 and held against the syntax check of the SAP ABAP Cloud Developer Trial 2025, which hands the body to its SAP HANA 2.0 SPS 08 (revision 87). A syntax error is reported on the statement of the body, with where in the file: ``does not match the SQLScript grammar at 25:20 `FRM` ``. The arguments of functions with keywords among them, like `TRIM(BOTH ' ' FROM a)` or `SUBSTR_REGEXPR(p IN s GROUP 1)`, are taken as balanced parentheses; `CAST`, `EXTRACT`, the ordered aggregates and windows of OVER are checked. As HANA does, declarations come first in a block, IF and WHILE take predicates, functions and cursor attributes but no bare values, and built-in functions take arguments unless they have none.

The rules of USING that SAP's AMDP check applies and that need no dictionary are checked too: each object after USING must be used in the body (`The user declaration for the object ... is not needed`), in quotes only in upper case, and an AMDP method called (`"ZCL_X=>M"`) must be after USING. Whether a name without one is a dictionary object or one of HANA, like `m_tables`, only the dictionary knows; that is not reported.

`statements` and `release` give each statement of a SQLScript body the SAP HANA version it needs in `hana` (`HANA 2.0 SPS 03`, id `hana2sps03`), by SAP's "What's New in the SAP HANA Platform 2.0" for SPS 00 to 08: the built-in functions each SPS brought, like `JSON_VALUE` and the hierarchy functions (SPS 00), `XMLTABLE` (SPS 02) or `HEXTONUM` (SPS 04); `MAP_MERGE` (SPS 00), the INSERT and DELETE operators of table variables (SPS 01), inserting a table variable and `::CURRENT_LINE_NUMBER` (SPS 02); `BOOLEAN`, declarations with LIKE and ROW, INTO and USING of dynamic SQL, `SELECT INTO ... DEFAULT`, BETWEEN in IF and WHILE, `:lt.SEARCH`, `MAP_REDUCE` and updatable cursors (SPS 03). Without one, SAP HANA 1.0 has it all. The ABAP side of AMDP has releases as other statements: AMDP procedures 7.40 SP05, AMDP functions and `FOR TABLE FUNCTION` 7.50, the macros `$ABAP.schema` 7.51 and `$ABAP.type` 7.52, `OPTIONS DETERMINISTIC` of scalar functions 7.53, `FOR SQL SERVICE` 8.16.

## CDS views

`cds` reads a CDS data definition (DDL source): view entities, classic views with their SQL view name, projection views, table functions with their implementing AMDP method, abstract and custom entities, hierarchies and extensions. It gives the data sources with their joins, the associations and compositions with their targets, the parameters, WHERE, GROUP BY and HAVING, and for each element the fields it is made of, with aliases resolved to the data source.

Of a view with UNION, EXCEPT or INTERSECT, `elements`, `where_text`, `group_by_text` and `having_text` are those of the first select. Each further select is in `branches`, with its `operator` (`union`, `union all`, `except`, `intersect`), its own sources, elements and conditions, and in `depth` how many parentheses deeper than the first it is: `a except ( b except c )` is not `a except b except c`. `sources` has the data sources of all selects.

```
VIEW I_Country (SQL view IFICOUNTRY) 'Country/Region'  " 25-41
  needs 7.40 SP08 (annotation array or object)
  from T005
  association _Text[0..*] to I_COUNTRYTEXT on $projection.Country = _Text.Country
    key Country = T005.LAND1
    CountryThreeLetterISOCode = T005.INTCA3
    _Text = association
```

Each definition has the release it needs (`release`) and a syntax error if there is one (`error`, with its position):

- **Syntax:** the grammar of CDS was generated from abaplint's CDS parser by `tools/gen-grammar.mjs --cds` and is maintained in `crates/abap-syntax/src/grammar/cds.rs`, following SAP's ABAP keyword documentation and the syntax check of the SAP ABAP Cloud Developer Trial 2025 where abaplint accepts more: SAP's reserved words are no names (`key`, `count`, `group` ...), names and annotation names have SAP's characters, a namespace name has no blanks (`/DMO/I_Travel`), only the `$` names and session variables SAP documents, and keywords in upper case, lower case or capitalized (`Select`, not `seLect`).
- **View entities and DDIC-based views** have different rules, as SAP documents and its syntax check reports: in a view entity an alias needs `AS`, parameters are `$parameters.p`, not `:p`, and annotations come before an element, not after it (`@<`); a DDIC-based view takes typed literals like `abap.char'X'` only as the operand of CAST.
- **Releases:** each construct gets the on-premise release whose CDS release news introduce it: parameters and `EXTEND VIEW` 7.40 SP08, table functions and `$session` 7.50, CROSS JOIN 7.51, hierarchies and abstract entities 7.53, projection views, custom entities and ROOT 7.54, view entities 7.55, UNION, DISTINCT and typed literals in view entities and `PROVIDER CONTRACT` 7.56, `ELSE NULL` and transient view entities 7.57, cardinality in words like `MANY TO ONE` 7.58, table entities, aspects and writable entities 8.16, and the built-in functions by the release that brought each.

Annotations are checked for their syntax only; their names and values are checked by SAP against the annotation definitions, like `@AbapCatalog.sqlViewName`, which DDIC-based views need and view entities must not have. Names of data sources and fields are not checked either.

Data definitions are objects `DDLS:NAME`: from abapGit `.ddls.asddls` files or from an SAP system. A SELECT from a CDS view names the view as its table; `logic` across objects tells the database tables behind it, see [Tables behind views](#tables-behind-views), and `cds` of the view what each of its elements is made of.

```sh
abap cds zi_country.ddls.asddls --text
abap fetch DDLS:I_COUNTRY --adt-url https://sap:44300
```

## Calls and sources

`calls` lists the calls of one source:

- method calls, functional and `CALL METHOD`
- constructors, from `NEW` and `CREATE OBJECT`
- `CALL FUNCTION`, `PERFORM`, `SUBMIT`, transactions, `CALL TRANSFORMATION` and `INCLUDE`
- `CALL BADI`, and customer exits: `CALL CUSTOMER-FUNCTION '001'` in program SAPMV45A calls `EXIT_SAPMV45A_001`
- screens of the program, `CALL SCREEN 100`, `SET SCREEN 200` and `LEAVE TO SCREEN 300` (kind `screen`, the number with four digits)

In `call_graph`, the flow logic of a program's screens calls its dialog modules: `MODULE status_0100` in `PROCESS BEFORE OUTPUT` of screen 0100 is a call of kind `module` from the block `screen 0100`, with the event and additions like `AT EXIT-COMMAND` or `ON REQUEST` in `options`, also after `FIELD`. A screen call resolves when the program has the screen, a selection screen (`SELECTION-SCREEN BEGIN OF SCREEN 500`, 1000 for PARAMETERS outside of one) included; a module call when the program defines the module. Screens come from folders only: abapGit keeps them in `DYNPROS` of `.prog.xml` and `.fugr.xml`, the flow logic there or in files of its own, `zprog.prog.screen_0100.abap`; ADT does not give them. An include analyzed without its main program does not know its screens.

Each call has its processing block, receiver, target class, options like `DESTINATION` or `IN UPDATE TASK`, and a `dynamic` flag. Calls of function modules, methods, forms and constructors have their `arguments` in the order written: the section (`exporting`, `importing`, `changing`, `receiving`, `tables`, `using`, `exceptions`), the parameter, or the `position` where it is not named, the operand as written in `value`, and in `constant` the value of a literal or of a constant of the source, like `0006` for `infty = c_infty`. A host can thus apply its own knowledge of what a function module does with its arguments.

A database statement that reads a CDS table function runs its AMDP method: across objects (`graph`, `logic`), an ABAP SQL statement whose data source is a table function, or a CDS view that reads one, through further views too, has a call of that method with the option `TABLE FUNCTION`, and `through` lists the CDS entities on the way, like `["ZI_SALES", "ZTF_SALES"]`. Logic then gives the tables the method reads at that statement, `SFLIGHT (via CL_AMDP_TABLE_FUNC_IMPL->dbfunc_01)`. The data definitions are looked up by the names of the data sources, once each, among the dictionary lookups (`dictionary` bounds them) and only for names the follow patterns allow. An SAP system is asked which of the data sources of a source are CDS entities with one query of DDLDEPENDENCY through the data preview (50 names each), and only those get a request for their data definition; folders answer from their files. DDIC-based views and table functions may be named otherwise than their data definition (the entity `CDSFRWK_TF_FLIGHT_DETAILS` of `CDS_TF_FLIGHT_DETAILS`): that query gives the data definition, folders the entity each `.ddls.asddls` file defines. Where the data preview is not allowed, each name is asked by itself. Receiver types come from declarations, parameters, attributes and inline `DATA(x) = NEW ...` or `x = NEW #( )`. References inside structures are followed, `ls_node-idref->get( )` or `lr_node->idref->get( )`, with local types and dictionary structures. Data elements typed as a reference, `io_id TYPE zid_ref`, lead to their class or interface. Chains like `zcl_factory=>get( )->run( )` are typed through returning parameters. Dynamic names written as literals, `('CL_X')=>('METH')`, count as static.

`call_graph` follows calls across objects. It loads them from source providers:

| Provider       | Reads                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| folders        | abapGit layout (`zcl_x.clas.abap`, `zcl_x.clas.locals_imp.abap`, `zgrp.fugr.z_fm.abap`, `#ns#name` namespaces) or plain `name.abap` files; dictionary types from `name.tabl.xml`, `name.dtel.xml`, `name.doma.xml` and `name.ttyp.xml`; type groups from `name.type.abap`; dictionary views from `name.view.xml`; signatures of function modules whose source has none, like generated table maintenance, from `group.fugr.xml`; screens from `DYNPROS` and `name.prog.screen_0100.abap`; BAdIs from `.enhs.xml`, `.enho.xml`, `.sxsd.xml` and `.sxci.xml`; enhancement code from `.enho.<hash>.abap`                                                                                 |
| SAP system     | ADT REST API: programs, includes, classes and their local parts, interfaces, function groups and modules, dictionary structures, tables and data elements. A function module's group is found through the repository search, a generated lock module's group (`ENQUEUE_x`) through its lock object. Uses the operating system's certificate store, so corporate CAs work                                                                                                                                                                                                                                                                                                              |
| cache          | sources fetched from the SAP system, one folder per system and client (named after the URL without its scheme, port and path included, and the client: `sap_44300-100`; another URL to the same system, like one through a local proxy on another port, starts an empty folder), which objects the system does not have (`.missing` files, so names tried as a class or interface are asked once), under `lookups/` the answers about them: enhancements, implementations, subclasses, BAdIs, and under `adt/` the ADT discovery and the system components, so a second run asks the system nothing it has answered before. Delete the folder to see changes made in the system since |
| fetch function | sources of the host program: a function called with objects like `CLAS:ZCL_X/implementations`, returning the source or nothing, e.g. from the host's own ADT client or cache. Node.js and Python, see [Usage](#usage); in Rust a `FnProvider`                                                                                                                                                                                                                                                                                                                                                                                                                                         |

Folders are asked first, then the fetch function, then the SAP system. Up to 8 objects, class parts or includes are loaded at once; an SAP system answers each request on its own, so most of the time is waiting. Includes are expanded. Types of other classes are loaded when needed, for example the superclass of an inherited method or the interface of a returned reference. Each call is marked `resolved` when its target exists. Objects that no provider had are listed in `missing`.

An unresolved call says why in `unresolved`:

| Reason                 | Meaning                                                                                    |
| ---------------------- | ------------------------------------------------------------------------------------------ |
| `dynamic`              | the target is known only at runtime                                                        |
| `unknown_type`         | the class or interface of the receiver is not known                                        |
| `missing`              | no source provider has the target                                                          |
| `lookup_failed`        | loading the target failed, see `errors`                                                    |
| `hierarchy_incomplete` | the method is not in the class, which inherits from or implements types not in the sources |
| `not_followed`         | the target does not match the follow patterns                                              |
| `limit`                | the maximum number of objects was reached                                                  |
| `cancelled`            | the analysis was cancelled                                                                 |
| `not_loaded`           | a transaction or transformation, which is not analyzed                                     |

Errors of the source providers are listed in `errors`, each with a `code` (`auth`, `http`, `network`, `io`, `other`), the `object` or lookup it was for, the `cause` as text, the HTTP `status`, and whether trying again may succeed (`retryable`: network failures, HTTP 408, 429 and 5xx). Errors of the `fetch` and `query` functions of Node.js and Python get their code from what they carry, see the Node.js and Python sections below.

Requests to the SAP system go through the proxy of `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY` (the first set, also in lower case), except for the hosts in `NO_PROXY`. `--proxy http://proxy:8080` (`adt.proxy` in Node.js and Python) uses that proxy for every host instead, `--no-proxy` (`proxy: false`) connects directly. A network error names the proxy it went through and where it came from, without user and password, like `CONNECT proxy failed: proxy server did not respond (through the proxy http://proxy:8080 from HTTPS_PROXY; ...)`. HTTP and HTTPS proxies are supported, SOCKS and the proxy of the Windows settings are not.

Following calls into SAP standard code can take long. The follow options load only objects whose names match patterns, like `Z*` or a custom namespace `/ABC/*`, leave out others, and stop after a number of objects; the objects given are always loaded. Objects not loaded are listed in `skipped` with the reason (`not_followed`, `limit` or `cancelled`), not in `missing`, and logic leaves out what they do. The limit counts each object looked for, also those no source has, level by level from the roots; the note says how many were found and how many more were not loaded. Dictionary lookups while typing (data elements, domains, structures, table types) and the CDS data definitions of data sources are not objects: `dictionary` (`--dictionary <n>`) bounds them, 0 switches them off; types not looked up stay names, and the note `dictionary: ...` says how many were not made. Test classes of classes (`CLAS:ZCL_X/testclasses`) are not loaded, also not of the classes given, as test code does not run in production; `tests` (`--tests`) loads them. Logic looks up the dictionary types the declarations of a level's objects name several at once, through `fetch` of Node.js and Python too. A progress function is called after each object with how many were loaded, how much work is queued, the object, its kind and the outcome (`loaded`, `cached` from the disk cache, `missing`, `error`); `--progress` writes the same to stderr. An analysis can be cancelled: it then finishes with what it has. Logic also stops analyzing: the procedures it did not get to are left out, and the note `cancelled: n procedures were not analyzed` counts them.

```sh
abap graph CLAS:ZCL_ORDERS --src ./src --depth 2
abap logic CLAS:ZCL_ORDERS --adt-url https://sap:44300 --depth 2 --follow 'Z*' --follow '/ABC/*' --skip 'ZTEST*' --limit 500 --progress
ABAP_ADT_USER=me ABAP_ADT_PASSWORD=... abap graph PROG:ZREPORT --adt-url https://sap:44300 --client 100 --cache ~/.cache/abap
abap fetch CLAS:ZCL_ORDERS/implementations --adt-url https://sap:44300 --client 100
```

```js
const graph = abap.callGraph(
  ["CLAS:ZCL_ORDERS"],
  {
    src: ["./src"],
    adt: {url: "https://sap:44300", user, password, client: "100"},
    cache: ".abap-cache",
  },
  2,
);
```

The ADT provider only reads. It is tested against the mock server below, and by hand against the SAP ABAP Cloud Developer Trial (SAP_BASIS 816) and an ERP on SAP_BASIS 750.

Systems differ in what ADT offers. The provider reads the system's ADT discovery once and uses only what it lists. Data preview queries the system rejects are sent again through the table preview, as single-table queries. A lookup a system cannot do is reported in `notes` of the result; the analysis goes on without it. So is one the system answers with an error, like HTTP 500 or a missing authorization. Neither is kept in the cache: the next run asks again. A query the system refuses is asked once per run, not for each object. On SAP_BASIS 750, for example, ADT cannot read the code of enhancement implementations, so enhancements are left out there. `ABAP_ADT_LOG=1` writes every request to stderr, with the SQL of data preview queries but never credentials, to see what a system answers.

### BAdIs

Which classes a BAdI runs is not in the calling code, so the providers look it up:

| Kind                        | Called with                                                                                                             | Runs                                                                                                                       |
| --------------------------- | ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| BAdI of an enhancement spot | `GET BADI lo_badi.` `CALL BADI lo_badi->check( ).`                                                                      | the classes of its active implementations, else its fallback class                                                         |
| classic BAdI                | `cl_exithandler=>get_instance( CHANGING instance = lo_exit )`, then `lo_exit->check( )` on its interface `IF_EX_<name>` | the classes of its active implementations, else its default implementation; with a BAdI it was migrated to, that one's too |

A `CALL BADI` gets the BAdI in `badi` and its interface in `class`, and the classes that run in `implementations`: those of the active implementations, else the fallback class. A call of a method of a classic BAdI's interface (`IF_EX_<name>`) has them too, and so has `cl_exithandler=>get_instance` with the name of the BAdI as a literal or constant in `exit_name`; the interface is looked up, since not every one is named `IF_EX_<name>`. The call graph loads the classes that run, and `logic` follows the call into them, up to 10 like other interface calls. Classes that implement the interface but are not active implementations, like the adapter class `CL_EX_<name>` of a classic BAdI, are left out. An SAP system answers from the BAdI tables (BADI_MAIN and BADI_IMPL; SXS_INTER, SXS_ATTR, SXC_CLASS and SXC_ATTR) through the data preview, folders from the abapGit files, the host of the Node.js and Python packages through its `query` function. Filters are not evaluated: every active implementation counts. Business transaction events (`OPEN_FI_PERFORM_...`) are not followed: which function modules run is customizing.

### Enhancements

Enhancement implementations add code to programs, function modules and classes without changing them: at an `ENHANCEMENT-POINT`, in place of an `ENHANCEMENT-SECTION`, or implicitly at the begin or end of a form, function module, method or include. When an object is loaded, this code is put where it runs, so calls, database access and logic see it like code of the object; `INCLUDE`s in it are loaded too. It goes on the line of its position, written on one line without comments, so the rows of the rest of the source stay the same. The call graph lists each enhancement implementation applied as a unit `ENHO:<name>` with where its code came from.

An SAP system names the enhancements of a program in its index of enhancement includes (ENHINCINX, through the data preview); their code comes from ADT. That is one more query per object loaded, about 0.1 s; with `--cache` it is asked once, and also "none" is kept. Implementations switched off by the switch framework are left out, except at static points, which hold declarations. Folders give the `.enho.<hash>.abap` files abapGit writes for each position. A `query` function of the host answers the same tables (ENHINCINX, and TFDIR for the programs of function modules), and `fetch` gives the code as `ENHO:<name>`; it should give active implementations only. Not handled: enhancements of function module parameters, and class enhancements (pre-, post- and overwrite methods, added attributes).

### Testing without an SAP system

`abap mock-adt` serves folders of ABAP code like an SAP system does through ADT. It covers:

- programs and includes
- classes with their includes, interfaces, function groups and modules
- the repository search that finds a function module's group
- the where-used list of an interface, a POST that needs the CSRF token and the session cookie handed out with it

With `--release 750` it acts like an ERP on SAP_BASIS 750, as measured on one:

- the discovery and component list of that system: no collection for tables, lock objects or the code of enhancement implementations
- data elements only in XML version 1, otherwise HTTP 406; structures, but no tables
- the data preview, free-form and per table: it answers the queries the provider sends from the class relations, BAdIs and enhancements of the folders. Like 7.50, it rejects long strings such as `ENHINCINX-FULL_NAME` in `WHERE` and lines over 255 characters.

Dictionary objects come as the abapGit XML of the folders, which the analysis reads like the formats of a system. Without `--release` the mock serves sources only, as above.

Requests need basic authentication, and with `--client` only that client is accepted. The logon comes from `ABAP_ADT_USER` and `ABAP_ADT_PASSWORD`, or is `DEVELOPER`/`mock`, so a client started with the same environment logs on. Your own projects can use it to test code that loads ABAP from a system: keep part of the code locally and let the rest come over ADT.

```sh
abap mock-adt --src ./abap-src --port 50000
ABAP_ADT_USER=DEVELOPER ABAP_ADT_PASSWORD=mock abap graph CLAS:ZCL_ORDERS --src ./local --adt-url http://127.0.0.1:50000 --cache ./.abap-cache
```

In Rust it is `abap_source::MockAdtServer`. Bind it to port 0 for a free port; `requests()` lists what was asked for. `crates/abap-analysis/tests/adt_mock.rs` uses it: one class is local, the classes it uses come over ADT into the cache, and a second run reads them from the cache. Another test builds a call graph over the 7.50 mock and checks that it is the one of the folder, with one note about enhancements.

## Logic

`logic` describes each method, form, function module, dialog module and event block of a source:

- **Steps:** the statements, nested along IF, CASE, LOOP, DO, WHILE and TRY. ELSEIF, ELSE, CATCH and CLEANUP follow their IF or TRY. The WHENs of a CASE are its children.
- **Conditions:** parsed into a tree of AND, OR, NOT, comparisons, `IS INITIAL`/`BOUND`/`ASSIGNED`/`INSTANCE OF`, `IN` and `BETWEEN`. Operands are classified as literal (with its value), data, call, constructor or arithmetic. A WHEN becomes `operand = value OR ...`. A condition that reads no data has its value in `constant`: comparisons of literals, of `abap_true`, `abap_false` and `space`, and of constants with such a value declared in the program, its classes and interfaces (`lcl=>c_max`) or the procedure (`1 = 0`, `abap_true = abap_false`, `c_debug = 'X'`), `IS INITIAL` of them, and AND, OR and NOT whose value they decide (`p = abap_false AND 1 = 2`). Data of the procedure with the same name hides a constant.
- **Guards:** every condition that holds when a step runs, outermost first. ELSE and ELSEIF get the earlier conditions negated. Statements after `CHECK c` are guarded by `c`. Statements after `IF c. RETURN. ENDIF.` are guarded by `NOT c`. The same goes for every other way to leave a block (EXIT, CONTINUE, RAISE, LEAVE, ...) and for a CASE with a branch that leaves. Where the statements go on in one of several cases, the guard has the conditions in `any`, and at least one of them holds: after `CASE x. WHEN 'A'. ... WHEN 'B'. ... WHEN OTHERS. RETURN. ENDCASE.` it is `x = 'A' OR x = 'B'`, and after `IF a. IF b. RETURN. ENDIF. ENDIF.` it is `NOT ( a ) OR NOT ( b )`. There is no guard for a RETURN in a loop before the statement, nor for one in a TRY block whose CATCH goes on. A guard on `sy-subrc` names in `subrc` the statements that may have set the value it checks, so `IF sy-subrc = 0` after a READ TABLE and `IF sy-subrc <> 0` after a later call inside it are two different checks. A guard whose condition reads no data says in `constant` whether it always holds or never does: a step with a guard `constant: false`, like those inside `IF 1 = 0`, never runs, and what it reads and writes, database tables included, can be left out.
- **`sy-subrc`:** statements that set it write it: READ TABLE, LOOP, the internal table and database statements, CALL FUNCTION, CREATE OBJECT, AUTHORITY-CHECK, FIND, REPLACE, CONCATENATE, SPLIT, IMPORT, GET PARAMETER, the dataset statements, COMMIT WORK and others, as SAP documents each; ASSIGN only when dynamic or of a table expression. Every method call sets it to 0 when the method is called, so the call is where the value comes from; a PERFORM may set it. These writes are `implicit`.
- **System fields:** each is its own data object, `sy-subrc`, `sy-tabix`, not a component of `sy`, with scope `system` and its type in `data_type`: kind, length, decimals and data element, like `c`, 12, `SYST_UNAME` for `sy-uname`. The 171 fields and their types are those of the structure SYST in an SAP system (SAP_BASIS 816). Fields the runtime sets, like `sy-datum`, `sy-uzeit`, `sy-uname` or `sy-mandt`, are reads of scope `system`, not inputs of an effect: callers do not pass them. Fields that statements set come from those statements, as SAP documents each: `sy-tabix` from READ TABLE, LOOP AT, APPEND and COLLECT, `sy-index` from DO and WHILE, `sy-dbcnt` from the database statements, FETCH and EXEC SQL, `sy-fdpos` from SEARCH and the comparisons CO, CN, CA, NA, CS, NS, CP and NP, `sy-tfill` and `sy-tleng` from DESCRIBE TABLE and LOOP AT, the message fields from MESSAGE, and may be from a `CALL FUNCTION` or method call with `EXCEPTIONS` (a `MESSAGE ... RAISING` in the called procedure sets them in the caller handling the exception); the position in a list, `sy-colno`, `sy-linno` and `sy-pagno`, may be from the output statements WRITE, ULINE, SKIP, NEW-LINE, NEW-PAGE, POSITION, RESERVE and BACK, `sy-lisel` from READ LINE, `sy-linsz` and `sy-linct` from NEW-PAGE with LINE-SIZE and LINE-COUNT, `sy-title` from SET TITLEBAR, `sy-macol` and `sy-marow` from SET MARGIN. So `lv_count = sy-dbcnt` after a SELECT depends on what the SELECT read. After a loop its counter is again the value from before the loop, as SAP documents for `sy-tabix` of LOOP AT and `sy-index` of DO and WHILE, also when the loop is left with EXIT; LOOP AT sets `sy-subrc` when the loop ends, not when it starts, so in the loop `sy-subrc` comes from before it. The fields of list events and of PAI (`sy-lisel`, `sy-ucomm`, `sy-cucol`, ...) are set when the event starts: in its block they come from its entry. System fields set by statements are no effects.
- **Types:** each read and write has the type of what it accesses in `data_type`, components and table expressions included (`ls_row-name`, `lt_rows[ 1 ]-id`). Inline declarations get the type of what the statement puts there: `DATA(x) = 'abc'` is `c(3)`, a string template `string`, `NEW zcl( )` and `CAST zcl( )` a reference, `REF #( x )` a reference to `x`, `VALUE ty( )`, `CONV ty( )`, `COND ty( )` and the like `ty`, `FILTER #( itab ... )` the table's type, table expressions `itab[ ... ]` the line, a built-in function its result as SAP documents it (`lines( )` is `i`, `xsdbool( )` `c(1)` typed `xsdboolean`, `boolc( )` and the string functions `string`, `abs( x )` and `ipow( base = x ... )` the type of `x`, `nmax( )` and `nmin( )` the calculation type of their arguments, `sqrt( )`, `sin( )` and the other floating point functions `decfloat34` for a decimal floating point argument and else `f`, `round( )` and `rescale( )` `decfloat34`), an arithmetic expression its calculation type (`decfloat34`, `f` with `f` or `**`, `p` of length 8, `int8` or `i`; `d`, `t` and `x` count as `i`, `c`, `n` and `string` as `p`), `abap_true` and `abap_false` `c(1)` typed `abap_bool`, `space` `c(1)`; a method its RETURNING type, through chains too (`CAST zcl( lo )->get( )-id`, `zcl=>create( )->run( )`), and attributes and types of classes and interfaces (`lo->mv_x`, `zcl=>gc_max`, `TYPE zcl=>ty_s`), inherited ones and aliases included: of classes in the source, and in a workspace of every class it can load, SAP's through ADT too; a data reference its line's components (`lr->name`); `LOOP AT` and `READ TABLE ... INTO DATA(x)` and `ASSIGNING FIELD-SYMBOL(<x>)` the line of the table, also of a table given as an expression (`LOOP AT CAST zcl( lo )->mt_rows`), `REFERENCE INTO` a reference to it; `SELECT ... INTO @DATA(x)` the table (`*`) or column (`mara-matnr`) selected, `INTO TABLE` a table of it, `COUNT(*)` `int8`; `FROM @itab` the line of the internal table, `INTO NEW @DATA(r)` a reference to what is selected, `INTO (@DATA(a), @DATA(b))` each its column; `CATCH ... INTO DATA(x)` a reference to the exception class, `WHEN TYPE zcl INTO DATA(x)` of `CASE TYPE OF` a reference to the class; `FIND ... MATCH COUNT DATA(n)` `i`, `RESULTS DATA(r)` `match_result_tab` (`match_result` without `ALL OCCURRENCES`), `SUBMATCHES` `string`; `ASSIGN x TO FIELD-SYMBOL(<x>)` the type of `x` (`CASTING TYPE t` `t`), `SPLIT ... INTO DATA(a)` and `INTO TABLE DATA(t)` strings (byte strings `IN BYTE MODE`), `APPEND`, `INSERT` and `COLLECT ... ASSIGNING` and `REFERENCE INTO` the line of the table or a reference to it; inline declarations in method arguments the type of their parameter (`IMPORTING ev = DATA(x)`, `RECEIVING`), in a workspace those of `CALL FUNCTION 'Z_FM' IMPORTING ev = DATA(x)` too. `COND #( )` and `SWITCH #( )` have the type of their first `THEN` operand. The local names of constructor expressions are typed too, in conditions like `ASSERT REDUCE ...` as well: `FOR x IN itab` the line, `FOR i = 0` and `LET x = ...` the value, `INDEX INTO i` `i`, `INIT x = VALUE #( )` of REDUCE the type of the REDUCE, `VALUE #( itab[ ... ] OPTIONAL )` and `DEFAULT` the line. Groups: `LOOP AT ... GROUP BY key INTO DATA(group)` and `FOR GROUPS group OF ...` give the group the type of its key, a structure for `( name = ... )` whose components are typed (`GROUP SIZE` and `GROUP INDEX` `i`), `REFERENCE INTO` a reference to it; `LOOP AT GROUP group` and `FOR m IN GROUP group` give the members the line of the grouped table, also for a representative without group key. The parameters of an event handler have the types of the event's parameters, `sender` is a reference to the class or interface of the event. BDEF derived types of RAP are types: `TYPE TABLE FOR CREATE zi_x` a table named so whose line is the structure `structure for create zi_x`, `TYPE STRUCTURE FOR ...`, `REQUEST FOR ...` and `RESPONSE FOR ...` structures; their components are known only to the ABAP compiler. Handler methods of behavior pools have them for their parameters as SAP documents: `FOR CREATE`, `UPDATE`, `DELETE`, `ACTION` and `FUNCTION` (import and result), `READ` (import, result and link) and `LOCK` (`table for key of`). Components with a start value in `BEGIN OF ... END OF` have their declared type. On the ABAP cheat sheets 64.3% of the 3,947 inline declarations get a type file by file, 68.2% as a workspace over the folder (`tests/types_corpus.rs` keeps it from falling), 95.0% with the SAP ABAP Cloud Developer Trial connected for SAP's classes, table types and type groups (measured for 0.5.0). Most of the rest are tables the code never declares and components of RAP derived types.

In a workspace, dictionary types and type groups outside the source type data too: the line of a table type (`LOOP AT lt INTO DATA(x)` over a `string_table` gives `string`, from `TTYP:STRING_TABLE`; on systems whose ADT has no table types, like SAP_BASIS 7.50, from the table DD40L through the data preview), and the types of type groups, like `abap_compdescr_tab` of the type group `ABAP` with its components. A type belongs to the type groups its name starts with, up to five characters before a `_`, as SAP's naming rules require; those that do not exist are not reported as missing. These lookups only add types, so when one fails, for example because the system answers HTTP 406 or 500, it is a note in `notes` (`table types: 2 lookups failed, their types stay names (first: ...)`), not an error. Lengths given by constants, `TYPE c LENGTH abap_max_comp_name_ln`, take the constant's value. A data element has its built-in type, `TYPE xubname` is `c(12)` with `XUBNAME` in `data_element`: ADT gives the type of the domain with the data element, abapGit keeps it in the domain (`.doma.xml`). A data element typed as a reference is that reference. A dictionary structure or table is a `structure` with its name, and its components have their types, those of included structures too (`ls_order-amount` of a `CURR` column is `p`); `LIKE bapiret2-message` of old code and of function module signatures takes the column's type. Failed data element and domain lookups are notes as well. Other dictionary types stay names.

- **Reads and writes:** each data object a statement reads, writes or changes in place (`APPEND ... TO itab`), with its position and scope: local, parameter, attribute, global (declared at program level, in event blocks or dialog modules, also inline like `DATA(x)`) or other. `AT SELECTION-SCREEN` and `GET` have local data, as in ABAP. Each component is an entry of its own: `ls_sum-total = ls_item-net + ls_item-tax` reads `ls_item-net` and `ls_item-tax`, both with the `name` `ls_item` and the component in `path`. An operand used twice in a statement is listed once. The data flow and the effects are per data object, not per component.
- **Field symbols and references:** a write through `<fs>` or `lr->` is a write of the data they point to. That is the data bound to them on the way to the statement, by `ASSIGN`, `LOOP AT ... ASSIGNING`, `READ TABLE ... REFERENCE INTO`, `GET REFERENCE OF`, `REF #( )`, or a call returning a reference. Such accesses name the field symbol or reference in `through`. Binding a field symbol to a table does not change the table. A write through a reference parameter is a write of what the caller passed: `set( lr )` changes what `lr` points to, `touch( lo )` changes `lo->mv_x` when `touch` writes `io->mv_x`.
- **Database tables:** each step lists the tables it reads, and the table that INSERT, UPDATE, MODIFY, DELETE or MERGE writes. Open SQL and native SQL are both covered, and also tables read without SQL: by the logical database at `GET pernr`, by `HR_READ_INFOTYPE` and the macros of PNP, written by `HR_INFOTYPE_OPERATION`, and data clusters; `abap db` lists only the database statements, see [Database access and logic together](#database-access-and-logic-together).
- **Data flow:** each read lists the steps whose writes may provide its value, and whether the value may come from before the procedure. Computed by reaching definitions over the control flow graph, which is also part of the output.
- **Calls:** a call into a procedure that is in the sources is followed. The calling step then also reads and writes what the called procedure does: attributes, global data and database tables. These accesses name the procedure in `via`. Attributes are renamed for the caller: through `lo->run( )` the attribute `mv_x` becomes `lo->mv_x`, through `zcl_x=>run( )` it becomes `zcl_x=>mv_x`. Arguments are matched to parameters by name, by position for PERFORM, and the single unnamed argument to the first importing parameter. Each value a call writes, into an argument, the receiving variable or through the called procedure, carries in `depends` what it depends on there: the caller's data passed to the parameters it uses, data read there, tables read there. A call through an interface is followed into each implementation, if there are no more than 10, and a call of an abstract method into the subclasses implementing it. Calls through aliases resolve to the interface method. A dynamic call like `CALL METHOD (lv_name)` or `CALL FUNCTION lv_fm` is followed into the names its operand can have on the way to the call, from literals assigned to it and from constants; the operand then counts as an input of what the call writes.
- **Effects:** every parameter, attribute, global, database table or external store the procedure writes, directly or through calls. Each effect lists the inputs and tables the written values depend on, through assignments and through the conditions that decide them, and the procedures it is written through.
- **Calls not followed:** effects are complete only as far as calls were followed. `not_followed` lists the targets of a procedure's own calls that were not, with the calling steps and the reason: another object beyond the depth (`depth`), not in the sources (`missing`), a name or class only known at runtime (`dynamic`, `unknown_type`), left out by the follow patterns or the limit, more than 10 implementations (`too_many`), or a transaction, transformation or screen (`not_loaded`). `incomplete_through` lists the procedures it calls that have such calls themselves, at any level, or that call back to it. When both are absent, the effects are complete, apart from redefinitions in subclasses beyond the depth. In the compact text these are the lines `calls not followed`, and `no effects` stands only where every call was followed.
- **External stores:** data kept outside the program is handled like a table, named with its kind: ABAP memory (`EXPORT/IMPORT ... MEMORY ID`, `memory:ZORDERS`), SAP memory (`SET/GET PARAMETER ID`, `parameter:VKO`), files (`TRANSFER`, `READ/DELETE DATASET`, `file:/tmp/out.csv`), shared buffers and shared memory. Data clusters in tables (`EXPORT ... TO DATABASE indx(ar)`) are accesses of that table, as in the database accesses. So a value exported by one program and imported by another connects the tables before and after.
- **Locks:** a lock module sets or releases an SAP lock, named after its lock object: `CALL FUNCTION 'ENQUEUE_EZ_ORDER'` writes `lock:EZ_ORDER`, `DEQUEUE_EZ_ORDER` deletes it, `DEQUEUE_ALL` deletes `lock:*`. Any `ENQUEUE_x` and `DEQUEUE_x` is the lock module of the lock object `x`, also in a namespace (`ENQUEUE_/ABC/ELOCK`), except the lock service's own `ENQUEUE_READ`, `ENQUEUE_READ_LOG`, `ENQUEUE_REPORT`, `ENQUEUE_ARRAY` and `DEQUEUE_ARRAY`, the only ones of that name an SAP system does not generate. The generated modules are not followed, so what they do inside is not a table write of the caller.
- **HR infotypes:** the database table of an infotype comes from the system's customizing, T777D, asked once and only for programs that use infotypes. Where it is not known, as in folders, the table follows the number of the infotype: personnel planning (1000 to 1999 and 5000 to 5999) is in `HRPnnnn`, recruitment (4000 to 4999) in `PBnnnn`, personnel administration and time management (0000 to 0999, 2000 to 2999) in `PAnnnn`, for applicants `PBnnnn`; time events, infotype 2011, are in `TEVEN`. Customer infotypes (9000 to 9999) can be either: the reader decides, `PA` for PNP and `HR_READ_INFOTYPE`, `HRP` for PCH and `RH_READ_INFTY`. `INFOTYPES nnnn` declares the program's table `pnnnn`. The logical database fills them, apart from those declared with `MODE N`: PNP at `GET PERNR` and PNPCE at `GET PERAS` those in `PA` tables, PCH at `GET OBJEC` those in `HRP` tables. `CALL FUNCTION 'HR_READ_INFOTYPE'` reads the table of its `infty` (`tclas = 'B'` for applicants), `RH_READ_INFTY` too, `RH_READ_INFTY_1001` reads `HRP1001`; the infotype as a literal or constant. `CALL FUNCTION 'HR_INFOTYPE_OPERATION'` writes the table of its `infty`, by its `operation`, a value of the domain ACTIO: `INS`, `INSS` and `COP` insert, `MOD`, `LIS9` (delimit) and `EDQ` (lock) update, `DEL` deletes, `DIS` reads; another value or one only known at runtime is a write (`modify`). The macros of PNP read and write their arguments: `RP-PROVIDE-FROM-LAST tab subty begda endda` and `RP-PROVIDE-FROM-FRST` set the header line of `tab`, `pnp-sw-found` and `pnp-sy-tabix`, and `sy-subrc` and `sy-tabix`, `RP-READ-INFOTYPE pernr infty tab begda endda` fills `tab` from `PA<infty>` and may set `sy-subrc`, `RP-SET-DATA-INTERVAL` reads its dates. Their argument positions follow SAP's description of their use, compared with their definitions (DBPNPMAC) on a 7.50 system; the definitions are not read.

```abap
FORM price USING iv_qty TYPE i CHANGING cv_price TYPE p.
  CHECK iv_qty > 0.
  IF iv_qty >= 100.
    cv_price = cv_price * '0.9'.
  ENDIF.
ENDFORM.
```

For this form, the step `cv_price = cv_price * '0.9'` has the guards `iv_qty > 0` and `iv_qty >= 100`. Its read of `cv_price` comes from the entry. The effects are `cv_price` with the inputs `cv_price` and `iv_qty`. Inputs that are constants, like `abap_true` or `zcl_x=>c_open`, are also in the `constants` of the procedure, as far as their declaration is known.

```abap
METHOD total.    " IMPORTING iv_vbeln EXPORTING ev_total
  SELECT SUM( netwr ) FROM vbap INTO @DATA(lv_sum) WHERE vbeln = @iv_vbeln.
  ev_total = lv_sum.
ENDMETHOD.
METHOD run.
  total( EXPORTING iv_vbeln = gv_vbeln IMPORTING ev_total = DATA(lv_total) ).
  IF lv_total > 100.
    write_log( |big| ).    " INSERT zlog ..., mv_count = mv_count + 1
  ENDIF.
ENDMETHOD.
```

`total` has the effect `ev_total` with the input `iv_vbeln` and the table `VBAP`. `run` has the effects `ZLOG` (scope database) and `mv_count`, both through `write_log`, and both depend on `VBAP` because the IF decides on the result of `total`.

For one source, the calls between its own procedures are followed. Through a workspace, `logic` works on a whole object: all class parts, the includes of a program or function group, and its function modules. Data declared in the TOP include is then global in every other include. A function module by itself, `FUNC:Z_FM`, is an object of its own: a form of its function group is called in the main program of the group, `form(saplzgroup)`, one hop further. Calls into other objects are followed up to `--depth` hops, default 1. `SUBMIT` runs the event blocks of the program: its tables and stores count for the caller, its own data ends with it, and what it writes depending on its selection parameters depends on the values passed with `WITH`. A call of an instance method also reaches the redefinitions of the method in subclasses, since the object may be of a subclass; `super->m( )` reaches only the superclass's method. A call of an interface method reaches the implementations. Both are followed up to 10 candidates, and subclasses are looked at up to 50; beyond that the call says too little about what runs. Global data of another object is named with that object, like `(zgroup)gv_buffer` for function group ZGROUP. A procedure calling itself, directly or through others, is followed once.

```sh
abap logic FUGR:ZORDERS --src ./src --depth 2
```

Not covered yet:

- Dynamic names computed at runtime, e.g. by concatenation or read from a table, are not followed.
- Implementations of global interfaces and subclasses of global classes come from the source folders, or from an SAP system through ADT: from the class relations (table SEOMETAREL) read through the data preview, following interfaces that include the interface, or through the `query` function of the host. Where that is not allowed, implementations come from the where-used list, whose index may be incomplete for SAP standard code, and subclasses are not found.
- A field symbol or reference stored in a structure, table or attribute is not followed.

### Tables behind views

ABAP code names the view it reads, not the tables the data comes from. `logic` of an object lists each view its steps access once, in `views`, with the database tables behind it, through further views too. The compact text begins with them:

```
view IFICOUNTRY (CDS I_COUNTRY) reads T005
view V_USR_NAME reads ADRP, USR21
```

- **CDS views:** the tables of all data sources, UNION included, and of the associations that the elements and conditions of the view use, like `_Text.CountryName`; an association a view only exposes is not read. `entity` is the CDS entity where the code names the SQL view of a DDIC-based view.
- **Path expressions:** `SELECT \_text-countryname FROM i_country` reads the target of the association too, which is among the tables of the step.
- **Views of the ABAP Dictionary** (SE11): their base tables.
- **`unknown`** names the CDS entities on the way whose tables are not known: table functions, whose AMDP method is among the calls, custom entities, and views not loaded because of the follow patterns or a limit.

Compared with the dependencies HANA records for the views of the ABAP trial: of 19,076 views without unknown parts 18,828 have the same tables, 244 lack only T000, which the system joins for the client, 4 lack another table, and none has one too many. Not included: what extensions of a view add.

The data definitions count as dictionary lookups (`dictionary` bounds them, 0 turns this off), and only those the follow patterns allow are loaded. An SAP system is asked once per level of views which names are CDS entities (DDLDEPENDENCY), and once per analysis which of the others are dictionary views (DD26S). Folders answer from `.ddls.asddls` and `.view.xml` files.

### Database access and logic together

`db` and `logic` answer different questions about tables. `db` describes the database statements written in one source: their SQL, columns, joins, conditions and targets. `logic` tells which tables a procedure reads and writes, and what flows from them. For lineage, or any list of the tables a program uses, `db` alone is not enough:

| What                                                                                                                                   | `db`               | `logic`                                          |
| -------------------------------------------------------------------------------------------------------------------------------------- | ------------------ | ------------------------------------------------ |
| Open SQL, native SQL, data clusters                                                                                                    | yes, with detail   | yes, the tables per step                         |
| reads without SQL: logical database at `GET pernr`, `HR_READ_INFOTYPE`, `RH_READ_INFTY`, PNP macros; writes of `HR_INFOTYPE_OPERATION` | no                 | yes                                              |
| tables of called procedures and objects                                                                                                | no, one source     | yes, at the calling step with `via`              |
| `FROM (lv_from)` with literals assigned to the variable                                                                                | no, constants only | yes                                              |
| statements that never run (`IF 1 = 0`)                                                                                                 | listed             | guards with `constant: false`                    |
| what a table read flows into, what a write depends on                                                                                  | no                 | `effects`, `depends`, the data flow of the steps |
| columns, joins, WHERE, INTO targets, host variables                                                                                    | yes                | no                                               |

So take the tables and their flow from `logic`, leave out steps with a guard `constant: false`, and add the column detail from `db` for the SQL steps. A `db` entry belongs to the logic step whose `span` starts where the entry's `span` starts; run `db` on the source of the procedure's `unit` when the logic is of a whole object. Table names are as written in `db` and upper case in `logic`.

## Language models (MCP)

`abap mcp` is an [MCP](https://modelcontextprotocol.io) server over stdio. It gives language models the analyses as tools, with sources from the same options as the other commands: folders, an SAP system, a cache. Loaded objects are kept for the session.

It speaks the protocol versions 2026-07-28, where every request names its version and there is no handshake, and 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05, which start with `initialize`; the client decides. Requests are worked on one after the other. One that the client cancels gets no answer, and is not started if it still waits; an analysis already running is finished, since what it loaded is kept for later questions.

| Tool                        | Answers                                                                                                                                                                                                  |
| --------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `get_source`                | source of an object with row numbers; `procedure` for one method, form or function module, or a row range                                                                                                |
| `get_symbols`               | classes, interfaces, methods with signatures, attributes, types, forms, declarations, written like ABAP; for a CDS view (`DDLS:NAME`) its sources, associations and the fields of its elements           |
| `get_call_graph`            | calls from objects with calling procedure and row, followed `depth` hops; one line per call, `detail: "full"` for JSON                                                                                   |
| `get_logic`                 | per procedure its parameters and effects: what it writes, in which statements, under which conditions, from which inputs; `procedure` for one, `detail: "full"` for every statement and the control flow |
| `get_db_access`             | Open SQL and native SQL statements, one line each; `detail: "full"` adds fields, joins, conditions                                                                                                       |
| `find_implementations`      | global classes implementing an interface; for a classic BAdI's interface the active implementations                                                                                                      |
| `find_badi_implementations` | a BAdI by name or a classic one by interface: its interface, active implementations, fallback class                                                                                                      |
| `find_subclasses`           | global classes inheriting directly from a class                                                                                                                                                          |
| `analyze_source`            | the analyses of ABAP code given as text, without a system                                                                                                                                                |

Answers are in the compact text form unless `detail: "full"` asks for JSON, and are cut at 80,000 characters with a hint to ask for less.

With Claude Code:

```sh
claude mcp add abap -e ABAP_ADT_URL=https://sap:44300 -e ABAP_ADT_CLIENT=100 \
  -e ABAP_ADT_USER=me -e ABAP_ADT_PASSWORD=... -- abap mcp --src ./src --cache ~/.cache/abap
```

Other clients take the same as JSON:

```json
{
  "mcpServers": {
    "abap": {
      "command": "abap",
      "args": ["mcp", "--src", "./src", "--cache", ".abap-cache"],
      "env": {
        "ABAP_ADT_URL": "https://sap:44300",
        "ABAP_ADT_CLIENT": "100",
        "ABAP_ADT_USER": "me",
        "ABAP_ADT_PASSWORD": "..."
      }
    }
  }
}
```

The `abap` binary is in the archives of the GitHub releases.

## Layout

```
crates/abap-lexer     tokenizer, token boundaries identical to abaplint
crates/abap-syntax    statements (splitting, chains, pragmas, macros, native SQL, kinds),
                      block structure, declaration grammars, expressions and conditions,
                      operands read and written per statement
crates/abap-model     serializable output model and its JSON Schema
crates/abap-sql       Open SQL parser; HANA SQL and SQLScript parser for EXEC SQL and AMDP;
                      CDS data definitions
crates/abap-source    source providers: folders, disk cache, SAP ADT; ADT mock server
crates/abap-analysis  symbols, database access, calls, logic, workspace and call graph,
                      compact text forms
crates/abap-cli       `abap tokens|statements|symbols|db|calls|logic|cds <file>`, `abap graph|logic|fetch <object>`, `abap mcp`, `abap mock-adt`, `abap schema`
bindings/node         Node.js package (napi-rs); npm/ builds the per-platform packages of a release
bindings/python       Python package (PyO3, maturin)
tools/                corpus extraction, abaplint oracle, type generation, release version,
                      keyword documentation lookup
tests/corpus/         test corpus, see tests/corpus/README.md
```

## Usage

```sh
cargo run -p abap-cli -- symbols zcl_demo.clas.abap
cargo run -p abap-cli -- db zcl_demo.clas.abap
cargo run -p abap-cli -- calls zcl_demo.clas.abap
cargo run -p abap-cli -- logic zcl_demo.clas.abap
cargo run -p abap-cli -- logic PROG:ZREPORT --src ./src --depth 1
cargo run -p abap-cli -- statements zprogram.prog.abap --json
cargo run -p abap-cli -- logic zcl_demo.clas.abap --text
```

### Compact text

The JSON is the complete form. For language models, and for reading, `--text` and the `text` functions of the packages give a compact form: definitions written like ABAP, one line per call or database access, and per procedure its effects with the statements writing them and the conditions they run under. A condition of several statements is written once, with the statements indented below it, effects that differ only in their names are one line, and inputs known to be constants are left out: the conditions and statements show them, and the JSON has them in `inputs` and `constants`. Rows tell where to find things. Over the corpus it is 7.1 times shorter than the JSON for symbols and 12.7 times for logic. The MCP server answers in it by default.

```
zcl_orders->save 21-27
  parameters: importing iv_id, importing iv_status, exporting ev_count
  reads tables: ZORDERS
  writes ZORDERS (database table) at 24; from iv_id, iv_status
  writes ev_count (parameter) at 25; from iv_id, sy
  statements:
       24 UPDATE zorders SET status = @iv_status WHERE id = @iv_id.  when iv_id > 0
       25 ev_count = sy-dbcnt.  when iv_id > 0
```

Node.js (`npm install abap-parser`, or from this repository `cd bindings/node && npm run build`):

```js
const abap = require("abap-parser");
const s = abap.symbols(source);
for (const c of s.classes) {
  console.log(
    c.name,
    c.methods.map((m) => m.name),
  );
}
for (const a of abap.dbAccess(source)) {
  console.log(
    a.operation,
    a.tables.map((t) => t.name),
  );
}
for (const p of abap.logic(source).procedures) {
  console.log(
    p.block.name,
    p.effects.map((e) => `${e.name} <- ${e.inputs.join(", ")}`),
  );
}
// a whole object with its includes, calls into other objects followed 1 hop
const l = abap.logicObject("PROG:ZREPORT", {src: ["./src"]}, 1);
// the same as a promise, without blocking the event loop
const graph = await abap.callGraphAsync(["CLAS:ZCL_ORDERS"], {src: ["./src"]}, 2);
// compact text, e.g. for a prompt: "symbols", "calls", "db", "logic" or "cds"
const prompt = abap.text("logic", source);
// a CDS view: sources, associations, the fields of each element
const view = abap.cds(ddlSource);
// of objects: "symbols", "logic" or "graph"
const outline = abap.objectText("symbols", ["CLAS:ZCL_ORDERS"], {src: ["./src"]});
```

Every function has an `…Async` variant. It runs on the libuv thread pool, so loading sources from an SAP system or analyzing large files does not block the event loop, and several calls run in parallel.

Sources can come from the host program: `fetch` in the options is called with each object the analysis needs and returns its source, a promise of it, or `null`. It is asked after the folders and before the SAP system, and only the `…Async` functions take it, since it runs in the JavaScript thread while the analysis waits for it; the blocking ones throw a `TypeError`.

`query` answers the lookups an SAP system answers from its tables, which otherwise come only from folders and `adt`: BAdIs, classic BAdIs, enhancements, implementations of interfaces and subclasses. It gets a query on one table, `{table, columns, where, sql}` like `{table: "BADI_IMPL", columns: ["CLASS_NAME"], where: {BADI_NAME: ["ZBADI"]}, sql: "SELECT class_name FROM badi_impl WHERE badi_name = 'ZBADI'"}`, each column of `where` having one of its values (DDLDEPENDENCY and DD26S are asked for up to 50 names at once). It returns the rows (arrays in the order of `columns`, or objects by column), or `null` when it cannot answer, which `notes` then say. The tables are BADI_MAIN, BADI_IMPL, SXS_INTER, SXS_ATTR, SXC_CLASS, SXC_ATTR, SEOMETAREL, TFDIR, ENHINCINX, T777D (the tables of HR infotypes, all rows), DDLDEPENDENCY (the data definition of a CDS entity or SQL view) and DD26S (the tables of dictionary views); `sql` can go to ADT's data preview as it is. The code of the enhancements found is asked from `fetch` as `ENHO:<name>`.

```js
const graph = await abap.callGraphAsync(
  ["CLAS:ZCL_ORDERS"],
  {
    fetch: async (reference) => myAdtClient.source(reference), // "CLAS:ZCL_ORDERS/implementations", "FUNC:Z_FM", ...
    query: async ({sql}) => myAdtClient.dataPreview(sql), // rows, or null
  },
  2,
);
```

An error the functions throw is listed in `errors` with a code from what it carries: `auth` or `http` for an HTTP `status` (also `statusCode`, `response.status`), `network` for codes like `ECONNREFUSED`, `ETIMEDOUT` or `UND_ERR_...` (`code`, `cause.code`) and a `TimeoutError`, `io` for other `E...` codes like `ENOENT`, `other` for the rest; the status 404 or 410 means not found. An answer that is no text counts as not found, and a dictionary text that cannot be read leaves the type a name; `notes` count both.

`follow` limits which objects calls are followed into, `progress` is called with `{loaded, queued, object, kind, outcome}` after each object, and an aborted `signal` stops loading; the last two only in the `…Async` functions.

```js
const controller = new AbortController();
const logic = await abap.logicObjectAsync(
  "CLAS:ZCL_ORDERS",
  {
    adt,
    follow: {include: ["Z*", "/ABC/*"], exclude: ["ZTEST*"], limit: 500},
    progress: ({loaded, queued, object, outcome}) => console.log(loaded, queued, object, outcome),
    signal: controller.signal,
  },
  2,
);
```

Python (`pip install abap-parser`, or from this repository `cd bindings/python && maturin develop --release`):

```python
import abap_parser
s = abap_parser.symbols(source)
for c in s["classes"]:
    print(c["name"], [m["name"] for m in c["methods"]])
for a in abap_parser.db_access(source):
    print(a["operation"], [t["name"] for t in a["tables"]])
for p in abap_parser.logic(source)["procedures"]:
    print(p["block"]["name"], [(e["name"], e["inputs"]) for e in p["effects"]])
lg = abap_parser.logic_object("PROG:ZREPORT", {"src": ["./src"]}, depth=1)
# in asyncio code
graph = await abap_parser.call_graph_async(["CLAS:ZCL_ORDERS"], {"src": ["./src"]}, 2)
# compact text, e.g. for a prompt
prompt = abap_parser.text("logic", source)
view = abap_parser.cds(ddl_source)
outline = abap_parser.object_text("symbols", ["CLAS:ZCL_ORDERS"], {"src": ["./src"]})
```

Every function has an `..._async` variant for asyncio, running in a worker thread. The native code releases the GIL.

`fetch` in the options gives sources of the host: a function called with each object the analysis needs, returning its source or `None`. It is asked after the folders and before the SAP system; the native code takes the GIL to call it, from worker threads, also several at once. `query` answers table lookups as in Node.js, with a dict `{"table", "columns", "where", "sql"}`, returning a list of rows or `None`. Exceptions get their code from `status`, `status_code`, an int `code` or `response.status_code` (`auth`, `http`; 404 and 410 mean not found), from `ConnectionError`, `TimeoutError` and the connection errors of requests and urllib3 (`network`), from other `OSError` (`io`), or from a string attribute `code`.

```python
graph = abap_parser.call_graph(["CLAS:ZCL_ORDERS"], {
    "fetch": lambda ref: my_cache.get(ref),
    "query": lambda q: my_adt.data_preview(q["sql"]),  # rows, or None
}, 2)
```

`follow` limits which objects calls are followed into, `progress` is called with `{"loaded": n, "queued": n, "object": "...", "kind": "...", "outcome": "..."}` after each object, and a `CancelToken` stops loading, also from another thread or the event loop.

```python
token = abap_parser.CancelToken()
logic = await abap_parser.logic_object_async("CLAS:ZCL_ORDERS", {
    "adt": adt,
    "follow": {"include": ["Z*", "/ABC/*"], "exclude": ["ZTEST*"], "limit": 500},
    "progress": lambda p: print(p["loaded"], p["queued"], p["object"], p["outcome"]),
    "cancel": token,          # token.cancel() stops loading
}, 2)
```

Rust:

```rust
let symbols = abap_analysis::symbols(source);
let file = abap_syntax::parse(source);
for s in &file.statements {
    println!("{} {}", s.kind.as_str(), file.statement_text(s));
}
```

## Development

```sh
git submodule update --init --depth 1
npm ci --prefix tools
node tools/oracle.mjs tests/corpus/golden --list tests/corpus/corpora.txt
node tools/oracle.mjs --sql-cases tests/corpus/abaplint/statements tests/corpus/golden/sql_cases.json
node tools/oracle.mjs --releases tests/corpus/golden/releases --list tests/corpus/corpora.txt
node tools/oracle.mjs --mutations tests/corpus/golden/mutations.json --list tests/corpus/corpora.txt
cargo test --release -- --nocapture             # prints the coverage reports
node tools/gen-types.mjs                          # after changing crates/abap-model
node tools/sapdoc.mjs ABAPMODIFY_ITAB_SHORTREF    # syntax lookup in the ABAP Keyword Documentation
npm run --prefix tools format                     # Markdown, JavaScript, JSON with prettier, as CI checks
```

### Benchmark

`crates/abap-analysis/examples/bench.rs` times each stage over the test corpus, best of three runs: every file through parse, symbols, calls, database access and logic on one thread, then per corpus the call graph and the logic of each object through the folder provider. `tools/bench.mjs` builds it for several versions, each in a git worktree under `target/bench/`, runs them on this checkout's corpus one after the other and prints a table:

```sh
cargo run --release -p abap-analysis --example bench     # this checkout
node tools/bench.mjs v0.7.1 .                            # a release against this checkout
```

On the corpus of 3,314 files and 703k lines (Windows 11, one thread for the files):

| stage         | 0.3.0    | 0.4.0    | 0.5.0    | 0.5.1    | 0.6.0    | 0.7.0    |
| ------------- | -------- | -------- | -------- | -------- | -------- | -------- |
| parse         | 527 ms   | 537 ms   | 537 ms   | 536 ms   | 530 ms   | 542 ms   |
| statements    |          |          |          |          | 1,335 ms | 2,990 ms |
| symbols       | 655 ms   | 665 ms   | 700 ms   | 697 ms   | 690 ms   | 675 ms   |
| calls         | 998 ms   | 1,009 ms | 978 ms   | 981 ms   | 993 ms   | 942 ms   |
| db_access     | 740 ms   | 742 ms   | 736 ms   | 737 ms   | 744 ms   | 714 ms   |
| logic         | 3,300 ms | 3,490 ms | 3,713 ms | 2,603 ms | 2,796 ms | 2,657 ms |
| call_graph    | 632 ms   | 645 ms   | 615 ms   | 617 ms   | 644 ms   | 722 ms   |
| logic_objects |          |          | 5,595 ms | 4,394 ms | 4,915 ms | 4,815 ms |

Times differ between machines and runs by a few percent; compare versions in one run of `tools/bench.mjs`.

Prettier's settings are in `.prettierrc.json`; editors that format with prettier pick them up. `.prettierignore` leaves out the corpus, build output, the generated `types.d.ts` and the release workflow's one-line build matrix.

### Testing against an SAP system

The [ABAP Cloud Developer Trial](https://hub.docker.com/r/sapse/abap-cloud-developer-trial) runs in Docker (16 GB of memory for Docker, about 170 GB of disk). Starting it means accepting the SAP developer license:

```sh
docker run --stop-timeout 3600 -d --name a4h -h vhcala4hci -p 3200:3200 -p 3300:3300 -p 8443:8443 \
  -p 30213:30213 -p 50000:50000 -p 50001:50001 sapse/abap-cloud-developer-trial:2025 \
  -skip-limits-check -agree-to-sap-license
```

ADT is then at `http://localhost:50000`, client 001, user `DEVELOPER` with the password given on the image's page. Put them into `ABAP_ADT_URL`, `ABAP_ADT_CLIENT`, `ABAP_ADT_USER` and `ABAP_ADT_PASSWORD`, for example in a `.env` file, which git ignores. Sources fetched from the system belong into a cache under `tools/.cache/`, also ignored: SAP's code must not be committed. Stop the container with `docker stop -t 7200 a4h`, so the database has time to write its data.

### Releasing

The version is kept in the Cargo workspace; `bindings/node/package.json` follows it and the Python package reads it through maturin.

```sh
node tools/bench.mjs v0.7.1 .         # speed against the last release, for the changelog
node tools/version.mjs 0.8.0          # set it in Cargo.toml, Cargo.lock, package.json
# add a "## 0.8.0" section to CHANGELOG.md, commit, then
git tag v0.8.0 && git push origin v0.8.0
```

The tag starts `.github/workflows/release.yml`. It checks that the tag, the packages and the changelog agree, runs CI, and builds the packages:

- the native Node.js module per platform, tested where the runner can load it;
- Python wheels and the source distribution;
- the command line tool per platform.

It then publishes:

- `abap-parser` and its platform packages (`abap-parser-linux-x64-gnu` and so on) to npm through trusted publishing, with provenance;
- `abap-parser` to PyPI through trusted publishing, which needs a PyPI trusted publisher for this repository and the environment `pypi`;
- a GitHub release with the command line tool and the changelog section.

Started by hand from the Actions tab, the workflow builds and tests everything and keeps the results as artifacts, without publishing.

npm and PyPI trust the workflow through OIDC, no tokens are stored. Set up once:

- PyPI: a pending trusted publisher for the project `abap-parser`, repository `albertlast/abapParser`, workflow `release.yml`, environment `pypi`; and the environment `pypi` in the repository settings.
- npm: a trusted publisher for each of the six packages, repository `albertlast/abapParser`, workflow `release.yml`. npm sets this up only for packages that exist, so before the first release publish placeholders by hand:

  ```sh
  node bindings/node/npm/placeholders.mjs npm-placeholders
  # in each of the six folders, logged in with npm login:
  npm publish --access public
  ```

  Then in the settings of each package on npmjs.com, add the trusted publisher, and under publishing access require two-factor authentication and disallow tokens.

`schema_version` in the JSON results changes only when a result changes in a way that breaks readers. New optional fields leave it unchanged.
