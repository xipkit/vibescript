use super::unicode;
use crate::checked::{Access, Checked, convert};
use crate::{
    CallContext, Error, ErrorKind, Result,
    budget::{Buffer, CHUNK},
    numeric::hash_word,
};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Part {
    set: Set,
    negated: bool,
}

fn ascii_range(low: u32, high: u32) -> u128 {
    if low >= 128 {
        return 0;
    }
    (u128::MAX << low) & (u128::MAX >> (127 - high.min(127)))
}

impl Set {
    fn contains(self, rune: u32) -> bool {
        match self {
            Self::Range(low, high) => rune >= low && rune <= high,
            Self::Property(group) => unicode::contains(group, rune),
            _ => rune < 128 && self.ascii_only() & (1 << rune) != 0,
        }
    }

    fn ascii_only(self) -> u128 {
        let alpha = ascii_range(65, 90) | ascii_range(97, 122);
        let digit = ascii_range(48, 57);
        match self {
            Self::Digit => digit,
            Self::PerlSpace => ascii_range(9, 10) | ascii_range(12, 13) | (1 << 32),
            Self::Space => ascii_range(9, 13) | (1 << 32),
            Self::Word => alpha | digit | (1 << 95),
            Self::Alnum => alpha | digit,
            Self::Alpha => alpha,
            Self::Blank => (1 << 9) | (1 << 32),
            Self::Control => ascii_range(0, 31) | (1 << 127),
            Self::Punct => ascii_range(33, 126) & !(alpha | digit),
            Self::Hex => digit | ascii_range(65, 70) | ascii_range(97, 102),
            Self::Range(..) | Self::Property(_) => 0,
        }
    }

