//! Declaration facts that compilation discards, recorded only for editor tooling.
//!
//! Ordinary parses carry no record, so compilation and its accounting are
//! unchanged. A recorded parse is unmetered and bounded by the usual source and
//! syntax-depth guards.

use super::{Call, Declarations, Expr, Node, Parameter, Parsed, Parsing, parser};
use crate::{Result, compilation::TypeKind, signatures::builtins, types::Scalar, value::Kind};
use std::collections::HashSet;

/// What one top-level statement declares, by index into the parsed declarations.
#[derive(Debug)]
pub(crate) enum Top {
    /// A function, by index into the functions without the entry point.
    Function(usize),
    /// An alias copy of the named function, indexed like [`Top::Function`].
    Alias(usize, String),
    Enum(usize),
    /// A class or module declaration.
    Module(usize),
    /// Any other statement, by index into the entry point's body.
    Statement(usize),
}

/// A class alias, which compiles to a copy of its target among the class's
/// instance methods.
#[derive(Debug)]
pub(crate) struct ClassAlias {
    /// The declaring class's offset.
    pub class: u32,
    /// The copy's index among the class's instance methods.
    pub index: usize,
    pub offset: u32,
    pub target: String,
}

/// A member access whose receiver the caller wants classified.
#[derive(Debug, Default)]
pub(crate) struct Probe {
    name: String,
    /// Declared parameter kinds of the functions whose bodies are being parsed.
    params: Vec<Vec<(String, Option<&'static str>)>>,
    /// The first matching access's receiver kind, once one has been parsed.
    receiver: Option<Option<&'static str>>,
    /// Enclosing class and module offsets, while parsing and at the access.
    owners: Vec<u32>,
    receiver_owners: Vec<u32>,
    /// Declarations that shadow a builtin namespace, by owner (None at top level).
    shadowed: HashSet<(Option<u32>, &'static str)>,
}

fn builtin_namespace(name: &str) -> Option<&'static str> {
    builtins::MODULES
        .get(builtins::module_index(name)?)
        .map(|module| module.name)
}

impl Probe {
    /// A class, module or enum can shadow a namespace even when declared later.
    pub(crate) fn receiver(&self) -> Option<&'static str> {
        let kind = self.receiver??;
        let mut scopes =
            std::iter::once(None).chain(self.receiver_owners.iter().copied().map(Some));
        (!scopes.any(|scope| self.shadowed.contains(&(scope, kind)))).then_some(kind)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Record {
    /// Top-level statements in source order, with their starting offsets.
    pub top: Vec<(u32, Top)>,
    /// Each enum's member offsets, in declaration order.
    pub enums: Vec<Vec<u32>>,
    pub aliases: Vec<ClassAlias>,
    pub probe: Option<Probe>,
}

impl Record {
    /// Starts a function body, exposing its declared parameter kinds to the probe.
    pub(super) fn enter_function(&mut self, params: &[Parameter]) {
        if let Some(probe) = &mut self.probe {
            probe.params.push(
                params
                    .iter()
                    .map(|param| (param.name.to_string(), declared_kind(param)))
                    .collect(),
            );
        }
    }

    pub(super) fn leave_function(&mut self) {
        if let Some(probe) = &mut self.probe {
            probe.params.pop();
        }
    }

    /// Records a class, module or enum with the same name as a builtin.
    pub(super) fn declare_namespace(&mut self, name: &str) {
        if let Some(probe) = &mut self.probe
            && let Some(name) = builtin_namespace(name)
        {
            probe.shadowed.insert((probe.owners.last().copied(), name));
        }
    }

    /// Opens the scope of a class or module and its nested declarations.
    pub(super) fn enter_namespace(&mut self, name: &str, offset: u32) {
        self.declare_namespace(name);
        if let Some(probe) = &mut self.probe {
            probe.owners.push(offset);
        }
    }

