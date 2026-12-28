//! The processing block every statement belongs to: method, form, function
//! module, dialog module, event block or the program itself.

use abap_model as m;
use abap_syntax::decl;
use abap_syntax::structure::{self, Block};
use abap_syntax::{File, StatementKind as K, TokenKind};

fn block_ref(kind: &str, name: String, class: Option<String>) -> m::BlockRef {
    m::BlockRef {
        kind: kind.to_string(),
        name,
        class,
    }
}

fn is_event(kind: K) -> bool {
    matches!(
        kind,
        K::StartOfSelection
            | K::EndOfSelection
            | K::Initialization
            | K::TopOfPage
            | K::EndOfPage
            | K::LoadOfProgram
            | K::AtSelectionScreen
            | K::AtLineSelection
            | K::AtUserCommand
            | K::AtPF
            | K::Get
    )
}

/// Whether what a processing block declares is its own: methods, forms and
/// function modules, and the event blocks AT SELECTION-SCREEN and GET, which
/// ABAP runs as procedures. Data declared in other event blocks and in
/// dialog modules, inline too, is global data of the program.
pub(crate) fn has_local_data(block: &m::BlockRef) -> bool {
    let event = |word: &str| {
        block
            .name
            .get(..word.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(word))
    };
    match block.kind.as_str() {
        "method" | "form" | "function_module" => true,
        "event" => event("AT SELECTION-SCREEN") || event("GET "),
        _ => false,
    }
}

/// The name an inline declaration at the token `i` gives, `x` of `DATA(x)`,
/// `FINAL(x)` or `FIELD-SYMBOL(<x>)`.
fn inline_name<'a>(file: &'a File, tokens: &[usize], i: usize) -> Option<&'a str> {
    let t = |k: usize| tokens.get(k).map(|t| &file.tokens()[*t]);
    let keyword = ["DATA", "FINAL", "FIELD-SYMBOL"]
        .iter()
        .any(|w| t(i).is_some_and(|t| t.is(w)));
    let open = t(i + 1).filter(|t| t.kind == TokenKind::ParenLeft && !t.ws_before)?;
    let name = t(i + 2).filter(|t| !t.ws_before)?;
    let close = t(i + 3)?.kind == TokenKind::ParenRight;
    (keyword && close && open.start.row == name.start.row).then_some(name.text.as_str())
}

/// The global data a source declares inline, lower case.
pub(crate) fn inline_globals(file: &File, blocks: &[Option<m::BlockRef>]) -> Vec<String> {
    let mut out = Vec::new();
    for (s, block) in file.statements.iter().zip(blocks) {
        if block.as_ref().is_none_or(has_local_data) {
            continue;
        }
        for i in 0..s.tokens.len() {
            if let Some(name) = inline_name(file, &s.tokens, i) {
                out.push(name.to_ascii_lowercase());
            }
        }
    }
    out
}

/// One entry per statement; `None` for declarative parts like class
/// definitions and for statements before any processing block.
pub fn statement_blocks(file: &File) -> Vec<Option<m::BlockRef>> {
    let n = file.statements.len();
    let mut out: Vec<Option<m::BlockRef>> = vec![None; n];
    let name = |i: usize, skip: usize| {
        decl::first_name(file, &file.statements[i], skip)
            .map(|x| x.0)
            .unwrap_or_default()
    };
    let fill = |out: &mut Vec<Option<m::BlockRef>>, b: &Block, r: m::BlockRef| {
        for slot in out.iter_mut().take(b.last() + 1).skip(b.start) {
            *slot = Some(r.clone());
        }
    };

    let blocks = structure::blocks(&file.statements);
    let mut processing: Vec<(usize, usize)> = Vec::new();
    for b in &blocks {
        let kind = file.statements[b.start].kind;
        match kind {
            K::ClassImplementation => {
                let class = name(b.start, 1);
                for c in &b.children {
                    if file.statements[c.start].kind == K::MethodImplementation {
                        fill(
                            &mut out,
                            c,
                            block_ref("method", name(c.start, 1), Some(class.clone())),
                        );
                    }
                }
            }
            K::Form => fill(&mut out, b, block_ref("form", name(b.start, 1), None)),
            K::FunctionModule => fill(
                &mut out,
                b,
                block_ref("function_module", name(b.start, 1), None),
            ),
            K::Module => fill(&mut out, b, block_ref("module", name(b.start, 1), None)),
            K::ClassDefinition | K::Interface | K::Define => {}
            _ => continue,
        }
        processing.push((b.start, b.last()));
    }

    // event blocks and the program level: everything not inside a block above
    let inside = |i: usize| processing.iter().any(|(s, e)| (*s..=*e).contains(&i));
    let mut current: Option<m::BlockRef> = None;
    for (i, (s, slot)) in file.statements.iter().zip(out.iter_mut()).enumerate() {
        if inside(i) {
            if matches!(
                s.kind,
                K::Form | K::FunctionModule | K::Module | K::ClassImplementation
            ) {
                current = None;
            }
            continue;
        }
        if is_event(s.kind) {
            let event = file.statement_text(s).trim_end_matches('.').to_string();
            current = Some(block_ref("event", event, None));
        }
        if !matches!(s.kind, K::Comment | K::Empty) {
            *slot = Some(
                current
                    .clone()
                    .unwrap_or_else(|| block_ref("program", String::new(), None)),
            );
        }
    }
    out
}
