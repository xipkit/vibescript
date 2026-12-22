use crate::checked::{Access, Checked, convert};
use crate::{CallContext, Error, ErrorKind, Result, Value, budget::Buffer, scan, value::Kind};

fn argument(message: &str) -> Error {
    Error::new(ErrorKind::Argument, message)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Token {
    code: u32,
    raw: bool,
}

impl Token {
    fn read(bytes: &[u8], position: &mut usize) -> Access<Self> {
        let (rune, width, valid) = scan::rune(bytes.tail(*position)?);
        let code = if valid {
            rune as u32
        } else {
            u32::from(*bytes.at(*position)?)
        };
        *position += width;
        Ok(Self { code, raw: !valid })
    }

    fn escaped(ctx: &mut CallContext, bytes: &[u8], position: &mut usize) -> Result<Self> {
        ctx.charge(1)?;
        let token = Self::read(bytes, position)?;
        if token.code == u32::from(b'\\') && !token.raw && *position < bytes.len() {
            ctx.charge(1)?;
            return Ok(Self::read(bytes, position)?);
        }
        Ok(token)
    }

    // Keep malformed bytes in a separate interval above all rune ranges.
    const RAW: u32 = 0x110000;

    fn key(self) -> u32 {
        if self.raw {
            Self::RAW + self.code
        } else {
            self.code
        }
    }

    fn from_key(key: u32) -> Self {
        let raw = key >= Self::RAW;
        Self {
            code: if raw { key - Self::RAW } else { key },
            raw,
        }
    }

    fn encode(self, scratch: &mut [u8; 4]) -> crate::checked::Access<&[u8]> {
        if self.raw {
            scratch[0] = convert(self.code)?;
            Ok(&scratch[..1])
        } else {
            Ok(char::from_u32(self.code)
                .unwrap_or('\u{fffd}')
                .encode_utf8(scratch)
                .as_bytes())
        }
    }
}

#[derive(Clone, Copy)]
struct Span {
    low: u32,
    high: u32,
    base: u64,
}

impl Span {
    fn length(self) -> u64 {
        u64::from(self.high - self.low) + 1
    }

    fn index(self, key: u32) -> u64 {
        self.base.saturating_add(u64::from(key - self.low))
    }

    fn ascii(self) -> u128 {
        if self.low >= 128 {
            return 0;
        }
        (u128::MAX << self.low) & (u128::MAX >> 127u32.saturating_sub(self.high))
    }
}

/// Find the last span starting at or before the lookup position. Charge
/// for the binary search and final comparison before doing either.
fn predecessor(
    ctx: &mut CallContext,
    spans: &[Span],
    before: impl Fn(&Span) -> bool,
) -> Result<Option<Span>> {
    if spans.is_empty() {
        return Ok(None);
    }
    ctx.charge(u64::from(
        usize::BITS - (spans.len() - 1).leading_zeros() + 1,
    ))?;
    let end = spans.partition_point(before);
    Ok(spans.span(0, end)?.last().copied())
}

/// Merge disjoint runs, cutting earlier spans wherever a later one overrides
/// them. Each half retains its original translation indices. Halving bounds
/// the depth by the number of bits in a slice length.
fn overlay(
    ctx: &mut CallContext,
    spans: &[Span],
    out: &mut Buffer<Span>,
    scratch: &mut Buffer<Span>,
) -> Result<()> {
    ctx.charge(1)?;
    if spans.len() <= 1 {
        return out.extend(ctx, spans);
    }
    let mid = spans.len() / 2;
    let start = scratch.data.len();
    overlay(ctx, spans.span(0, mid)?, scratch, out)?;
    let split = scratch.data.len();
    overlay(ctx, spans.tail(mid)?, scratch, out)?;
    let mut earlier = scratch.data.span(start, split)?.iter().copied();
    let mut current = earlier.next();
    for &later in scratch.data.tail(split)? {
        ctx.charge(1)?;
        while let Some(old) = current {
            if old.low > later.high {
                break;
            }
            ctx.charge(1)?;
            if old.low < later.low {
                out.push(
                    ctx,
                    Span {
                        high: old.high.min(later.low - 1),
                        ..old
                    },
                )?;
            }
            if old.high > later.high {
                let low = later.high + 1;
                current = Some(Span {
                    low,
                    base: old.index(low),
                    ..old
                });
                break;
            }
            current = earlier.next();
        }
        out.push(ctx, later)?;
    }
    for span in current.into_iter().chain(earlier) {
        ctx.charge(1)?;
        out.push(ctx, span)?;
    }
    scratch.data.truncate(start);
    Ok(())
}

struct Set {
    spans: Buffer<Span>,
    length: u64,
    complement: bool,
}

impl Set {
    /// Parses the character set `bytes` given to the member `name`, which
    /// its range errors name.
    fn parse(ctx: &mut CallContext, name: &str, bytes: &[u8], complement: bool) -> Result<Self> {
        let complement = complement && bytes.len() > 1 && bytes.first() == Some(&b'^');
        let mut position = usize::from(complement);
        let mut set = Self {
            spans: Buffer::empty(),
            length: 0,
            complement,
        };
        while position < bytes.len() {
            let start = Token::escaped(ctx, bytes, &mut position)?;
            let end = if position + 1 < bytes.len() && bytes.get(position) == Some(&b'-') {
                ctx.charge(1)?;
                position += 1;
                Token::escaped(ctx, bytes, &mut position)?
            } else {
                start
            };
            if start.raw != end.raw {
                return Err(argument(&format!(
                    "string.{name} invalid mixed byte/rune character range"
                )));
            }
            if start.code > end.code {
                return Err(argument(&if start.raw {
                    format!(
                        "string.{name} invalid character range {:02x}-{:02x}",
                        start.code, end.code
                    )
                } else {
                    let rune = |code| char::from_u32(code).unwrap_or('\u{fffd}');
                    format!(
                        "string.{name} invalid character range {}-{}",
                        rune(start.code),
                        rune(end.code)
                    )
                }));
            }
            let span = Span {
                low: start.key(),
                high: end.key(),
                base: set.length,
            };
            set.length = set.length.saturating_add(span.length());
            set.spans.push(ctx, span)?;
        }
        Ok(set)
    }

    /// Resolve each ASCII character once. Later spans override earlier ones.
    fn translate_ascii(
        &self,
        ctx: &mut CallContext,
        to: &Set,
        translations: &mut [Option<Token>; 128],
    ) -> Result<()> {
        if self.complement {
            translations.fill(to.at(ctx, u64::MAX)?);
            return Ok(());
        }
        let mut seen = 0;
        for &span in self.spans.data.iter().rev() {
            ctx.charge(1)?;
            let mask = span.ascii();
            let mut pending = mask & !seen;
            seen |= mask;
            while pending != 0 {
                let code = pending.trailing_zeros();
                *translations.at_mut(code as usize)? = to.at(ctx, span.index(code))?;
                pending &= pending - 1;
            }
        }
        Ok(())
    }

    /// Compile membership into an ASCII bitset and disjoint non-ASCII spans.
    fn into_source(mut self, ctx: &mut CallContext) -> Result<Source> {
        let mut ascii = 0;
        let mut sorted = true;
        let mut kept = 0;
        let mut previous = 0;
        for i in 0..self.spans.data.len() {
            ctx.charge(1)?;
            let span = *self.spans.at(i)?;
            ascii |= span.ascii();
            if span.high >= 128 {
                sorted &= kept == 0 || previous < span.low;
                previous = span.high;
                *self.spans.at_mut(kept)? = span;
                kept += 1;
            }
        }
        self.spans.data.truncate(kept);
        if self.complement {
            ascii = !ascii;
        }
        if !sorted {
            let mut out = Buffer::empty();
            overlay(ctx, &self.spans.data, &mut out, &mut Buffer::empty())?;
            self.spans = out;
        }
        Ok(Source {
            ascii,
            spans: self.spans,
            complement: self.complement,
        })
    }

    /// Look up a replacement by its position in the original sequence.
    fn at(&self, ctx: &mut CallContext, index: u64) -> Result<Option<Token>> {
        if self.length == 0 {
            return Ok(None);
        }
        let index = index.min(self.length - 1);
        let span = predecessor(ctx, &self.spans.data, |span| span.base <= index)?
            .ok_or(crate::checked::violation("replacement index out of range"))?;
        Ok(Some(Token::from_key(
            span.low + convert::<u32, _>(index - span.base)?,
        )))
    }
}

struct Source {
    ascii: u128,
    spans: Buffer<Span>,
    complement: bool,
}

impl Source {
    fn index(&self, ctx: &mut CallContext, token: Token) -> Result<Option<u64>> {
        let key = token.key();
        let found = predecessor(ctx, &self.spans.data, |span| span.low <= key)?
            .filter(|span| key <= span.high);
        Ok(if self.complement {
            found.is_none().then_some(u64::MAX)
        } else {
            found.map(|span| span.index(key))
        })
    }
}

struct Pattern {
    sources: Buffer<Source>,
    replacement: Option<Set>,
    ascii: u128,
    translations: [Option<Token>; 128],
}

impl Pattern {
    fn parse(
        ctx: &mut CallContext,
        name: &str,
        operation: Operation,
        args: &[Value],
    ) -> Result<Self> {
        let translate = matches!(operation, Operation::Translate);
        let mut sources = Buffer::with_capacity(ctx, if translate { 1 } else { args.len() })?;
        let mut ascii = u128::MAX;
        let mut replacement = None;
        let mut translations = [None; 128];
        if translate {
            let [Value(Kind::Bytes(from)), Value(Kind::Bytes(to))] = args else {
                return Err(argument(&format!(
                    "string.{name} character sets must be strings"
                )));
            };
            let from = Set::parse(ctx, name, from.data(), true)?;
            let to = Set::parse(ctx, name, to.data(), false)?;
            from.translate_ascii(ctx, &to, &mut translations)?;
            let source = from.into_source(ctx)?;
            ascii = source.ascii;
            sources.data.push(source);
            replacement = Some(to);
        } else {
            for arg in args {
                ctx.charge(1)?;
                let Kind::Bytes(bytes) = &arg.0 else {
                    return Err(argument(&format!(
                        "string.{name} character set must be string"
                    )));
                };
                let source = Set::parse(ctx, name, bytes.data(), true)?.into_source(ctx)?;
                ascii &= source.ascii;
                sources.data.push(source);
            }
        }
        Ok(Self {
            sources,
            replacement,
            ascii,
            translations,
        })
    }

    fn matches(&self, ctx: &mut CallContext, token: Token) -> Result<bool> {
        if token.code < 128 {
            return Ok(self.ascii & (1 << token.code) != 0);
        }
        for set in &self.sources.data {
            ctx.charge(1)?;
            if set.index(ctx, token)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn translate(&self, ctx: &mut CallContext, token: Token) -> Result<Option<Token>> {
        if token.code < 128 {
            if self.ascii & (1 << token.code) != 0 {
                return Ok(*self.translations.at(token.code as usize)?);
            }
        } else if let Some(index) = self.sources.at(0)?.index(ctx, token)? {
            let to = self.replacement.as_ref().ok_or(crate::checked::violation(
                "translation needs a replacement set",
            ))?;
            return to.at(ctx, index);
        }
        Ok(Some(token))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Operation {
    Count,
    Delete,
    Translate,
    Squeeze,
}

fn walk(
    ctx: &mut CallContext,
    operation: Operation,
    pattern: &Pattern,
    bytes: &[u8],
    mut emit: impl FnMut(&mut CallContext, &[u8]) -> Result<()>,
) -> Result<usize> {
    let mut position = 0;
    let mut previous = None;
    let mut count = 0;
    while position < bytes.len() {
        ctx.charge(1)?;
        let token = Token::read(bytes, &mut position)?;
        let output = match operation {
            Operation::Count => {
                count += usize::from(pattern.matches(ctx, token)?);
                None
            }
            Operation::Delete => (!pattern.matches(ctx, token)?).then_some(token),
            Operation::Translate => pattern.translate(ctx, token)?,
            Operation::Squeeze => {
                let repeated = previous == Some(token) && pattern.matches(ctx, token)?;
                previous = Some(token);
                (!repeated).then_some(token)
            }
        };
        if let Some(token) = output {
            emit(ctx, token.encode(&mut [0; 4])?)?;
        }
    }
    Ok(count)
}

impl Operation {
    /// Resolves a character set operation, including its bang form.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "count" => Self::Count,
            "delete" | "delete!" => Self::Delete,
            "tr" | "tr!" => Self::Translate,
            "squeeze" | "squeeze!" => Self::Squeeze,
            _ => return None,
        })
    }
}

pub(crate) fn call(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
    block: bool,
) -> Result<Option<Value>> {
    if !matches!(receiver.0, Kind::Bytes(_)) {
        return Ok(None);
    }
    let Some(operation) = Operation::parse(name) else {
        return Ok(None);
    };
    method(ctx, operation, name, receiver, args, keywords, block).map(Some)
}

/// Applies an already resolved character set operation.
pub(crate) fn method(
    ctx: &mut CallContext,
    operation: Operation,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
    block: bool,
) -> Result<Value> {
    let Kind::Bytes(bytes) = &receiver.0 else {
        return Err(crate::checked::internal("string receiver expected"));
    };
    ctx.charge(1)?;
    match operation {
        Operation::Count | Operation::Delete if args.is_empty() => {
            return Err(argument(&format!(
                "string.{name} expects at least one character set"
            )));
        }
        Operation::Translate if args.len() != 2 => {
            return Err(argument(&format!(
                "string.{name} expects source and replacement character sets"
            )));
        }
        _ => {}
    }
    if keywords {
        return Err(argument(&format!(
            "string.{name} does not take keyword arguments"
        )));
    }
    if block {
        return Err(argument(&format!("string.{name} does not accept a block")));
    }
    let pattern = Pattern::parse(ctx, name, operation, args)?;
    if matches!(operation, Operation::Count) {
        let count = walk(ctx, operation, &pattern, bytes.data(), |_, _| Ok(()))?;
        return Ok(Value::int(crate::numeric::to_i64(count)));
    }
    let mut length = 0_usize;
    let mut changed = false;
    walk(ctx, operation, &pattern, bytes.data(), |ctx, piece| {
        let Some(end) = length.checked_add(piece.len()) else {
            return ctx.fail(ErrorKind::Memory, "character-set output size overflow");
        };
        changed |= bytes.data().get(length..end) != Some(piece);
        length = end;
        Ok(())
    })?;
    let bang = name.ends_with('!');
    if !changed && length == bytes.data().len() {
        return Ok(if bang { Value::nil() } else { receiver.clone() });
    }
    let mut output = Buffer::with_capacity(ctx, length)?;
    walk(ctx, operation, &pattern, bytes.data(), |ctx, piece| {
        output.extend(ctx, piece)
    })?;
    Value::from_bytes(ctx, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Limits};

    #[test]
    fn wide_ranges_keep_one_span_instead_of_expanding_codepoints() {
        let mut ctx = CallContext::new(CallOptions::default());
        let set = Set::parse(&mut ctx, "count", "\0-\u{10ffff}".as_bytes(), false).unwrap();
        assert_eq!(set.length, 0x110000);
        assert_eq!(set.spans.data.len(), 1);
        assert!(ctx.stats().peak_memory_bytes < 256);
        assert_eq!(
            set.at(&mut ctx, 0xd800)
                .unwrap()
                .unwrap()
                .encode(&mut [0; 4])
                .unwrap(),
            "�".as_bytes()
        );
        assert_eq!(set.at(&mut ctx, u64::MAX).unwrap().unwrap().code, 0x10ffff);
        drop(set);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn overlapping_ranges_use_the_last_position_in_the_unexpanded_source() {
        let mut ctx = CallContext::new(CallOptions::default());
        let ranges = [
            ('x', 'Ā'),
            ('À', 'Ö'),
            ('~', 'È'),
            ('Ô', 'Ü'),
            ('y', 'z'),
            ('É', 'Ê'),
        ];
        let mut from = String::new();
        let mut expanded = Vec::new();
        for (low, high) in ranges {
            from.push_str(&format!("{low}-{high}"));
            expanded.extend(low..=high);
        }
        let to: Vec<char> = ('0'..='9').chain('α'..='ω').chain('一'..='龥').collect();
        let args = [Value::bytes(from), Value::bytes("0-9α-ω一-龥")];
        let pattern = Pattern::parse(&mut ctx, "tr", Operation::Translate, &args).unwrap();
        for ch in '\0'..='ā' {
            let last = expanded.iter().rposition(|&c| c == ch);
            let expected = last.map_or(ch, |index| to[index]);
            let token = Token::from_key(ch as u32);
            assert_eq!(
                pattern.translate(&mut ctx, token).unwrap(),
                Some(Token::from_key(expected as u32)),
                "{ch:?}"
            );
        }
    }

    #[test]
    fn raw_byte_ranges_do_not_overlap_runes_with_the_same_code() {
        let mut ctx = CallContext::new(CallOptions::default());
        let args = [
            Value::bytes(b"\xfc-\xff\xc3\xbc-\xc3\xbf\xfe"),
            Value::bytes("1-9"),
        ];
        let input = Value::bytes(b"\xff\xc3\xbf\xfe\xc3\xbe\xfc\xc3\xbc");
        let result = call(&mut ctx, "tr", &input, &args, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(result.as_bytes(), Some(b"489715".as_slice()));
    }

    #[test]
    fn unchanged_results_reuse_input_storage_and_release_set_scratch() {
        for (method, args) in [
            ("count", vec![Value::bytes("z")]),
            ("delete", vec![Value::bytes("z")]),
            ("delete!", vec![Value::bytes("z")]),
            ("tr", vec![Value::bytes("^a"), Value::bytes("x")]),
            ("tr!", vec![Value::bytes("a"), Value::bytes("a")]),
            ("squeeze", vec![Value::bytes("z")]),
            ("squeeze!", vec![Value::bytes("z")]),
        ] {
            let mut ctx = CallContext::new(CallOptions::default());
            let input = ctx.import(&Value::bytes(vec![b'a'; 32768])).unwrap();
            let before = ctx.stats().retained_memory_bytes;
            let result = call(&mut ctx, method, &input, &args, false, false)
                .unwrap()
                .unwrap();
            assert_eq!(ctx.stats().retained_memory_bytes, before, "{method}");
            assert!(ctx.stats().peak_memory_bytes < before + 2048, "{method}");
            if method.ends_with('!') {
                assert!(matches!(result.0, Kind::Nil));
            }
            drop(input);
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                if method == "count" || method.ends_with('!') {
                    0
                } else {
                    before
                }
            );
            drop(result);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn parser_and_expansion_failures_release_scratch_and_latch_exhaustion() {
        for (limits, expected) in [
            (
                Limits {
                    steps: Some(64),
                    ..Limits::default()
                },
                ErrorKind::Steps,
            ),
            (
                Limits {
                    memory_bytes: Some(1024),
                    ..Limits::default()
                },
                ErrorKind::Memory,
            ),
        ] {
            let mut ctx = CallContext::new(CallOptions {
                limits,
                ..CallOptions::default()
            });
            let args = [Value::bytes("a".repeat(8192))];
            let error =
                call(&mut ctx, "count", &Value::bytes(""), &args, false, false).unwrap_err();
            assert_eq!(error.kind, expected);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.charge(0).unwrap_err().kind, expected);
        }
        let mut ctx = CallContext::new(CallOptions::default());
        let args = [
            Value::bytes("x".repeat(1024)),
            Value::bytes(format!("{}z-a", "a".repeat(1024))),
        ];
        let error = call(&mut ctx, "delete", &Value::bytes(""), &args, false, false).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Argument);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        ctx.charge(1).unwrap();

        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                memory_bytes: Some(32768 + 1024),
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let input = ctx.import(&Value::bytes(vec![b'a'; 32768])).unwrap();
        let before = ctx.stats().retained_memory_bytes;
        let args = [Value::bytes("a"), Value::bytes("🙂")];
        let error = call(&mut ctx, "tr", &input, &args, false, false).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Memory);
        assert_eq!(ctx.stats().retained_memory_bytes, before);
        assert!(ctx.stats().peak_memory_bytes < before + 1024);
        assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);
        drop(input);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn ascii_lookups_bound_both_passes_and_interruption_releases_output() {
        let text = Value::bytes(format!("{}a", "z".repeat(512)));
        let set: String = (0..128)
            .map(|i| char::from_u32(0x3000 + i).unwrap())
            .chain(['z'])
            .collect();
        let set = Value::bytes(set);
        let mut ctx = CallContext::new(CallOptions::default());
        let result = call(
            &mut ctx,
            "count",
            &text,
            std::slice::from_ref(&set),
            false,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.as_int(), Some(512));
        let count_steps = ctx.stats().steps;
        assert!(count_steps < 1024);
        for (method, args) in [
            ("delete", vec![set.clone()]),
            ("tr", vec![set.clone(), Value::bytes("X")]),
            ("squeeze", vec![set.clone()]),
        ] {
            let mut complete = CallContext::new(CallOptions::default());
            let value = call(&mut complete, method, &text, &args, false, false)
                .unwrap()
                .unwrap();
            assert!(complete.stats().steps > count_steps * 3 / 2, "{method}");
            assert!(complete.stats().steps < 3072, "{method}");
            drop(value);
            assert_eq!(complete.stats().retained_memory_bytes, 0);

            let mut limited = CallContext::new(CallOptions {
                limits: Limits {
                    steps: Some(count_steps * 3 / 2),
                    ..Limits::default()
                },
                ..CallOptions::default()
            });
            let error = call(&mut limited, method, &text, &args, false, false).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Steps, "{method}");
            assert_eq!(limited.stats().retained_memory_bytes, 0);
            assert_eq!(limited.charge(0).unwrap_err().kind, ErrorKind::Steps);
        }
    }

    #[test]
    fn cancelled_and_expired_calls_stop_before_parsing_even_empty_inputs() {
        for source in ["", "aa"] {
            for method in [
                "count", "delete", "delete!", "tr", "tr!", "squeeze", "squeeze!",
            ] {
                for kind in [ErrorKind::Cancelled, ErrorKind::Deadline] {
                    let mut options = CallOptions::default();
                    if kind == ErrorKind::Deadline {
                        options.deadline = Some(std::time::Instant::now());
                    } else {
                        options.cancellation.cancel();
                    }
                    let mut ctx = CallContext::new(options);
                    let args = [Value::bytes("a"), Value::bytes("b")];
                    let args = if method.starts_with("tr") {
                        &args[..]
                    } else {
                        &args[..1]
                    };
                    let error = call(&mut ctx, method, &Value::bytes(source), args, false, false)
                        .unwrap_err();
                    assert_eq!(error.kind, kind);
                    assert_eq!(ctx.stats().peak_memory_bytes, 0);
                    assert_eq!(ctx.charge(0).unwrap_err().kind, kind);
                }
            }
        }
    }
}