    /// Restores the enclosing scope after a class or module body.
    pub(super) fn leave_namespace(&mut self) {
        if let Some(probe) = &mut self.probe {
            probe.owners.pop();
        }
    }
}

impl super::Parser<'_> {
    /// Classifies the receiver while block, rescue and local bindings are in scope.
    pub(super) fn record_member(&mut self, name: &str, receiver: &Expr) {
        let Some(probe) = self
            .record
            .as_mut()
            .and_then(|record| record.probe.as_mut())
        else {
            return;
        };
        if probe.receiver.is_some() || probe.name != name {
            return;
        }
        let params = probe.params.last().map(Vec::as_slice).unwrap_or_default();
        let kind = if let Node::Var(name) = &receiver.node
            && let Some(namespace) = builtin_namespace(name)
            && matches!(self.locals.contains(self.work, name), Ok(false))
        {
            probe.receiver_owners.clone_from(&probe.owners);
            Some(namespace)
        } else {
            receiver_kind(receiver, params)
        };
        probe.receiver = Some(kind);
    }
}

/// The member-table receiver kind of an annotated parameter. Nullable, union,
/// named and unannotated parameters are not one kind.
fn declared_kind(param: &Parameter) -> Option<&'static str> {
    let ty = param.ty.as_ref()?;
    if ty.nullable {
        return None;
    }
    Some(match ty.kind {
        TypeKind::Scalar(Scalar::String) => "string",
        TypeKind::Scalar(Scalar::Int) => "int",
        TypeKind::Scalar(Scalar::Float) => "float",
        TypeKind::Scalar(Scalar::Bool) => "bool",
        TypeKind::Scalar(Scalar::Symbol) => "symbol",
        TypeKind::Scalar(Scalar::Money) => "money",
        TypeKind::Scalar(Scalar::Duration) => "duration",
        TypeKind::Scalar(Scalar::Time) => "time",
        TypeKind::Scalar(Scalar::Range) => "range",
        TypeKind::Array(_) => "array",
        TypeKind::Hash(_) => "hash",
        _ => return None,
    })
}

/// The receiver kind a literal or annotated parameter fixes from syntax alone.
fn receiver_kind(
    receiver: &Expr,
    params: &[(String, Option<&'static str>)],
) -> Option<&'static str> {
    match &receiver.node {
        Node::Integer(_) | Node::BigInteger(..) => Some("int"),
        Node::Literal(value) => match &value.0 {
            Kind::Bytes(_) => Some("string"),
            Kind::Int(_) | Kind::Big(_) => Some("int"),
            Kind::Float(_) => Some("float"),
            Kind::Bool(_) => Some("bool"),
            Kind::Symbol(_) => Some("symbol"),
            _ => None,
        },
        Node::Template(_, symbol) => Some(if *symbol { "symbol" } else { "string" }),
        Node::Array(_) => Some("array"),
        Node::Hash(_) => Some("hash"),
        Node::Shape(_, Some(fallback), _) => receiver_kind(fallback, params),
        Node::Regex(..) => Some("regex"),
        Node::Var(name) => params
            .iter()
            .rev()
            .find(|(param, _)| param.as_str() == &**name)
            .and_then(|(_, kind)| *kind),
        _ => None,
    }
}

/// Parses source while recording declaration facts, and classifies the first
/// member access named `probe` when one is given.
///
/// The record keeps what was observed before a syntax error, so a probe
/// parsed ahead of an error elsewhere is still classified.
pub(crate) fn parse(source: &str, probe: Option<&str>) -> (Result<Declarations>, Record) {
    let record = Record {
        probe: probe.map(|name| Probe {
            name: name.to_owned(),
            ..Probe::default()
        }),
        ..Record::default()
    };
    let mut parser = match parser(source, &()) {
        Ok(parser) => parser,
        Err(error) => return (Err(error), record),
    };
    parser.record = Some(Box::new(record));
    let parsing = Parsing::<super::recovery::FailFast>::new(parser);
    let result = parsing.run(Call::Program).and_then(|parsed| match parsed {
        Parsed::Program(declarations) => Ok(declarations),
        _ => Err(crate::checked::internal(
            "parser task did not return a program",
        )),
    });
    let record = parsing
        .parser
        .borrow_mut()
        .record
        .take()
        .map(|record| *record)
        .unwrap_or_default();
    (result, record)
}

/// Parses source and lists the tokens the parser finally read, after its
/// regex and percent-literal re-reads.
pub(crate) fn tokens(source: &str) -> Result<Vec<crate::tooling::Token>> {
    tokens_within(source, &())
}

/// Lists the tokens of `source` as [`tokens`] does, charging the parse to
/// `work`.
pub(crate) fn tokens_within(
    source: &str,
    work: &dyn crate::compilation::Work,
) -> Result<Vec<crate::tooling::Token>> {
    let parsing = Parsing::<super::recovery::FailFast>::new(parser(source, work)?);
    parsing.run(Call::Program)?;
    Ok(token_list(source, &parsing.parser.into_inner(), work)?.0)
}

/// Parses source like [`super::parse`], also returning the tokens the parser
/// finally read, as [`tokens`] lists them, and the reservation of their
/// memory in `work`, which is to last as long as they do.
pub(crate) fn parse_with_tokens(
    source: &str,
    work: &dyn crate::compilation::Work,
) -> Result<(
    Declarations,
    Vec<crate::tooling::Token>,
    Option<crate::budget::Charge>,
)> {
    let parsing = Parsing::<super::recovery::FailFast>::new(parser(source, work)?);
    let mut declarations = match parsing.run(Call::Program)? {
        Parsed::Program(declarations) => declarations,
        _ => {
            return Err(crate::checked::internal(
                "parser task did not return a program",
            ));
        }
    };
    let parser = parsing.parser.into_inner();
    let (tokens, held) = token_list(source, &parser, work)?;
    declarations.interpolated = interpolated(&parser, work)?;
    Ok((declarations, tokens, held))
}

/// Charges `work` for a pass over tokens as it reads them: a step for
/// every [`PACED`] of them, so a pass over many stops with the budget, the
/// deadline or the cancellation within a few thousand tokens.
struct Pace<'w> {
    work: &'w dyn crate::compilation::Work,
    read: usize,
}

