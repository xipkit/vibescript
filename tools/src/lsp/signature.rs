//! Signature help for the call around the cursor.

use super::catalog::Catalog;
use super::docs::builtin_docs;
use super::document::SignatureHelp;
use super::hover::{param_labels, params_text};
use super::text::{character_index, mask_code, word_char};
use vibescript::tooling::{ItemKind, Outline, ParameterKind};

/// The argument at the cursor, before binding it to a declaration.
pub(super) struct Argument {
    pub(super) index: usize,
    keyword: Option<String>,
}

/// Signature help for the innermost call around the cursor on its line, or
/// for a paren-less `assert`. User functions from the last compiled version
/// of the document come first, then documented global builtins.
pub(crate) fn help<S: AsRef<str>>(
    catalog: &Catalog,
    compiled: Option<&Outline>,
    lines: &[S],
    line: i64,
    character: i64,
) -> Option<SignatureHelp> {
    let (callee, active) = enclosing_call(catalog, lines, line, character)
        .or_else(|| parenless_call(lines, line, character))?;
    if let Some(compiled) = compiled {
        let declaration = compiled.items.iter().find(|item| {
            matches!(item.kind, ItemKind::Function | ItemKind::Alias) && item.name == callee
        });
        if let Some(item) = declaration {
            let function = item.function.as_ref();
            let mut label = format!("{}({})", item.name, params_text(function));
            if let Some(result) = function.and_then(|f| f.return_type.as_ref()) {
                label.push_str(" -> ");
                label.push_str(result);
            }
            let keyword_index = active.keyword.as_ref().and_then(|name| {
                function?.params.iter().position(|param| match param.kind {
                    ParameterKind::Keyword => param.name == *name,
                    ParameterKind::KeywordRest => true,
                    _ => false,
                })
            });
            return Some(response(
                label,
                param_labels(function),
                keyword_index.unwrap_or(active.index),
            ));
        }
    }
    let entry = builtin_docs().get(&callee)?;
    if !catalog.is_function(&callee) {
        return None;
    }
    let label = entry.signature.replace('`', "");
    let (labels, index) = labels_from_signature(&label, &active);
    Some(response(label, labels, index))
}

fn response(label: String, parameters: Vec<String>, active: usize) -> SignatureHelp {
    let active = active.min(parameters.len().saturating_sub(1));
    SignatureHelp {
        label,
        parameters,
        active_parameter: u32::try_from(active).unwrap_or(u32::MAX),
    }
}

/// The innermost unclosed call before the cursor on its line and the
/// argument at the cursor. Instance methods have no signature to offer.
pub(super) fn enclosing_call<S: AsRef<str>>(
    catalog: &Catalog,
    lines: &[S],
    line: i64,
    character: i64,
) -> Option<(String, Argument)> {
    let text = usize::try_from(line)
        .ok()
        .and_then(|line| lines.get(line))?
        .as_ref();
    let chars: Vec<char> = text.chars().collect();
    let cursor = character_index(text, character).min(chars.len());
    let masked = mask_code(chars.get(..cursor)?);
    let mut parens = 0;
    for (index, c) in masked.iter().enumerate().rev() {
        match c {
            ')' => parens += 1,
            '(' if parens > 0 => parens -= 1,
            '(' => {
                let mut end = index;
                while end > 0 && matches!(chars.get(end - 1), Some(' ' | '\t')) {
                    end -= 1;
                }
                let mut start = end;
                while start > 0 && chars.get(start - 1).is_some_and(|c| word_char(*c)) {
                    start -= 1;
                }
                if start == end {
                    return None;
                }
                let name: String = chars.get(start..end)?.iter().collect();
                let active = active_argument(masked.get(index + 1..)?);
                if start > 0 && chars.get(start - 1) == Some(&'.') {
                    let receiver_end = start - 1;
                    let mut receiver_start = receiver_end;
                    while receiver_start > 0
                        && chars.get(receiver_start - 1).is_some_and(|c| word_char(*c))
                    {
                        receiver_start -= 1;
                    }
                    let receiver: String =
                        chars.get(receiver_start..receiver_end)?.iter().collect();
                    if receiver.is_empty()
                        || !catalog.is_namespace(&receiver)
                        || (receiver_start > 0 && chars.get(receiver_start - 1) == Some(&'.'))
                    {
                        return None;
                    }
                    return Some((format!("{receiver}.{name}"), active));
                }
                return Some((name, active));
            }
            _ => (),
        }
    }
    None
}

