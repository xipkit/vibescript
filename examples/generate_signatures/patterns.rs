use std::io::{self, Write};
use vibescript::signatures::{Rename, Replacement};

pub(super) fn generate(out: &mut impl Write, renames: &[Rename]) -> io::Result<()> {
    writeln!(
        out,
        "\n#[rustfmt::skip]\npub(crate) static PATTERNS: &[Pattern] = &["
    )?;
    for rename in renames {
        if matches!(rename.receiver.as_str(), "*" | "type") {
            continue;
        }
        let (callee, rest) = if let Some(rest) = rename.pattern.strip_prefix("$x.") {
            ("Callee::Member".to_owned(), rest)
        } else if rename.receiver == "global" {
            ("Callee::Global".to_owned(), rename.pattern.as_str())
        } else {
            let (namespace, rest) = rename.pattern.split_once('.').unwrap_or_default();
            (format!("Callee::Namespace({namespace:?})"), rest)
        };
        let args = rest
            .split_once('(')
            .and_then(|(_, args)| args.strip_suffix(')'))
            .map_or_else(|| "None".to_owned(), arg_patterns);
        let rewrite = match &rename.replacement {
            Replacement::Rewrite(template) => template_pieces(template),
            Replacement::Manual(hint) => format!("Change::Manual({hint:?})"),
            _ => return Err(io::Error::other("unsupported builtin replacement")),
        };
        let canonical = rename.canonical().map(|(namespace, name)| match namespace {
            Some(namespace) => format!("{namespace}.{name}"),
            None => name.to_owned(),
        });
        writeln!(
            out,
            "    Pattern {{ receiver: {:?}, name: {:?}, callee: {callee}, args: {args}, rewrite: {rewrite}, canonical: {canonical:?} }},",
            rename.receiver, rename.name,
        )?;
    }
    writeln!(out, "];")
}

fn arg_patterns(text: &str) -> String {
    let args: Vec<_> = text
        .split(", ")
        .filter(|arg| !arg.is_empty())
        .map(|arg| {
            if arg == "..." {
                "ArgPattern::Rest".to_owned()
            } else if let Some(name) = arg.strip_prefix('$') {
                format!("ArgPattern::Capture({name:?})")
            } else if let Some(name) = arg.strip_prefix(':') {
                format!("ArgPattern::Symbol({name:?})")
            } else if let Some((name, value)) = arg.split_once(": ") {
                let value = match value.strip_prefix('$') {
                    Some(capture) => format!("KeywordValue::Capture({capture:?})"),
                    None => format!("KeywordValue::Literal({value:?})"),
                };
                format!("ArgPattern::Keyword({name:?}, {value})")
            } else {
                format!("ArgPattern::Capture({arg:?})")
            }
        })
        .collect();
    format!("Some(&[{}])", args.join(", "))
}

fn template_pieces(template: &str) -> String {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut rest = template;
    while let Some(c) = rest.chars().next() {
        if let Some(tail) = rest.strip_prefix("...") {
            flush(&mut pieces, &mut text);
            pieces.push("TemplatePiece::Rest".to_owned());
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix('$') {
            let name = tail
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()
                .unwrap_or(tail);
            flush(&mut pieces, &mut text);
            pieces.push(if name == "x" {
                "TemplatePiece::Receiver".to_owned()
            } else {
                format!("TemplatePiece::Capture({name:?})")
            });
            rest = tail.strip_prefix(name).unwrap_or(tail);
        } else {
            text.push(c);
            rest = rest.get(c.len_utf8()..).unwrap_or_default();
        }
    }
    flush(&mut pieces, &mut text);
    format!("Change::Template(&[{}])", pieces.join(", "))
}

fn flush(pieces: &mut Vec<String>, text: &mut String) {
    if !text.is_empty() {
        pieces.push(format!("TemplatePiece::Text({text:?})"));
        text.clear();
    }
}