/// The tokens a pass reads for each step it charges.
const PACED: usize = 64;

impl<'w> Pace<'w> {
    fn new(work: &'w dyn crate::compilation::Work) -> Self {
        Self { work, read: 0 }
    }

    /// Counts a token read, charging the step it completes.
    fn read(&mut self) -> Result<()> {
        self.work.checkpoint()?;
        if self.read.is_multiple_of(PACED) {
            self.work.charge(1)?;
        }
        self.read += 1;
        Ok(())
    }

    /// Charges the step the tokens read since the last one began.
    fn finish(self) -> Result<()> {
        self.work.checkpoint()
    }
}

/// What the interpolations of the parser's tokens hold, at every depth,
/// charging the pass over them to `work`.
fn interpolated(
    parser: &super::Parser<'_>,
    work: &dyn crate::compilation::Work,
) -> Result<super::Interpolated> {
    use super::lexer::{Part, Token};
    /// What is left to read of a string's parts, and whether the string is
    /// in another's interpolation, or of an interpolation's tokens.
    enum Level<'p, 'a> {
        Parts(std::slice::Iter<'p, Part<'a>>, bool),
        Tokens(std::slice::Iter<'p, super::lexer::Lexeme<'a>>),
    }
    let mut found = super::Interpolated::default();
    let mut pace = Pace::new(work);
    // One entry for each level of nesting, which the lexer bounds, so a
    // string of many interpolations is read one at a time.
    let mut levels = crate::compilation::Buffer::new();
    for lexeme in parser.tokens.range(0..parser.tokens.len()) {
        pace.read()?;
        if let Token::Template(parts) = &lexeme.token {
            levels.push(work, Level::Parts(parts.iter(), false))?;
        }
        while let Some(level) = levels.last_mut() {
            pace.read()?;
            match level {
                Level::Parts(parts, nested) => {
                    let nested = *nested;
                    match parts.next() {
                        Some(Part::Expr(tokens, _)) => {
                            found.tokens += tokens.len();
                            if nested {
                                found.bytes += std::mem::size_of::<std::ops::Range<usize>>();
                            }
                            levels.push(work, Level::Tokens(tokens.iter()))?;
                        }
                        Some(Part::Text(_)) => (),
                        None => {
                            levels.pop();
                        }
                    }
                }
                Level::Tokens(tokens) => match tokens.next().map(|lexeme| &lexeme.token) {
                    Some(Token::Word(word)) => found.words += word.len(),
                    Some(Token::Template(parts)) => {
                        levels.push(work, Level::Parts(parts.iter(), true))?
                    }
                    Some(token) => {
                        found.bytes += payload(token, &mut pace)?;
                        if let Token::Words(words) = token {
                            found.entries += words.entries.len();
                            for entry in words.entries.iter() {
                                pace.read()?;
                                found.rewritten += text_length(entry, &mut pace)?.unwrap_or(0);
                            }
                        }
                    }
                    None => {
                        levels.pop();
                    }
                },
            }
        }
    }
    pace.finish()?;
    Ok(found)
}