/// The paren-less statement form of the builtins the parser accepts without
/// parentheses (`assert cond, msg`).
pub(super) fn parenless_call<S: AsRef<str>>(
    lines: &[S],
    line: i64,
    character: i64,
) -> Option<(String, Argument)> {
    let text = usize::try_from(line)
        .ok()
        .and_then(|line| lines.get(line))?
        .as_ref();
    let chars: Vec<char> = text.chars().collect();
    let cursor = character_index(text, character).min(chars.len());
    let masked = mask_code(chars.get(..cursor)?);
    let mut start = 0;
    while start < cursor && matches!(masked.get(start), Some(' ' | '\t')) {
        start += 1;
    }
    let mut end = start;
    while end < cursor && masked.get(end).is_some_and(|c| word_char(*c)) {
        end += 1;
    }
    if end == start || end >= cursor {
        return None;
    }
    let callee: String = masked.get(start..end)?.iter().collect();
    if callee != "assert" || !matches!(masked.get(end), Some(' ' | '\t')) {
        return None;
    }
    Some((callee, active_argument(masked.get(end..cursor)?)))
}

/// Only top-level commas in the masked call separate arguments. A keyword
/// must start the current argument, even when its value is still incomplete.
fn active_argument(args: &[char]) -> Argument {
    let (mut parens, mut squares, mut braces) = (0i64, 0i64, 0i64);
    let mut index = 0;
    let mut start = 0;
    for (offset, c) in args.iter().enumerate() {
        match c {
            '(' => parens += 1,
            ')' => parens -= 1,
            '[' => squares += 1,
            ']' => squares -= 1,
            '{' => braces += 1,
            '}' => braces -= 1,
            ',' if parens == 0 && squares == 0 && braces == 0 => {
                index += 1;
                start = offset + 1;
            }
            _ => (),
        }
    }
    Argument {
        index,
        keyword: args.get(start..).and_then(keyword_name),
    }
}

fn keyword_name(argument: &[char]) -> Option<String> {
    let start = argument.iter().position(|c| !c.is_whitespace())?;
    let word = argument.get(start..)?;
    let end = word.iter().position(|c| !word_char(*c))?;
    let mut rest = word.get(end..)?.iter().skip_while(|c| c.is_whitespace());
    if end == 0 || rest.next() != Some(&':') || rest.next() == Some(&':') {
        return None;
    }
    Some(word.get(..end)?.iter().collect())
}

/// A bare `*` starts keyword parameters but has no parameter index of its own.
fn labels_from_signature(label: &str, active: &Argument) -> (Vec<String>, usize) {
    let (Some(open), Some(close)) = (label.find('('), label.rfind(')')) else {
        return (Vec::new(), 0);
    };
    let mut labels = Vec::new();
    let mut index = active.index;
    let mut keyword_only = false;
    let params = label.get(open + 1..close).unwrap_or_default();
    for part in params.split(',').map(str::trim) {
        if part.starts_with('*') {
            keyword_only = true;
        }
        if part.is_empty() || part == "*" {
            continue;
        }
        if keyword_only
            && let Some((name, _)) = part.split_once(':')
            && active.keyword.as_deref() == Some(name.trim_end_matches('?'))
        {
            index = labels.len();
        }
        labels.push(part.to_owned());
    }
    (labels, index)
}