    fn ascii(self, ctx: &mut CallContext, fold: bool) -> Result<u128> {
        let mut mask = match self {
            Self::Range(low, high) => ascii_range(low, high),
            Self::Property(group) => {
                ctx.charge(128)?;
                (0..128).fold(0, |bits, rune| {
                    bits | (u128::from(unicode::contains(group, rune)) << rune)
                })
            }
            _ => return Ok(self.ascii_only()),
        };
        if fold {
            // K and S are the only ASCII letters with non-ASCII fold partners.
            if self.contains(0x212a) {
                mask |= 1 << b'K';
            }
            if self.contains(0x17f) {
                mask |= 1 << b'S';
            }
            mask |= ((mask & ascii_range(65, 90)) << 32) | ((mask & ascii_range(97, 122)) >> 32);
        }
        Ok(mask)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Class {
    // Each part consumes at least one pattern byte. Keep the bitmap byte-aligned
    // so it fits alongside the part range without widening every instruction.
    start: u32,
    count: u16,
    negated: bool,
    fold: bool,
    ascii: [u8; 16],
}

impl Class {
    fn new(start: usize, count: usize, negated: bool, fold: bool, mask: u128) -> Access<Self> {
        Ok(Self {
            start: convert(start)?,
            count: convert(count)?,
            negated,
            fold,
            ascii: mask.to_le_bytes(),
        })
    }

    fn start(self) -> usize {
        self.start as usize
    }

    fn count(self) -> usize {
        usize::from(self.count)
    }

    /// The set of matching ASCII bytes, including folding and negation.
    pub(super) fn ascii(self) -> u128 {
        u128::from_le_bytes(self.ascii)
    }

    /// Checks ASCII in constant time and uses the original sets for other runes.
    pub(super) fn matches(self, ctx: &mut CallContext, parts: &[Part], rune: u32) -> Result<bool> {
        if rune < 128 {
            return Ok(self.ascii() & (1 << rune) != 0);
        }
        self.matches_parts(ctx, parts, rune)
    }

    fn matches_parts(self, ctx: &mut CallContext, parts: &[Part], rune: u32) -> Result<bool> {
        for part in parts.span(self.start(), self.start() + self.count())? {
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

enum Expression {
    Node(usize),
    /// A suffix of the parser's branch stack, still open to more alternatives.
    Alternatives(usize),
}

struct Group {
    sequence: Option<usize>,
    first_branch: usize,
    last: Option<Expression>,
    quantified: bool,
    /// Where the operator that set `quantified` begins.
    repeated: usize,
    flags: u8,
    capture: usize,
}

impl Group {
    fn new(flags: u8, capture: usize, first_branch: usize) -> Self {
        Self {
            sequence: None,
            first_branch,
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
    branches: Buffer<usize>,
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
    let mut parser = Parser::new(ctx, text);
    parser.groups.push(parser.ctx, Group::new(0, 0, 0))?;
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
                let expression = if group.capture == 0 {
                    child
                } else {
                    let child = parser.resolve(child)?;
                    Expression::Node(parser.node(Kind::Capture(group.capture, child))?)
                };
                parser.atom(expression)?;
            }
            '|' => {
                let sequence = parser.sequence()?;
                parser.branch(sequence)?;
                parser.group()?.quantified = false;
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
                parser.atom(Expression::Node(node))?;
            }
            '.' => {
                let node = parser.node(Kind::Any(flags & DOT_NEWLINE != 0))?;
                parser.atom(Expression::Node(node))?;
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
                parser.atom(Expression::Node(node))?;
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
                    parser.atom(Expression::Node(node))?;
                } else if let Some(part) = parser.escape_set()? {
                    let start = parser.parsed.parts.data.len();
                    parser.parsed.parts.push(parser.ctx, part)?;
                    let class = parser.finish_class(start, false, flags & FOLD != 0)?;
                    let node = parser.node(Kind::Class(class))?;
                    parser.atom(Expression::Node(node))?;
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
    let root = parser.finish()?;
    parser.parsed.root = parser.resolve(root)?;
    Ok(parser.parsed)
}

impl<'a> Parser<'a> {
    fn new(ctx: &'a mut CallContext, text: &'a str) -> Self {
        Self {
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
            branches: Buffer::empty(),
        }
    }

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
        if let Kind::Class(class) = kind
            && !class.negated
            && class.count() == 1
            && let Part {
                set: Set::Range(low, high),
                negated: false,
            } = self.parsed.parts.at(class.start())?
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
                    .span(class.start(), class.start() + class.count())?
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

    fn same(
        &mut self,
        left: usize,
        right: usize,
        pending: &mut Buffer<(usize, usize)>,
    ) -> Result<bool> {
        if left == right {
            return Ok(true);
        }
        if self.parsed.nodes.at(left)?.fingerprint != self.parsed.nodes.at(right)?.fingerprint {
            return Ok(false);
        }
        pending.data.clear();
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
                    if a.negated == b.negated && a.fold == b.fold && a.count() == b.count() =>
                {
                    for i in 0..a.count() {
                        self.ctx.charge(1)?;
                        if self.parsed.parts.at(a.start() + i)?
                            != self.parsed.parts.at(b.start() + i)?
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

    /// Keeps the first occurrence of each branch in source order. The table
    /// holds node ids so even equal fingerprints require structural equality.
    fn deduplicate(&mut self, start: usize) -> Result<()> {
        let end = self.branches.data.len();
        let mut pending = Buffer::empty();
        if end - start == 2 {
            if self.same(
                *self.branches.at(start)?,
                *self.branches.at(start + 1)?,
                &mut pending,
            )? {
                self.branches.data.truncate(start + 1);
            }
            return Ok(());
        }
        let capacity = (end - start).next_power_of_two() * 2;
        let mut slots = Buffer::with_capacity(self.ctx, capacity)?;
        while slots.data.len() < capacity {
            let count = (capacity - slots.data.len()).min(CHUNK / size_of::<usize>());
            self.ctx.work_bytes(count * size_of::<usize>())?;
            slots.data.resize(slots.data.len() + count, usize::MAX);
        }
        let mask = capacity - 1;
        let mut write = start;
        for read in start..end {
            let id = *self.branches.at(read)?;
            let hash = self.parsed.nodes.at(id)?.fingerprint;
            let mut slot = hash_word(hash) & mask;
            // An odd stride visits every slot in a power-of-two table.
            let stride = hash_word(hash >> 32) | 1;
            loop {
                self.ctx.charge(1)?;
                let stored = *slots.at(slot)?;
                if stored == usize::MAX {
                    *slots.at_mut(slot)? = id;
                    *self.branches.at_mut(write)? = id;
                    write += 1;
                    break;
                }
                if self.same(stored, id, &mut pending)? {
                    break;
                }
                slot = slot.wrapping_add(stride) & mask;
            }
        }
        self.branches.data.truncate(write);
        Ok(())
    }

    fn merge_characters(&mut self, left: Kind, right: Kind) -> Result<Option<Class>> {
        let descriptor = |kind: Kind| match kind {
            Kind::Rune(rune, fold) => Some((None, rune, fold)),
            Kind::Class(class) if !class.negated => Some((Some(class), 0, class.fold)),
            _ => None,
        };
        let (Some((a, ar, af)), Some((b, br, bf))) = (descriptor(left), descriptor(right)) else {
            return Ok(None);
        };
        if af != bf {
            return Ok(None);
        }
        let mut mask = |class: Option<Class>, rune| match class {
            Some(class) => Ok(class.ascii()),
            None => Set::Range(rune, rune).ascii(self.ctx, af),
        };
        let ascii = mask(a, ar)? | mask(b, br)?;
        if let (Some(a), Some(b)) = (a, b)
            && a.start() + a.count() == b.start()
        {
            return Ok(Some(Class::new(
                a.start(),
                a.count() + b.count(),
                false,
                af,
                ascii,
            )?));
        }
        let start =
            if let Some(a) = a.filter(|a| a.start() + a.count() == self.parsed.parts.data.len()) {
                a.start()
            } else {
                let start = self.parsed.parts.data.len();
                if let Some(a) = a {
                    for i in 0..a.count() {
                        self.ctx.charge(1)?;
                        self.parsed
                            .parts
                            .push(self.ctx, *self.parsed.parts.at(a.start() + i)?)?;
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
            for i in 0..b.count() {
                self.ctx.charge(1)?;
                self.parsed
                    .parts
                    .push(self.ctx, *self.parsed.parts.at(b.start() + i)?)?;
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
        Ok(Some(Class::new(
            start,
            self.parsed.parts.data.len() - start,
            false,
            af,
            ascii,
        )?))
    }

    fn literal(&mut self, rune: u32) -> Result<()> {
        let fold = self.group()?.flags & FOLD != 0;
        let node = self.node(Kind::Rune(rune, fold))?;
        self.atom(Expression::Node(node))
    }

    fn concatenate(&mut self) -> Result<()> {
        if let Some(last) = self.group()?.last.take() {
            let last = self.resolve(last)?;
            let sequence = match self.group()?.sequence {
                Some(left) => self.node(Kind::Concat(left, last))?,
                None => last,
            };
            self.group()?.sequence = Some(sequence);
        }
        Ok(())
    }

    fn atom(&mut self, expression: Expression) -> Result<()> {
        self.concatenate()?;
        let group = self.group()?;
        group.last = Some(expression);
        group.quantified = false;
        Ok(())
    }

    fn sequence(&mut self) -> Result<Expression> {
        let last = self.group()?.last.take();
        let sequence = self.group()?.sequence.take();
        match (sequence, last) {
            (Some(a), Some(b)) => {
                let b = self.resolve(b)?;
                self.node(Kind::Concat(a, b)).map(Expression::Node)
            }
            (Some(node), None) => Ok(Expression::Node(node)),
            (None, Some(last)) => Ok(last),
            (None, None) => self.node(Kind::Empty).map(Expression::Node),
        }
    }

    fn branch(&mut self, sequence: Expression) -> Result<()> {
        // Nested alternatives are already on the stack, in source order.
        if let Expression::Node(id) = sequence {
            self.branches.push(self.ctx, id)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Expression> {
        let sequence = self.sequence()?;
        let start = self.group()?.first_branch;
        if start == self.branches.data.len() {
            return Ok(sequence);
        }
        self.branch(sequence)?;
        Ok(Expression::Alternatives(start))
    }

    /// Flatten through non-capturing groups until a concatenation, capture
    /// or repeat needs a node. Each branch belongs to just one such list.
    fn resolve(&mut self, expression: Expression) -> Result<usize> {
        let start = match expression {
            Expression::Node(id) => return Ok(id),
            Expression::Alternatives(start) => start,
        };
        self.deduplicate(start)?;
        let (mut result, mut index) = self.next_branch(start)?;
        while index < self.branches.data.len() {
            let (branch, end) = self.next_branch(index)?;
            result = self.node(Kind::Alt(result, branch))?;
            index = end;
        }
        self.branches.data.truncate(start);
        Ok(result)
    }

    /// Returns one branch and the next unread index. All original parts are
    /// present, so a merged class can grow at the tail of the buffer without
    /// moving between branches. Only the finished class needs a fingerprint.
    fn next_branch(&mut self, start: usize) -> Result<(usize, usize)> {
        let first = *self.branches.at(start)?;
        let mut kind = self.parsed.nodes.at(first)?.kind;
        let mut end = start + 1;
        while let Some(&next) = self.branches.data.get(end) {
            self.ctx.charge(1)?;
            let Some(class) = self.merge_characters(kind, self.parsed.nodes.at(next)?.kind)? else {
                break;
            };
            kind = Kind::Class(class);
            end += 1;
        }
        let branch = if end == start + 1 {
            first
        } else {
            self.node(kind)?
        };
        Ok((branch, end))
    }

    /// Applies a repetition operator that begins at `start`.
    fn repeat(&mut self, start: usize, min: usize, max: usize, counted: bool) -> Result<()> {
        // Go reads a lazy `?` before checking the operand.
        let after = self.position + usize::from(self.peek() == Some(b'?'));
        if self.group()?.quantified {
            let previous = self.group()?.repeated;
            return Err(self.syntax(INVALID_REPEAT_OP, previous..after));
        }
        let Some(child) = self.group()?.last.take() else {
            return Err(self.syntax(MISSING_REPEAT_ARGUMENT, start..after));
        };
        let mut greedy = self.group()?.flags & UNGREEDY == 0;
        if self.peek() == Some(b'?') {
            self.position += 1;
            greedy = !greedy;
        }
        let child = self.resolve(child)?;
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
        group.last = Some(Expression::Node(node));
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
        // Resolve any previous operand before this group uses the branch stack.
        self.concatenate()?;
        self.groups.push(
            self.ctx,
            Group::new(flags, capture, self.branches.data.len()),
        )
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
        self.finish_class(start, negated, fold)
    }

    fn finish_class(&mut self, start: usize, negated: bool, fold: bool) -> Result<Class> {
        let parts = self.parsed.parts.data.tail(start)?;
        let mut mask = 0;
        for part in parts {
            self.ctx.charge(1)?;
            let bits = part.set.ascii(self.ctx, fold)?;
            mask |= if part.negated { !bits } else { bits };
        }
        Ok(Class::new(
            start,
            parts.len(),
            negated,
            fold,
            if negated { !mask } else { mask },
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn ascii_masks_agree_with_unicode_membership_for_every_byte() {
        let mut ctx = CallContext::new(CallOptions::default());
        for pattern in [
            r"[a-z0-9_]",
            r"[\x00-\x7f]",
            r"[^\D\s]",
            r"[[:^alpha:][:digit:]]",
            r"[\p{Lu}\p{Zs}]",
            r"[\P{L}]",
            "[Kſ]",
            "[À-界]",
            r"[A-Z]|[a-z]|[[:cntrl:]]",
            r"[[:punct:][:blank:][:xdigit:]]",
            r"\w|[\x7f-\x{100}]",
        ] {
            for flags in ["", "(?i)"] {
                let text = format!("{flags}{pattern}");
                let parsed = parse(&mut ctx, text.as_bytes()).unwrap();
                let Kind::Class(class) = parsed.nodes.data[parsed.root].kind else {
                    panic!("expected class for {text}");
                };
                for rune in 0..128 {
                    assert_eq!(
                        class.matches(&mut ctx, &parsed.parts.data, rune).unwrap(),
                        class
                            .matches_parts(&mut ctx, &parsed.parts.data, rune)
                            .unwrap(),
                        "{text} for {rune}"
                    );
                }
            }
        }
    }

    #[test]
    fn alternation_work_scales_with_the_number_of_branches() {
        fn steps(count: usize, branch: impl Fn(usize) -> String, cost: usize) -> u64 {
            let pattern = (0..count).map(branch).collect::<Vec<_>>().join("|");
            let mut ctx = CallContext::new(CallOptions::default());
            let parsed = parse(&mut ctx, pattern.as_bytes()).unwrap();
            assert_eq!(parsed.nodes.data[parsed.root].cost, cost);
            drop(parsed);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            ctx.stats().steps
        }

        let words = |n| steps(n, |i| format!("w{i:03}"), 5 * n - 1);
        let rune = |i: usize| char::from_u32(0x4000 + u32::try_from(i).unwrap()).unwrap();
        let runes = |n| steps(n, |i| rune(i).to_string(), 1);
        let classes = |n| steps(n, |i| format!("[{}]", rune(i)), 1);
        for (small, large) in [
            (words(500), words(1000)),
            (runes(500), runes(1000)),
            (classes(500), classes(1000)),
        ] {
            assert!(large * 2 < small * 5, "{small} -> {large} steps");
        }
    }

    #[test]
    fn nested_alternatives_share_one_ordered_set_of_branches() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut pattern = "(?:".repeat(1000);
        pattern.push_str("w000");
        for i in 0..1000 {
            pattern.push_str(&format!(")|w{i:03}"));
        }
        let parsed = parse(&mut ctx, pattern.as_bytes()).unwrap();
        assert_eq!(parsed.nodes.data[parsed.root].cost, 4999);
        assert!(ctx.stats().steps < 60_000);
    }

    #[test]
    fn fingerprint_collisions_keep_distinct_alternatives() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut parser = Parser::new(&mut ctx, "");
        let a = parser.node(Kind::Rune('a' as u32, false)).unwrap();
        let b = parser.node(Kind::Rune('b' as u32, false)).unwrap();
        let duplicate = parser.node(Kind::Rune('a' as u32, false)).unwrap();
        parser.parsed.nodes.data[b].fingerprint = parser.parsed.nodes.data[a].fingerprint;
        parser
            .branches
            .extend(parser.ctx, &[a, b, duplicate])
            .unwrap();
        parser.deduplicate(0).unwrap();
        assert_eq!(parser.branches.data, [a, b]);
    }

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
