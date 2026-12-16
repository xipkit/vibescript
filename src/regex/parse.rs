use super::unicode;
use crate::checked::{Access, Checked};
use crate::{CallContext, Error, ErrorKind, Result, budget::Buffer};
use std::hash::{Hash, Hasher};

const FOLD: u8 = 1;
const MULTILINE: u8 = 2;
const DOT_NEWLINE: u8 = 4;
const UNGREEDY: u8 = 8;
pub(super) const UNBOUNDED: usize = usize::MAX;

// Go's regexp/syntax error codes, reported with the offending text.
const INVALID_CHAR_RANGE: &str = "invalid character class range";
const INVALID_ESCAPE: &str = "invalid escape sequence";
const INVALID_NAMED_CAPTURE: &str = "invalid named capture";
const INVALID_PERL_OP: &str = "invalid or unsupported Perl syntax";
const INVALID_REPEAT_OP: &str = "invalid nested repetition operator";
const INVALID_REPEAT_SIZE: &str = "invalid repeat count";
const MISSING_BRACKET: &str = "missing closing ]";
const MISSING_PAREN: &str = "missing closing )";
const MISSING_REPEAT_ARGUMENT: &str = "missing argument to repetition operator";
const TRAILING_BACKSLASH: &str = "trailing backslash at end of expression";
const UNEXPECTED_PAREN: &str = "unexpected )";
const NESTING_DEPTH: &str = "expression nests too deeply";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Assertion {
    BeginText,
    EndText,
    BeginLine,
    EndLine,
    Word,
    NotWord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Set {
    Range(u32, u32),
    Property(usize),
    Digit,
    PerlSpace,
    Word,
    Alnum,
    Alpha,
    Blank,
    Control,
    Punct,
    Space,
    Hex,
}

impl Set {
    fn contains(self, rune: u32) -> bool {
        let alpha = matches!(rune, 65..=90 | 97..=122);
        let digit = matches!(rune, 48..=57);
        match self {
            Self::Range(low, high) => rune >= low && rune <= high,
            Self::Property(group) => unicode::contains(group, rune),
            Self::Digit => digit,
            Self::PerlSpace => matches!(rune, 9 | 10 | 12 | 13 | 32),
            Self::Space => matches!(rune, 9..=13 | 32),
            Self::Word => alpha || digit || rune == 95,
            Self::Alnum => alpha || digit,
            Self::Alpha => alpha,
            Self::Blank => matches!(rune, 9 | 32),
            Self::Control => matches!(rune, 0..=31 | 127),
            Self::Punct => matches!(rune, 33..=47 | 58..=64 | 91..=96 | 123..=126),
            Self::Hex => digit || matches!(rune, 65..=70 | 97..=102),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Part {
    set: Set,
    negated: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Class {
    start: usize,
    count: usize,
    negated: bool,
    fold: bool,
}

impl Class {
    pub(super) fn matches(self, ctx: &mut CallContext, parts: &[Part], rune: u32) -> Result<bool> {
        for part in parts.span(self.start, self.start + self.count)? {
            ctx.charge(1)?;
            if unicode::folded(rune, self.fold, |point| part.set.contains(point)) != part.negated {
                return Ok(!self.negated);
            }
        }
        Ok(self.negated)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    Empty,
    Rune(u32, bool),
    Class(Class),
    Any(bool),
    Assert(Assertion),
    Concat(usize, usize),
    Alt(usize, usize),
    Capture(usize, usize),
    Repeat {
        child: usize,
        min: usize,
        max: usize,
        greedy: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Node {
    pub kind: Kind,
    pub nullable: bool,
    pub cost: usize,
    pub minimum: usize,
    repetitions: usize,
    height: usize,
    literal: Option<bool>,
    fingerprint: u64,
}

#[derive(Debug)]
pub(super) struct Parsed {
    pub nodes: Buffer<Node>,
    pub parts: Buffer<Part>,
    pub names: Buffer<(usize, usize)>,
    pub root: usize,
}

struct Group {
    sequence: Option<usize>,
    alternate: Option<usize>,
    last: Option<usize>,
    quantified: bool,
    /// Where the operator that set `quantified` begins.
    repeated: usize,
    flags: u8,
    capture: usize,
}

impl Group {
    fn new(flags: u8, capture: usize) -> Self {
        Self {
            sequence: None,
            alternate: None,
            last: None,
            quantified: false,
            repeated: 0,
            flags,
            capture,
        }
    }
}

struct Parser<'a> {
    ctx: &'a mut CallContext,
    text: &'a str,
    position: usize,
    posix_exhausted: bool,
    parsed: Parsed,
    groups: Buffer<Group>,
}

pub(super) fn parse(ctx: &mut CallContext, pattern: &[u8]) -> Result<Parsed> {
    ctx.work_bytes(pattern.len())?;
    let text = std::str::from_utf8(pattern).map_err(|error| {
        // Go names the rest of the pattern from the first invalid byte.
        Error::new(
            ErrorKind::Argument,
            format!(
                "error parsing regexp: invalid UTF-8: `{}`",
                String::from_utf8_lossy(pattern.get(error.valid_up_to()..).unwrap_or_default())
            ),
        )
    })?;
    let mut parser = Parser {
        ctx,
        text,
        position: 0,
        posix_exhausted: false,
        parsed: Parsed {
            nodes: Buffer::empty(),
            parts: Buffer::empty(),
            names: Buffer::empty(),
            root: 0,
        },
        groups: Buffer::empty(),
    };
    parser.groups.push(parser.ctx, Group::new(0, 0))?;
    parser.parsed.names.push(parser.ctx, (0, 0))?;
    while parser.position < text.len() {
        parser.ctx.charge(1)?;
        let flags = parser.group()?.flags;
        let start = parser.position;
        match parser.next(|_| crate::checked::internal("regex cursor ended before the pattern"))? {
            '(' => parser.open()?,
            ')' => {
                if parser.groups.data.len() == 1 {
                    return Err(parser.syntax(UNEXPECTED_PAREN, 0..text.len()));
                }
                let child = parser.finish()?;
                let group = parser.groups.pop()?;
                let node = if group.capture == 0 {
                    child
                } else {
                    parser.node(Kind::Capture(group.capture, child))?
                };
                parser.atom(node)?;
            }
            '|' => {
                let sequence = parser.sequence()?;
                let alternate = match parser.group()?.alternate {
                    Some(left) => parser.node(Kind::Alt(left, sequence))?,
                    None => sequence,
                };
                let group = parser.group()?;
                group.alternate = Some(alternate);
                group.quantified = false;
            }
            '*' => parser.repeat(start, 0, UNBOUNDED, false)?,
            '+' => parser.repeat(start, 1, UNBOUNDED, false)?,
            '?' => parser.repeat(start, 0, 1, false)?,
            '{' => {
                if let Some((min, max, end)) = parser.bounds()? {
                    parser.position = end;
                    if min > 1000 || (max != UNBOUNDED && (max > 1000 || min > max)) {
                        return Err(parser.syntax(INVALID_REPEAT_SIZE, start..end));
                    }
                    parser.repeat(start, min, max, true)?;
                } else {
                    parser.literal('{' as u32)?;
                }
            }
            '[' => {
                let class = parser.class(flags & FOLD != 0)?;
                let node = parser.node(Kind::Class(class))?;
                parser.atom(node)?;
            }
            '.' => {
                let node = parser.node(Kind::Any(flags & DOT_NEWLINE != 0))?;
                parser.atom(node)?;
            }
            '^' | '$' => {
                let begin = *text.as_bytes().at(parser.position - 1)? == b'^';
                let assertion = match (begin, flags & MULTILINE != 0) {
                    (true, true) => Assertion::BeginLine,
                    (true, false) => Assertion::BeginText,
                    (false, true) => Assertion::EndLine,
                    (false, false) => Assertion::EndText,
                };
                let node = parser.node(Kind::Assert(assertion))?;
                parser.atom(node)?;
            }
            '\\' => {
                if parser.peek() == Some(b'Q') {
                    parser.position += 1;
                    while parser.position < text.len() && !parser.remaining().starts_with(b"\\E") {
                        let rune = parser.next(|_| {
                            crate::checked::internal("regex cursor ended before the pattern")
                        })?;
                        parser.literal(rune as u32)?;
                    }
                    if parser.remaining().starts_with(b"\\E") {
                        parser.position += 2;
                    }
                } else if let Some(assertion) = parser.peek().and_then(|byte| match byte {
                    b'A' => Some(Assertion::BeginText),
                    b'z' => Some(Assertion::EndText),
                    b'b' => Some(Assertion::Word),
                    b'B' => Some(Assertion::NotWord),
                    _ => None,
                }) {
                    parser.position += 1;
                    let node = parser.node(Kind::Assert(assertion))?;
                    parser.atom(node)?;
                } else if let Some(part) = parser.escape_set()? {
                    let start = parser.parsed.parts.data.len();
                    parser.parsed.parts.push(parser.ctx, part)?;
                    let node = parser.node(Kind::Class(Class {
                        start,
                        count: 1,
                        negated: false,
                        fold: flags & FOLD != 0,
                    }))?;
                    parser.atom(node)?;
                } else {
                    let rune = parser.escape()?;
                    parser.literal(rune)?;
                }
            }
            rune => parser.literal(rune as u32)?,
        }
    }
    if parser.groups.data.len() != 1 {
        return Err(parser.syntax(MISSING_PAREN, 0..text.len()));
    }
    parser.parsed.root = parser.finish()?;
    Ok(parser.parsed)
}

impl Parser<'_> {
    /// Reports a syntax error as Go's regexp/syntax does: the code and the
    /// offending text of the pattern.
    fn syntax(&self, code: &str, expr: std::ops::Range<usize>) -> Error {
        Error::new(
            ErrorKind::Argument,
            format!(
                "error parsing regexp: {code}: `{}`",
                match crate::checked::text(self.text, expr) {
                    Ok(text) => text,
                    Err(error) => return error.into(),
                }
            ),
        )
    }

    /// Returns the byte offset just past the rune at `position`, or `position` at the end.
    fn after_rune(&self, position: usize) -> Access<usize> {
        Ok(position
            + crate::checked::text(self.text, position..)?
                .chars()
                .next()
                .map_or(0, char::len_utf8))
    }

    fn remaining(&self) -> &[u8] {
        self.text
            .as_bytes()
            .get(self.position..)
            .unwrap_or_default()
    }
    fn peek(&self) -> Option<u8> {
        self.remaining().first().copied()
    }
    fn group(&mut self) -> Access<&mut Group> {
        self.groups.top_mut()
    }

    /// Reads the next rune; `end` explains a pattern that stops here.
    fn next(&mut self, end: impl FnOnce(&Self) -> Error) -> Result<char> {
        self.ctx.charge(1)?;
        let Some(rune) = crate::checked::text(self.text, self.position..)?
            .chars()
            .next()
        else {
            return Err(end(self));
        };
        self.position += rune.len_utf8();
        Ok(rune)
    }

    fn node(&mut self, kind: Kind) -> Result<usize> {
        self.ctx.charge(1)?;
        if let Kind::Concat(left, right) = kind {
            if matches!(self.parsed.nodes.at(left)?.kind, Kind::Empty) {
                return Ok(right);
            }
            if matches!(self.parsed.nodes.at(right)?.kind, Kind::Empty) {
                return Ok(left);
            }
        }
        if let Kind::Alt(left, right) = kind {
            if self.contains(left, right)? {
                return Ok(left);
            }
            if let Some(class) = self.merge_characters(left, right)? {
                return self.node(Kind::Class(class));
            }
        }
        if let Kind::Class(class) = kind
            && !class.negated
            && class.count == 1
            && let Part {
                set: Set::Range(low, high),
                negated: false,
            } = self.parsed.parts.at(class.start)?
            && low == high
        {
            return self.node(Kind::Rune(*low, class.fold));
        }
        let node = |id: usize| self.parsed.nodes.at(id);
        let literal = match kind {
            Kind::Rune(_, fold) => Some(fold),
            Kind::Concat(a, b)
                if node(a)?.literal.is_some() && node(a)?.literal == node(b)?.literal =>
            {
                node(a)?.literal
            }
            _ => None,
        };
        let height = match kind {
            Kind::Concat(..) if literal.is_some() => 1,
            Kind::Concat(a, b) => (node(a)?.height
                + usize::from(!matches!(node(a)?.kind, Kind::Concat(..))))
            .max(node(b)?.height + usize::from(!matches!(node(b)?.kind, Kind::Concat(..)))),
            Kind::Alt(a, b) => (node(a)?.height
                + usize::from(!matches!(node(a)?.kind, Kind::Alt(..))))
            .max(node(b)?.height + usize::from(!matches!(node(b)?.kind, Kind::Alt(..)))),
            Kind::Capture(_, child) | Kind::Repeat { child, .. } => node(child)?.height + 1,
            _ => 1,
        };
        if height > 1000 {
            return Err(self.syntax(NESTING_DEPTH, 0..self.text.len()));
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        std::mem::discriminant(&kind).hash(&mut hash);
        match kind {
            Kind::Rune(rune, fold) => (rune, fold).hash(&mut hash),
            Kind::Class(class) => {
                (class.negated, class.fold).hash(&mut hash);
                for part in self
                    .parsed
                    .parts
                    .span(class.start, class.start + class.count)?
                {
                    self.ctx.charge(1)?;
                    part.hash(&mut hash);
                }
            }
            Kind::Any(newline) => newline.hash(&mut hash),
            Kind::Assert(assertion) => assertion.hash(&mut hash),
            Kind::Concat(a, b) | Kind::Alt(a, b) => {
                (node(a)?.fingerprint, node(b)?.fingerprint).hash(&mut hash)
            }
            Kind::Capture(slot, child) => (slot, node(child)?.fingerprint).hash(&mut hash),
            Kind::Repeat {
                child,
                min,
                max,
                greedy,
            } => (node(child)?.fingerprint, min, max, greedy).hash(&mut hash),
            Kind::Empty => (),
        }
        let fingerprint = hash.finish();
        let (nullable, cost, repetitions) = match kind {
            Kind::Empty => (true, 0, 1),
            Kind::Assert(_) => (true, 1, 1),
            Kind::Rune(..) | Kind::Class(_) | Kind::Any(_) => (false, 1, 1),
            Kind::Concat(a, b) => (
                node(a)?.nullable && node(b)?.nullable,
                node(a)?.cost.saturating_add(node(b)?.cost),
                node(a)?.repetitions.max(node(b)?.repetitions),
            ),
            Kind::Alt(a, b) => (
                node(a)?.nullable || node(b)?.nullable,
                node(a)?
                    .cost
                    .saturating_add(node(b)?.cost)
                    .saturating_add(1),
                node(a)?.repetitions.max(node(b)?.repetitions),
            ),
            Kind::Capture(_, child) => (
                node(child)?.nullable,
                node(child)?.cost.saturating_add(2),
                node(child)?.repetitions,
            ),
            Kind::Repeat {
                child, min, max, ..
            } => {
                let child = node(child)?;
                let copies = if max == UNBOUNDED { min.max(1) } else { max };
                let branches = if max == UNBOUNDED {
                    1 + usize::from(min == 0 && child.nullable)
                } else {
                    max - min
                };
                let repetitions = if max == 0 {
                    1
                } else {
                    child.repetitions.saturating_mul(if max == UNBOUNDED {
                        min.max(1)
                    } else {
                        max
                    })
                };
                (
                    min == 0 || child.nullable,
                    child.cost.saturating_mul(copies).saturating_add(branches),
                    repetitions,
                )
            }
        };
        let minimum = match kind {
            Kind::Rune(..) | Kind::Class(_) | Kind::Any(_) => 1,
            Kind::Capture(_, child) => node(child)?.minimum,
            Kind::Concat(a, b) => node(a)?.minimum.saturating_add(node(b)?.minimum),
            Kind::Alt(a, b) => node(a)?.minimum.min(node(b)?.minimum),
            Kind::Repeat { child, min, .. } => node(child)?.minimum.saturating_mul(min),
            _ => 0,
        };
        let id = self.parsed.nodes.data.len();
        self.parsed.nodes.push(
            self.ctx,
            Node {
                kind,
                nullable,
                cost: cost.min(super::MAX_INSTRUCTIONS + 1),
                minimum,
                repetitions,
                height,
                literal,
                fingerprint,
            },
        )?;
        Ok(id)
    }

    fn same(&mut self, left: usize, right: usize) -> Result<bool> {
        if left == right {
            return Ok(true);
        }
        if self.parsed.nodes.at(left)?.fingerprint != self.parsed.nodes.at(right)?.fingerprint {
            return Ok(false);
        }
        let mut pending = Buffer::empty();
        pending.push(self.ctx, (left, right))?;
        while let Some((left, right)) = pending.data.pop() {
            self.ctx.charge(1)?;
            if left == right {
                continue;
            }
            let (a, b) = (self.parsed.nodes.at(left)?, self.parsed.nodes.at(right)?);
            if a.fingerprint != b.fingerprint {
                return Ok(false);
            }
            match (a.kind, b.kind) {
                (Kind::Empty, Kind::Empty) => (),
                (Kind::Rune(a, af), Kind::Rune(b, bf)) if a == b && af == bf => (),
                (Kind::Any(a), Kind::Any(b)) if a == b => (),
                (Kind::Assert(a), Kind::Assert(b)) if a == b => (),
                (Kind::Concat(a, b), Kind::Concat(c, d)) | (Kind::Alt(a, b), Kind::Alt(c, d)) => {
                    pending.push(self.ctx, (b, d))?;
                    pending.push(self.ctx, (a, c))?;
                }
                (Kind::Capture(a, b), Kind::Capture(c, d)) if a == c => {
                    pending.push(self.ctx, (b, d))?
                }
                (
                    Kind::Repeat {
                        child: a,
                        min: amin,
                        max: amax,
                        greedy: ag,
                    },
                    Kind::Repeat {
                        child: b,
                        min: bmin,
                        max: bmax,
                        greedy: bg,
                    },
                ) if amin == bmin && amax == bmax && ag == bg => pending.push(self.ctx, (a, b))?,
                (Kind::Class(a), Kind::Class(b))
                    if a.negated == b.negated && a.fold == b.fold && a.count == b.count =>
                {
                    for i in 0..a.count {
                        self.ctx.charge(1)?;
                        if self.parsed.parts.at(a.start + i)? != self.parsed.parts.at(b.start + i)?
                        {
                            return Ok(false);
                        }
                    }
                }
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    fn contains(&mut self, left: usize, right: usize) -> Result<bool> {
        let mut pending = Buffer::empty();
        pending.push(self.ctx, left)?;
        while let Some(current) = pending.data.pop() {
            self.ctx.charge(1)?;
            if self.same(current, right)? {
                return Ok(true);
            }
            if let Kind::Alt(a, b) = self.parsed.nodes.at(current)?.kind {
                pending.push(self.ctx, a)?;
                pending.push(self.ctx, b)?;
            }
        }
        Ok(false)
    }

    fn merge_characters(&mut self, left: usize, right: usize) -> Result<Option<Class>> {
        let descriptor = |node: Node| match node.kind {
            Kind::Rune(rune, fold) => Some((None, rune, fold)),
            Kind::Class(class) if !class.negated => Some((Some(class), 0, class.fold)),
            _ => None,
        };
        let (Some((a, ar, af)), Some((b, br, bf))) = (
            descriptor(*self.parsed.nodes.at(left)?),
            descriptor(*self.parsed.nodes.at(right)?),
        ) else {
            return Ok(None);
        };
        if af != bf {
            return Ok(None);
        }
        if let (Some(a), Some(b)) = (a, b)
            && a.start + a.count == b.start
        {
            return Ok(Some(Class {
                start: a.start,
                count: a.count + b.count,
                negated: false,
                fold: af,
            }));
        }
        let start = if let Some(a) = a.filter(|a| a.start + a.count == self.parsed.parts.data.len())
        {
            a.start
        } else {
            let start = self.parsed.parts.data.len();
            if let Some(a) = a {
                for i in 0..a.count {
                    self.ctx.charge(1)?;
                    self.parsed
                        .parts
                        .push(self.ctx, *self.parsed.parts.at(a.start + i)?)?;
                }
            } else {
                self.parsed.parts.push(
                    self.ctx,
                    Part {
                        set: Set::Range(ar, ar),
                        negated: false,
                    },
                )?;
            }
            start
        };
        if let Some(b) = b {
            for i in 0..b.count {
                self.ctx.charge(1)?;
                self.parsed
                    .parts
                    .push(self.ctx, *self.parsed.parts.at(b.start + i)?)?;
            }
        } else {
            self.parsed.parts.push(
                self.ctx,
                Part {
                    set: Set::Range(br, br),
                    negated: false,
                },
            )?;
        }
        Ok(Some(Class {
            start,
            count: self.parsed.parts.data.len() - start,
            negated: false,
            fold: af,
        }))
    }

    fn literal(&mut self, rune: u32) -> Result<()> {
        let fold = self.group()?.flags & FOLD != 0;
        let node = self.node(Kind::Rune(rune, fold))?;
        self.atom(node)
    }

    fn atom(&mut self, node: usize) -> Result<()> {
        if let Some(last) = self.group()?.last.take() {
            let sequence = match self.group()?.sequence {
                Some(left) => self.node(Kind::Concat(left, last))?,
                None => last,
            };
            self.group()?.sequence = Some(sequence);
        }
        let group = self.group()?;
        group.last = Some(node);
        group.quantified = false;
        Ok(())
    }

    fn sequence(&mut self) -> Result<usize> {
        let last = self.group()?.last.take();
        let sequence = self.group()?.sequence.take();
        match (sequence, last) {
            (Some(a), Some(b)) => self.node(Kind::Concat(a, b)),
            (Some(node), None) | (None, Some(node)) => Ok(node),
            (None, None) => self.node(Kind::Empty),
        }
    }

    fn finish(&mut self) -> Result<usize> {
        let sequence = self.sequence()?;
        match self.group()?.alternate.take() {
            Some(alternate) => self.node(Kind::Alt(alternate, sequence)),
            None => Ok(sequence),
        }
    }

    /// Applies a repetition operator that begins at `start`.
    fn repeat(&mut self, start: usize, min: usize, max: usize, counted: bool) -> Result<()> {
        // Go reads a lazy `?` before checking the operand.
        let after = self.position + usize::from(self.peek() == Some(b'?'));
        if self.group()?.quantified {
            let previous = self.group()?.repeated;
            return Err(self.syntax(INVALID_REPEAT_OP, previous..after));
        }
        let Some(child) = self.group()?.last else {
            return Err(self.syntax(MISSING_REPEAT_ARGUMENT, start..after));
        };
        let mut greedy = self.group()?.flags & UNGREEDY == 0;
        if self.peek() == Some(b'?') {
            self.position += 1;
            greedy = !greedy;
        }
        let node = self.node(Kind::Repeat {
            child,
            min,
            max,
            greedy,
        })?;
        if counted
            && (min >= 2 || (max != UNBOUNDED && max >= 2))
            && self.parsed.nodes.at(node)?.repetitions > 1000
        {
            return Err(self.syntax(INVALID_REPEAT_SIZE, start..self.position));
        }
        let group = self.group()?;
        group.last = Some(node);
        group.quantified = true;
        group.repeated = start;
        Ok(())
    }

    fn bounds(&mut self) -> Result<Option<(usize, usize, usize)>> {
        let bytes = self.text.as_bytes();
        let mut position = self.position;
        let number = |ctx: &mut CallContext, position: &mut usize| -> Result<Option<usize>> {
            let start = *position;
            let mut value = 0usize;
            while bytes.get(*position).is_some_and(u8::is_ascii_digit) {
                ctx.charge(1)?;
                value = value
                    .saturating_mul(10)
                    .saturating_add(usize::from(bytes.at(*position)? - b'0'))
                    .min(1001);
                *position += 1;
            }
            Ok(
                (*position > start && (*position == start + 1 || *bytes.at(start)? != b'0'))
                    .then_some(value),
            )
        };
        let Some(min) = number(self.ctx, &mut position)? else {
            return Ok(None);
        };
        let max = if bytes.get(position) == Some(&b',') {
            position += 1;
            if bytes.get(position) == Some(&b'}') {
                UNBOUNDED
            } else if let Some(max) = number(self.ctx, &mut position)? {
                max
            } else {
                return Ok(None);
            }
        } else {
            min
        };
        Ok((bytes.get(position) == Some(&b'}')).then_some((min, max, position + 1)))
    }

    fn open(&mut self) -> Result<()> {
        let start = self.position - 1;
        let mut flags = self.group()?.flags;
        let mut capture = true;
        let mut name = (0, 0);
        if self.peek() == Some(b'?') {
            self.position += 1;
            if self.remaining().starts_with(b"P<") || self.peek() == Some(b'<') {
                self.position += if self.peek() == Some(b'P') { 2 } else { 1 };
                name.0 = self.position;
                while self
                    .peek()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    self.ctx.charge(1)?;
                    self.position += 1;
                }
                name.1 = self.position;
                if name.0 == name.1 || self.peek() != Some(b'>') {
                    return Err(self.named_capture_error(start));
                }
                self.position += 1;
            } else {
                capture = false;
                let mut negative = false;
                let mut saw_flag = false;
                loop {
                    match self.next(|p| p.syntax(INVALID_PERL_OP, start..p.text.len()))? {
                        ')' | ':' => {
                            if negative && !saw_flag {
                                return Err(self.syntax(INVALID_PERL_OP, start..self.position));
                            }
                            if *self.text.as_bytes().at(self.position - 1)? == b')' {
                                self.group()?.flags = flags;
                                self.group()?.quantified = false;
                                return Ok(());
                            }
                            break;
                        }
                        '-' if !negative => {
                            negative = true;
                            saw_flag = false;
                        }
                        flag @ ('i' | 'm' | 's' | 'U') => {
                            let bit = match flag {
                                'i' => FOLD,
                                'm' => MULTILINE,
                                's' => DOT_NEWLINE,
                                _ => UNGREEDY,
                            };
                            if negative {
                                flags &= !bit;
                            } else {
                                flags |= bit;
                            }
                            saw_flag = true;
                        }
                        _ => return Err(self.syntax(INVALID_PERL_OP, start..self.position)),
                    }
                }
            }
        }
        let capture = if capture {
            let id = self.parsed.names.data.len();
            self.parsed.names.push(self.ctx, name)?;
            id
        } else {
            0
        };
        self.groups.push(self.ctx, Group::new(flags, capture))
    }

    /// Explains a rejected `(?P<name>` or `(?<name>` group opening at `start`
    /// the way Go reads it.
    fn named_capture_error(&self, start: usize) -> Error {
        let rest = self.text.as_bytes().get(start..).unwrap_or_default();
        let minimum = if rest.get(2) == Some(&b'P') { 5 } else { 4 };
        if rest.len() < minimum {
            // Too short to hold a name; Go reads it as an unknown flag.
            return self.syntax(INVALID_PERL_OP, start..start + 3);
        }
        match rest.iter().position(|&byte| byte == b'>') {
            Some(end) => self.syntax(INVALID_NAMED_CAPTURE, start..start + end + 1),
            None => self.syntax(INVALID_NAMED_CAPTURE, start..self.text.len()),
        }
    }

    /// Reads an escape whose backslash has just been consumed.
    fn escape(&mut self) -> Result<u32> {
        let start = self.position - 1;
        let rune = self.next(|p| p.syntax(TRAILING_BACKSLASH, 0..0))?;
        let invalid = |p: &Self, end: usize| p.syntax(INVALID_ESCAPE, start..end);
        let truncated = |p: &Self| p.syntax(INVALID_ESCAPE, start..p.text.len());
        match rune {
            'a' => Ok(7),
            'f' => Ok(12),
            'n' => Ok(10),
            'r' => Ok(13),
            't' => Ok(9),
            'v' => Ok(11),
            '0'..='7' => {
                if rune != '0' && !self.peek().is_some_and(|b| matches!(b, b'0'..=b'7')) {
                    return Err(invalid(self, self.position));
                }
                let mut value = rune as u32 - '0' as u32;
                for _ in 0..2 {
                    let Some(byte @ b'0'..=b'7') = self.peek() else {
                        break;
                    };
                    self.position += 1;
                    value = value * 8 + u32::from(byte - b'0');
                }
                Ok(value)
            }
            'x' => {
                let mut value = 0u32;
                if self.peek() == Some(b'{') {
                    self.position += 1;
                    let begin = self.position;
                    while self.peek() != Some(b'}') {
                        let digit = self
                            .next(truncated)?
                            .to_digit(16)
                            .ok_or_else(|| invalid(self, self.position))?;
                        value = value.saturating_mul(16).saturating_add(digit);
                        if value > 0x10ffff {
                            return Err(invalid(self, self.position));
                        }
                    }
                    if self.position == begin {
                        return Err(invalid(self, self.position + 1));
                    }
                    self.position += 1;
                } else {
                    for digit in 0..2 {
                        let Some(hex) = self.next(truncated)?.to_digit(16) else {
                            // Go reads both runes before rejecting either.
                            let end = if digit == 0 {
                                self.after_rune(self.position)?
                            } else {
                                self.position
                            };
                            return Err(invalid(self, end));
                        };
                        value = value * 16 + hex;
                    }
                }
                Ok(value)
            }
            rune if rune.is_ascii() && !rune.is_ascii_alphanumeric() => Ok(rune as u32),
            _ => Err(invalid(self, self.position)),
        }
    }

    fn escape_set(&mut self) -> Result<Option<Part>> {
        let Some(byte) = self.peek() else {
            return Ok(None);
        };
        let set = match byte.to_ascii_lowercase() {
            b'd' => Some(Set::Digit),
            b's' => Some(Set::PerlSpace),
            b'w' => Some(Set::Word),
            _ => None,
        };
        if let Some(set) = set {
            self.position += 1;
            return Ok(Some(Part {
                set,
                negated: byte.is_ascii_uppercase(),
            }));
        }
        if !matches!(byte, b'p' | b'P') {
            return Ok(None);
        }
        let backslash = self.position - 1;
        let truncated = |p: &Self| p.syntax(INVALID_CHAR_RANGE, backslash..p.text.len());
        self.position += 1;
        let name = if self.peek() == Some(b'{') {
            self.position += 1;
            let start = self.position;
            while self.peek() != Some(b'}') {
                self.next(truncated)?;
            }
            let end = self.position;
            self.position += 1;
            self.text.as_bytes().span(start, end)?
        } else {
            let start = self.position;
            self.next(truncated)?;
            self.text.as_bytes().span(start, self.position)?
        };
        let negated = (byte == b'P') ^ name.starts_with(b"^");
        let name = name.strip_prefix(b"^").unwrap_or(name);
        let (group, invert) = unicode::group(name)
            .ok_or_else(|| self.syntax(INVALID_CHAR_RANGE, backslash..self.position))?;
        Ok(Some(Part {
            set: Set::Property(group),
            negated: negated ^ invert,
        }))
    }

    fn class(&mut self, fold: bool) -> Result<Class> {
        let bracket = self.position - 1;
        let unclosed = |p: &Self| p.syntax(MISSING_BRACKET, bracket..p.text.len());
        let start = self.parsed.parts.data.len();
        let negated = self.peek() == Some(b'^');
        if negated {
            self.position += 1;
        }
        let mut first = true;
        loop {
            self.ctx.charge(1)?;
            if !first && self.peek() == Some(b']') {
                self.position += 1;
                break;
            }
            first = false;
            if !self.posix_exhausted && self.remaining().starts_with(b"[:") {
                let mut end = self.position + 2;
                while end + 1 < self.text.len() && self.text.as_bytes().span(end, end + 2)? != b":]"
                {
                    self.ctx.charge(1)?;
                    end += 1;
                }
                if end + 1 < self.text.len() {
                    let name = self.text.as_bytes().span(self.position + 2, end)?;
                    let inverted = name.starts_with(b"^");
                    let name = name.strip_prefix(b"^").unwrap_or(name);
                    let set = match name {
                        b"alnum" => Set::Alnum,
                        b"alpha" => Set::Alpha,
                        b"ascii" => Set::Range(0, 127),
                        b"blank" => Set::Blank,
                        b"cntrl" => Set::Control,
                        b"digit" => Set::Digit,
                        b"graph" => Set::Range(33, 126),
                        b"lower" => Set::Range(97, 122),
                        b"print" => Set::Range(32, 126),
                        b"punct" => Set::Punct,
                        b"space" => Set::Space,
                        b"upper" => Set::Range(65, 90),
                        b"word" => Set::Word,
                        b"xdigit" => Set::Hex,
                        _ => return Err(self.syntax(INVALID_CHAR_RANGE, self.position..end + 2)),
                    };
                    self.parsed.parts.push(
                        self.ctx,
                        Part {
                            set,
                            negated: inverted,
                        },
                    )?;
                    self.position = end + 2;
                    continue;
                }
                // The cursor only advances. No later `[:` in this pattern can
                // have a closing `:]` either, even in a different class.
                self.posix_exhausted = true;
            }
            let low = self.position;
            let mut rune = self.next(unclosed)? as u32;
            if rune == '\\' as u32 {
                if let Some(part) = self.escape_set()? {
                    self.parsed.parts.push(self.ctx, part)?;
                    continue;
                }
                rune = self.escape()?;
            }
            let high = if self.peek() == Some(b'-') && self.remaining().get(1) != Some(&b']') {
                self.position += 1;
                let mut high = self.next(unclosed)? as u32;
                if high == '\\' as u32 {
                    high = self.escape()?;
                }
                if high < rune {
                    return Err(self.syntax(INVALID_CHAR_RANGE, low..self.position));
                }
                high
            } else {
                rune
            };
            self.parsed.parts.push(
                self.ctx,
                Part {
                    set: Set::Range(rune, high),
                    negated: false,
                },
            )?;
        }
        Ok(Class {
            start,
            count: self.parsed.parts.data.len() - start,
            negated,
            fold,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn unterminated_posix_names_scan_the_suffix_only_once() {
        let mut ctx = CallContext::new(CallOptions::default());
        let pattern = format!("[{}][[:x]", "[:x".repeat(1000));
        let parsed = parse(&mut ctx, pattern.as_bytes()).unwrap();
        assert!(ctx.stats().steps < 20_000);
        assert_eq!(parsed.parts.data.len(), 3003);
        for (part, rune) in parsed.parts.data.iter().zip(b"[:x".iter().cycle()) {
            let point = u32::from(*rune);
            assert_eq!(part.set, Set::Range(point, point));
        }
    }

    #[test]
    fn posix_lookahead_preserves_long_invalid_names_and_missing_brackets() {
        let mut ctx = CallContext::new(CallOptions::default());
        let name = format!("[:{}:]", "unknown".repeat(100));
        let error = parse(&mut ctx, format!("[{name}]").as_bytes()).unwrap_err();
        assert_eq!(
            error.message,
            format!("error parsing regexp: {INVALID_CHAR_RANGE}: `{name}`")
        );
        let error = parse(&mut ctx, b"[[:x[:y").unwrap_err();
        assert_eq!(
            error.message,
            "error parsing regexp: missing closing ]: `[[:x[:y`"
        );
    }
}