/// What `token`'s payload holds once the tooling lists it: a symbol's
/// name, a string's bytes, a template's spans, or a percent literal's
/// entries, each charged to `pace` as it is read.
fn payload(token: &super::lexer::Token<'_>, pace: &mut Pace<'_>) -> Result<usize> {
    use super::lexer::{Part, Token};
    Ok(match token {
        Token::Symbol(name) => name.len(),
        Token::QuotedSymbol(name) => name.len(),
        Token::Bytes(bytes) => bytes.len(),
        Token::Template(parts) => {
            let mut count = 0;
            for part in parts.iter() {
                pace.read()?;
                count += usize::from(matches!(part, Part::Expr(..)));
            }
            count * std::mem::size_of::<std::ops::Range<usize>>()
        }
        Token::Words(words) => {
            let mut held = 0;
            for entry in words.entries.iter() {
                pace.read()?;
                held +=
                    std::mem::size_of::<Option<Vec<u8>>>() + text_length(entry, pace)?.unwrap_or(0);
            }
            held
        }
        _ => 0,
    })
}

/// The length of a percent literal's entry, or `None` when it holds an
/// interpolation, as the tooling lists its text.
fn text_length(entry: &[super::lexer::Part<'_>], pace: &mut Pace<'_>) -> Result<Option<usize>> {
    let mut length = 0usize;
    for part in entry {
        pace.read()?;
        match part {
            super::lexer::Part::Text(bytes) => {
                length = length
                    .checked_add(bytes.len())
                    .ok_or_else(|| pace.work.allocation_error("token payload size overflow"))?;
            }
            super::lexer::Part::Expr(..) => return Ok(None),
        }
    }
    Ok(Some(length))
}

fn copy_bytes(bytes: &[u8], work: &dyn crate::compilation::Work) -> Result<Vec<u8>> {
    work.checkpoint()?;
    let mut copied = Vec::with_capacity(bytes.len());
    for chunk in bytes.chunks(4096) {
        work.checkpoint()?;
        work.bytes(chunk.len())?;
        copied.extend_from_slice(chunk);
    }
    Ok(copied)
}

/// The tokens the parser finally read, as the tooling lists them, with
/// the reservation of what they hold in `work`, made before they are built.
fn token_list(
    source: &str,
    parser: &super::Parser<'_>,
    work: &dyn crate::compilation::Work,
) -> Result<(Vec<crate::tooling::Token>, Option<crate::budget::Charge>)> {
    use super::lexer::{Part, Token};
    use crate::tooling::TokenKind;
    // What the tokens' payloads hold, counted in a pass charged as it
    // goes, before any of them is built.
    let mut pace = Pace::new(work);
    let mut payloads = 0;
    for lexeme in parser.tokens.range(0..parser.tokens.len()) {
        pace.read()?;
        payloads += payload(&lexeme.token, &mut pace)?;
    }
    pace.finish()?;
    let held = work
        .reserve(parser.tokens.len() * std::mem::size_of::<crate::tooling::Token>() + payloads)?;
    // An entry's text, built in place rather than from a copy of each
    // part, so a long entry is held once.
    let mut tokens = Vec::with_capacity(parser.tokens.len());
    // Building them is a pass of its own, charged as it goes.
    let mut pace = Pace::new(work);
    for lexeme in parser.tokens.range(0..parser.tokens.len()) {
        pace.read()?;
        let kind = match &lexeme.token {
            Token::Word(_) => TokenKind::Word,
            Token::Symbol(name) => TokenKind::Symbol {
                name: copy_bytes(name.as_bytes(), work)?,
                quoted: false,
            },
            Token::QuotedSymbol(name) => TokenKind::Symbol {
                name: copy_bytes(name.as_ref(), work)?,
                quoted: true,
            },
            Token::Int(_) | Token::BigInt(..) => TokenKind::Integer,
            Token::Float(_) => TokenKind::Float,
            Token::Bytes(bytes) => TokenKind::String(copy_bytes(bytes.as_ref(), work)?),
            Token::Template(parts) => {
                let mut count = 0;
                for part in parts.iter() {
                    pace.read()?;
                    count += usize::from(matches!(part, Part::Expr(..)));
                }
                let mut spans = Vec::with_capacity(count);
                for part in parts.iter() {
                    pace.read()?;
                    if let Part::Expr(_, (start, end)) = part {
                        spans.push(*start as usize..*end as usize - 1);
                    }
                }
                TokenKind::Template(spans)
            }
            Token::Words(words) => {
                let mut entries = Vec::with_capacity(words.entries.len());
                for entry in words.entries.iter() {
                    pace.read()?;
                    let text = if let Some(length) = text_length(entry, &mut pace)? {
                        work.checkpoint()?;
                        let mut text = Vec::with_capacity(length);
                        for part in entry.iter() {
                            pace.read()?;
                            if let Part::Text(bytes) = part {
                                for chunk in bytes.as_ref().chunks(4096) {
                                    work.checkpoint()?;
                                    work.bytes(chunk.len())?;
                                    text.extend_from_slice(chunk);
                                }
                            }
                        }
                        Some(text)
                    } else {
                        None
                    };
                    entries.push(text);
                }
                TokenKind::Words {
                    symbols: words.symbol,
                    entries,
                }
            }
            Token::Regex(..) => TokenKind::Regex,
            Token::P(c) => TokenKind::Punct(*c),
            Token::Op(op) => TokenKind::Operator(op),
            Token::EndLine if source.as_bytes().get(lexeme.offset) == Some(&b';') => {
                TokenKind::Semicolon
            }
            Token::EndLine => TokenKind::Newline,
            Token::Invalid(_) => TokenKind::Invalid,
            Token::Eof => TokenKind::Eof,
        };
        tokens.push(crate::tooling::Token {
            kind,
            span: lexeme.offset..lexeme.end,
            line: lexeme.line,
        });
    }
    pace.finish()?;
    Ok((tokens, held))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallContext, CallOptions, compilation::Meter, typing::Heap};

    #[test]
    fn recorded_payload_reserves_only_the_storage_it_builds() {
        for source in [
            format!("%W[{}#{{1}}]", "x".repeat(32_768)),
            format!("\"{}\"", "#{1}".repeat(257)),
        ] {
            let parsing =
                Parsing::<super::super::recovery::FailFast>::new(parser(&source, &()).unwrap());
            parsing.run(Call::Program).unwrap();
            let parser = parsing.parser.into_inner();
            let mut context = CallContext::new(CallOptions::default());
            let (tokens, held) = token_list(&source, &parser, &Meter::new(&mut context)).unwrap();
            let actual = tokens.capacity() * size_of::<crate::tooling::Token>()
                + tokens.iter().map(Heap::heap).sum::<usize>();
            assert_eq!(context.stats().retained_memory_bytes, actual);
            drop(tokens);
            drop(held);
            assert_eq!(context.stats().retained_memory_bytes, 0);
        }
    }
}
