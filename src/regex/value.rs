use super::{
    Program, Search,
    parse::Part,
    plan::Plan,
    program::{Instruction, View},
};
use crate::checked::{Access, Checked, violation};
use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::{Buffer, Charge},
    ops,
    value::Kind,
};
use std::sync::Arc;

#[derive(Debug)]
struct Code {
    instructions: Vec<Instruction>,
    parts: Vec<Part>,
    names: Vec<(usize, usize)>,
    plan: Plan,
    start: usize,
    minimum: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flags {
    None,
    IgnoreCase,
    Multiline,
    Both,
}

impl Flags {
    fn new(bits: u8) -> Access<Self> {
        match bits {
            0 => Ok(Self::None),
            1 => Ok(Self::IgnoreCase),
            2 => Ok(Self::Multiline),
            3 => Ok(Self::Both),
            _ => Err(violation("regex flags contain unsupported bits")),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Regex {
    pub source: Value,
    pattern: Value,
    flags: Flags,
    code: Arc<Code>,
    header: Option<Charge>,
    _metadata: Option<Charge>,
    _storage: Option<Charge>,
}

impl Regex {
    /// Compiles a regex value for `method`, the operation named in its errors.
    pub fn compile(ctx: &mut CallContext, source: Value, flags: u8, method: &str) -> Result<Value> {
        let canonical_flags = Flags::new(flags)?;
        if source.require_bytes()?.len() > super::MAX_PATTERN {
            return super::pattern_limit(ctx, method);
        }
        let source = ctx.import(&source)?;
        let pattern = if flags == 0 {
            source.clone()
        } else {
            let mut bytes = Buffer::with_capacity(ctx, source.require_bytes()?.len() + 8)?;
            if flags & 1 != 0 {
                bytes.extend(ctx, b"(?i)")?;
            }
            if flags & 2 != 0 {
                bytes.extend(ctx, b"(?s)")?;
            }
            bytes.extend(ctx, source.require_bytes()?)?;
            Value::from_bytes(ctx, bytes)?
        };
        let program = Program::compile_limit(ctx, pattern, super::MAX_PATTERN + 8, method)?;
        let header = ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
        let metadata = ctx.reserve(size_of::<Code>() + 2 * size_of::<usize>())?;
        let (instructions, mut storage) = program.instructions.into_parts();
        let (parts, b) = program.parts.into_parts();
        let (names, c) = program.names.into_parts();
        Charge::merge(&mut storage, b);
        Charge::merge(&mut storage, c);
        Charge::merge(&mut storage, program.plan_storage);
        Ok(Value(Kind::Regex(Arc::new(Self {
            source,
            pattern: program.source,
            flags: canonical_flags,
            code: Arc::new(Code {
                instructions,
                parts,
                names,
                start: program.start,
                plan: program.plan,
                minimum: program.minimum,
            }),
            header,
            _metadata: metadata,
            _storage: storage,
        }))))
    }

    pub fn import(ctx: &mut CallContext, value: &Arc<Self>) -> Result<Arc<Self>> {
        if ctx.owns(&value.header) {
            return Ok(value.clone());
        }
        let source = ctx.import(&value.source)?;
        let pattern = if value.flags == Flags::None {
            source.clone()
        } else {
            ctx.import(&value.pattern)?
        };
        let header = ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
        let metadata = ctx.reserve(size_of::<Code>() + 2 * size_of::<usize>())?;
        let storage = ctx.reserve(
            value.code.instructions.capacity() * size_of::<Instruction>()
                + value.code.parts.capacity() * size_of::<Part>()
                + value.code.names.capacity() * size_of::<(usize, usize)>()
                + value.code.plan.storage_bytes(),
        )?;
        Ok(Arc::new(Self {
            source,
            pattern,
            flags: value.flags,
            code: value.code.clone(),
            header,
            _metadata: metadata,
            _storage: storage,
        }))
    }

    pub fn flags(&self) -> &'static str {
        match self.flags {
            Flags::None => "",
            Flags::IgnoreCase => "i",
            Flags::Multiline => "m",
            Flags::Both => "im",
        }
    }

    /// Borrows the compiled regex, checking that its retained pattern is text.
    pub(super) fn view(&self) -> Access<View<'_>> {
        Ok(View {
            instructions: &self.code.instructions,
            parts: &self.code.parts,
            names: &self.code.names,
            source: self
                .pattern
                .as_bytes()
                .ok_or(violation("compiled regex pattern must be bytes"))?,
            start: self.code.start,
            plan: &self.code.plan,
            minimum: self.code.minimum,
        })
    }

    pub fn equal(&self, ctx: &mut CallContext, other: &Self) -> Result<bool> {
        Ok(self.flags == other.flags
            && crate::bytes::bytes_equal(
                ctx,
                self.source.require_bytes()?,
                other.source.require_bytes()?,
            )?)
    }

    /// Tests `text` for a match; `method` names an oversized text as Go does.
    pub fn matches(&self, ctx: &mut CallContext, text: &Value, method: &str) -> Result<bool> {
        if !matches!(text.0, Kind::Bytes(_)) {
            return Ok(false);
        }
        let bytes = text.require_bytes()?;
        super::text_limit(ctx, bytes, method, "text")?;
        Search::one(ctx, self.view()?, false, bytes, 0, |_, found| {
            Ok(found.is_some())
        })
    }

    pub fn render(
        &self,
        ctx: &mut CallContext,
        mut emit: impl FnMut(&mut CallContext, &[u8]) -> Result<()>,
    ) -> Result<()> {
        emit(ctx, b"/")?;
        let mut slashes = 0usize;
        let hex = b"0123456789abcdef";
        for &byte in self.source.require_bytes()? {
            ctx.charge(1)?;
            let one = [byte];
            match byte {
                b'/' if slashes.is_multiple_of(2) => emit(ctx, b"\\/")?,
                7 => emit(ctx, b"\\a")?,
                9 => emit(ctx, b"\\t")?,
                10 => emit(ctx, b"\\n")?,
                11 => emit(ctx, b"\\v")?,
                12 => emit(ctx, b"\\f")?,
                13 => emit(ctx, b"\\r")?,
                0..=31 | 127 => {
                    let bytes = [
                        b'\\',
                        b'x',
                        b'{',
                        *hex.at(usize::from(byte / 16))?,
                        *hex.at(usize::from(byte % 16))?,
                        b'}',
                    ];
                    if byte < 16 {
                        emit(ctx, b"\\x{")?;
                        emit(ctx, &bytes[4..])?;
                    } else {
                        emit(ctx, &bytes)?;
                    }
                }
                _ => emit(ctx, &one)?,
            }
            slashes = if byte == b'\\' { slashes + 1 } else { 0 };
        }
        emit(ctx, b"/")?;
        emit(ctx, self.flags().as_bytes())
    }

    pub fn text(&self, ctx: &mut CallContext) -> Result<Value> {
        let mut size = 0;
        self.render(ctx, |ctx, piece| {
            size += piece.len();
            ctx.check_memory(crate::value::Bytes::buffered_bytes(size))
        })?;
        let mut bytes = Buffer::with_capacity(ctx, size)?;
        self.render(ctx, |ctx, piece| bytes.extend(ctx, piece))?;
        Value::from_bytes(ctx, bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Constructor {
    New,
    Union,
    Escape,
}

impl Constructor {
    pub fn name(self) -> &'static str {
        match self {
            Self::New => "Regexp.new",
            Self::Union => "Regexp.union",
            Self::Escape => "Regexp.escape",
        }
    }
    pub fn call(
        self,
        ctx: &mut CallContext,
        args: &[Value],
        keywords: &[(Value, Value)],
        block: bool,
    ) -> Result<Value> {
        let name = self.name();
        let argument = |message: String| Error::new(ErrorKind::Argument, message);
        if !keywords.is_empty() {
            return Err(argument(format!(
                "{name} does not accept keyword arguments"
            )));
        }
        if block {
            return Err(argument(format!("{name} does not accept blocks")));
        }
        let shape = match self {
            Self::New => "expects a pattern",
            _ => "expects a string",
        };
        if self != Self::Union && args.len() != 1 {
            return Err(argument(format!("{name} {shape}")));
        }
        for arg in args {
            ctx.charge(1)?;
            if !matches!(arg.0, Kind::Bytes(_)) {
                return Err(Error::new(
                    ErrorKind::Type,
                    match self {
                        Self::New => "Regexp.new pattern must be string".to_owned(),
                        Self::Union => "Regexp.union expects string patterns".to_owned(),
                        _ => format!("{name} {shape}"),
                    },
                ));
            }
        }
        if self == Self::New {
            return Regex::compile(ctx, args.at(0)?.clone(), 0, self.name());
        }
        if self == Self::Union && args.is_empty() {
            return Regex::compile(ctx, Value::bytes_from_slice(b"[^\\s\\S]"), 0, self.name());
        }
        let limit = if self == Self::Union {
            super::MAX_PATTERN
        } else {
            usize::MAX - crate::value::Bytes::header_bytes()
        };
        let mut size = args.len().saturating_sub(1);
        let exceeded = || {
            if self == Self::Union {
                format!(
                    "Regexp.union pattern exceeds limit {} bytes",
                    super::MAX_PATTERN
                )
            } else {
                format!("{name} output exceeds limit {} bytes", i64::MAX)
            }
        };
        if size > limit {
            return ctx.guard(ErrorKind::Memory, &exceeded());
        }
        for arg in args {
            for &byte in arg.require_bytes()? {
                ctx.charge(1)?;
                let width = 1 + usize::from(meta(byte));
                if width > limit - size {
                    return ctx.guard(ErrorKind::Memory, &exceeded());
                }
                size += width;
            }
        }
        let text = if args.len() == 1 && size == args.at(0)?.require_bytes()?.len() {
            args.at(0)?.clone()
        } else {
            let mut output = Buffer::with_capacity(ctx, size)?;
            for (index, arg) in args.iter().enumerate() {
                if index != 0 {
                    output.push(ctx, b'|')?;
                }
                for &byte in arg.require_bytes()? {
                    ctx.charge(1)?;
                    if meta(byte) {
                        output.push(ctx, b'\\')?;
                    }
                    output.push(ctx, byte)?;
                }
            }
            Value::from_bytes(ctx, output)?
        };
        if self == Self::Union {
            Regex::compile(ctx, text, 0, self.name())
        } else {
            Ok(text)
        }
    }
}

fn meta(byte: u8) -> bool {
    b"\\.+*?()|[]{}^$".contains(&byte)
}

pub(crate) fn member(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
    block: bool,
) -> Result<Option<Value>> {
    if name == "fetch"
        && let Kind::Hash(hash) = &receiver.0
        && hash.tag == crate::hash::Tag::Match
    {
        return super::matches::fetch(ctx, hash, args, keywords, block).map(Some);
    }
    let Kind::Regex(regex) = &receiver.0 else {
        return Ok(None);
    };
    let result = match name {
        "to_s" => return Err(Error::new(ErrorKind::Name, "unknown regex method to_s")),
        "source" | "flags" => {
            if !args.is_empty() {
                return Err(Error::new(
                    ErrorKind::Argument,
                    format!("regex.{name} does not take arguments"),
                ));
            }
            if name == "source" {
                regex.source.clone()
            } else {
                ctx.bytes(regex.flags().as_bytes())?
            }
        }
        "match" | "match?" => {
            if keywords {
                return Err(Error::new(
                    ErrorKind::Argument,
                    format!("regex.{name} does not accept keyword arguments"),
                ));
            }
            if args.len() != 1 {
                return Err(Error::new(
                    ErrorKind::Argument,
                    format!("regex.{name} expects text"),
                ));
            }
            if !matches!(args.at(0)?.0, Kind::Bytes(_)) {
                return Err(Error::new(
                    ErrorKind::Type,
                    format!("regex.{name} text must be string"),
                ));
            }
            if name == "match" {
                super::operations::first(ctx, regex, args.at(0)?, 0, "regex.match")?
            } else {
                Value::boolean(regex.matches(ctx, args.at(0)?, "regex.match?")?)
            }
        }
        "inspect" => {
            crate::arguments::nullary("regex.inspect", args, keywords, block)?;
            regex.text(ctx)?
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

pub(crate) fn binary(ctx: &mut CallContext, op: &str, a: &Value, b: &Value) -> Result<Value> {
    let (regex, text) = match (&a.0, &b.0) {
        (Kind::Regex(regex), Kind::Bytes(_)) => (regex, b),
        (Kind::Bytes(_), Kind::Regex(regex)) => (regex, a),
        _ => {
            return Err(Error::new(
                ErrorKind::Type,
                format!("{op} expects a string and a regex operand"),
            ));
        }
    };
    let bytes = text.require_bytes()?;
    super::text_limit(ctx, bytes, op, "text")?;
    Search::one(ctx, regex.view()?, false, bytes, 0, |ctx, found| {
        if op == "!~" {
            return Ok(Value::boolean(found.is_none()));
        }
        match found {
            Some(found) => Ok(Value::int(crate::numeric::to_i64(
                ops::runes(ctx, bytes.span(0, *found.at(0)?)?)?.0,
            ))),
            None => Ok(Value::nil()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn imports_share_code_without_retaining_another_calls_charges() {
        for flags in [0, 3] {
            let mut first = CallContext::new(CallOptions::default());
            let original = Regex::compile(
                &mut first,
                Value::bytes(b"(?<x>a+)(b)?"),
                flags,
                "Regexp.new",
            )
            .unwrap();
            let mut second = CallContext::new(CallOptions::default());
            let imported = second.import(&original).unwrap();
            let (Kind::Regex(a), Kind::Regex(b)) = (&original.0, &imported.0) else {
                panic!("unexpected test fixture")
            };
            assert!(Arc::ptr_eq(&a.code, &b.code));
            let savings = usize::from(flags != 0)
                * (crate::value::Bytes::header_bytes()
                    - crate::value::Bytes::shared_header_bytes());
            assert_eq!(
                first.stats().retained_memory_bytes - savings,
                second.stats().retained_memory_bytes
            );
            drop(original);
            assert_eq!(first.stats().retained_memory_bytes, 0);
            assert!(second.stats().retained_memory_bytes > 0);
            let Kind::Regex(regex) = &imported.0 else {
                panic!("unexpected test fixture")
            };
            assert!(
                regex
                    .matches(&mut second, &Value::bytes(b"aab"), "regex.match?")
                    .unwrap()
            );
            drop(imported);
            second.regex_search = None;
            assert_eq!(second.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn compiled_values_reuse_storage_and_search_scratch() {
        let mut ctx = CallContext::new(CallOptions::default());
        let value =
            Regex::compile(&mut ctx, Value::bytes(b"(?<x>a+)(b)?"), 0, "Regexp.new").unwrap();
        let baseline = ctx.stats().retained_memory_bytes;
        let Kind::Regex(regex) = &value.0 else {
            panic!("unexpected test fixture")
        };
        assert!(
            regex
                .matches(&mut ctx, &Value::bytes(b"aaab"), "regex.match?")
                .unwrap()
        );
        let warmed = ctx.stats();
        for _ in 0..100 {
            assert!(
                regex
                    .matches(&mut ctx, &Value::bytes(b"aaab"), "regex.match?")
                    .unwrap()
            );
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                warmed.retained_memory_bytes
            );
            assert_eq!(ctx.stats().peak_memory_bytes, warmed.peak_memory_bytes);
        }
        ctx.regex_search = None;
        assert_eq!(ctx.stats().retained_memory_bytes, baseline);
        drop(value);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
