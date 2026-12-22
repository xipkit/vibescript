use super::{
    matches,
    program::View,
    search::{ABSENT, Search},
    value::Regex,
};
use crate::checked::{Access, Checked, violation};
use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::Buffer,
    iteration::Progress,
    ops, scan,
    value::{Heap, Kind},
};
use std::sync::Arc;

/// Reads a string or regex pattern for `method`, which names compile errors.
pub(super) fn pattern(ctx: &mut CallContext, value: &Value, method: &str) -> Result<Arc<Regex>> {
    let value = match &value.0 {
        Kind::Regex(_) => ctx.import(value)?,
        Kind::Bytes(_) => Regex::compile(ctx, value.clone(), 0, method)?,
        _ => {
            return Err(Error::new(
                ErrorKind::Type,
                format!("{method} pattern must be string or regex"),
            ));
        }
    };
    let Kind::Regex(regex) = value.0 else {
        return Err(crate::checked::internal("compiled pattern must be a regex"));
    };
    Ok(regex)
}

fn arguments(
    ctx: &mut CallContext,
    single: bool,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
) -> Result<(Arc<Regex>, i64)> {
    let method = if single {
        "string.match"
    } else {
        "string.scan"
    };
    let valid = if single {
        (1..=2).contains(&args.len())
    } else {
        args.len() == 1
    };
    if keywords {
        return Err(Error::new(
            ErrorKind::Argument,
            format!("{method} does not accept keyword arguments"),
        ));
    }
    if !valid {
        return Err(Error::new(
            ErrorKind::Argument,
            if single {
                "string.match expects a pattern and optional offset"
            } else {
                "string.scan expects exactly one pattern"
            },
        ));
    }
    if !matches!(args.at(0)?.0, Kind::Bytes(_) | Kind::Regex(_)) {
        return Err(Error::new(
            ErrorKind::Type,
            format!("{method} pattern must be string or regex"),
        ));
    }
    if matches!(&args.at(0)?.0, Kind::Bytes(bytes) if bytes.data().len() > super::MAX_PATTERN) {
        return super::pattern_limit(ctx, method);
    }
    super::text_limit(ctx, receiver.require_bytes()?, method, "text")?;
    let offset = if args.len() == 2 {
        crate::sequence::integer(args.at(1)?).map_err(|mut error| {
            error.message = "string.match offset must be integer".to_owned();
            error
        })?
    } else {
        0
    };
    Ok((pattern(ctx, args.at(0)?, method)?, offset))
}

fn offset(ctx: &mut CallContext, subject: &Value, offset: i64) -> Result<Option<usize>> {
    let storage = subject.require_byte_storage()?;
    let text = storage.data();
    let offset = if offset < 0 {
        let length = storage.runes(ctx)?.0;
        let Ok(effective) = u64::try_from(length as i128 + i128::from(offset)) else {
            return Ok(None);
        };
        effective
    } else {
        offset.unsigned_abs()
    };
    let count = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(text.len());
    storage.rune_offset(ctx, count).map(Some)
}

pub(super) fn first(
    ctx: &mut CallContext,
    regex: &Regex,
    subject: &Value,
    start: i64,
    method: &str,
) -> Result<Value> {
    let text = subject.require_bytes()?;
    super::text_limit(ctx, text, method, "text")?;
    let Some(start) = offset(ctx, subject, start)? else {
        return Ok(Value::nil());
    };
    let program = regex.view()?;
    Search::one(ctx, program, true, text, start, |ctx, found| match found {
        Some(indices) => matches::data(ctx, program, subject, indices),
        None => Ok(Value::nil()),
    })
}

pub(crate) fn member(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
) -> Result<Option<Value>> {
    if !matches!(receiver.0, Kind::Bytes(_)) || !matches!(name, "match" | "scan") {
        return Ok(None);
    }
    search(ctx, name == "match", receiver, args, keywords).map(Some)
}

/// Runs the blockless match or scan operation.
pub(crate) fn search(
    ctx: &mut CallContext,
    single: bool,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
) -> Result<Value> {
    let (regex, start) = arguments(ctx, single, receiver, args, keywords)?;
    if single {
        first(ctx, &regex, receiver, start, "string.match")
    } else {
        materialize(ctx, &regex, receiver)
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    position: usize,
    previous_end: Option<usize>,
    done: bool,
}

impl Cursor {
    pub(super) fn next(
        &mut self,
        ctx: &mut CallContext,
        search: &mut Search,
        program: View<'_>,
        text: &[u8],
    ) -> Result<Option<super::search::Captures>> {
        while !self.done {
            ctx.charge(1)?;
            let Some(indices) = search.find(ctx, program, text, self.position)? else {
                self.done = true;
                return Ok(None);
            };
            let start = *indices.at(0)?;
            let end = *indices.at(1)?;
            let accepted = start != end || self.previous_end != Some(end);
            self.previous_end = Some(end);
            if start == end {
                if end == text.len() {
                    self.done = true;
                } else {
                    self.position = end + scan::rune(text.tail(end)?).1;
                }
            } else {
                self.position = end;
            }
            if accepted {
                return Ok(Some(indices));
            }
            indices.retain(ctx);
        }
        Ok(None)
    }
}

fn element(ctx: &mut CallContext, subject: &Value, indices: &[usize]) -> Result<Value> {
    if let &[start, end] = indices {
        return super::window(ctx, subject, start, end);
    }
    let mut values = Buffer::with_capacity(ctx, indices.len() / 2 - 1)?;
    for &[start, end] in indices.tail(2)?.as_chunks::<2>().0 {
        ctx.charge(1)?;
        let value = if start == ABSENT {
            Value::nil()
        } else {
            super::window(ctx, subject, start, end)?
        };
        values.data.push(value);
    }
    Value::from_array(ctx, values)
}

fn element_bytes(text: &[u8], indices: &[usize]) -> Access<usize> {
    if let &[start, end] = indices {
        return Ok(matches::window_bytes(text, start, end));
    }
    Ok(indices.tail(2)?.as_chunks::<2>().0.iter().fold(
        Heap::<Value>::header_bytes() + (indices.len() / 2 - 1) * size_of::<Value>(),
        |size, &[start, end]| size.saturating_add(matches::window_bytes(text, start, end)),
    ))
}

// Preserve the reference's fixed scan guards independently of Rust's actual storage charges.
fn reference_element(indices: &[usize]) -> Access<usize> {
    let (indices, initial) = if indices.len() == 2 {
        (indices, 0)
    } else {
        (indices.tail(2)?, 32 + (indices.len() / 2 - 1) * 32)
    };
    Ok(indices
        .as_chunks::<2>()
        .0
        .iter()
        .fold(initial, |size, &[start, end]| {
            if start == ABSENT {
                size
            } else {
                size.saturating_add(16 + end - start)
            }
        }))
}

fn materialize(ctx: &mut CallContext, regex: &Regex, subject: &Value) -> Result<Value> {
    let program = regex.view()?;
    let text = subject.require_bytes()?;
    let exceeds_table_limit = |runes: usize| {
        let maximum = runes.checked_div(program.minimum).unwrap_or(runes + 1);
        maximum.saturating_mul(program.names.len() * 16 + 24) > 256 << 20
    };
    if exceeds_table_limit(text.len()) && exceeds_table_limit(ops::runes(ctx, text)?.0) {
        return ctx.guard(
            ErrorKind::Memory,
            "string.scan match table exceeds limit 268435456 bytes",
        );
    }
    let mut search = Search::new(ctx, program, true)?;
    let mut cursor = Cursor::default();
    let grow = super::output::can_grow(ctx);
    let mut output = Buffer::empty();
    let mut count = 0usize;
    let mut projected = Heap::<Value>::header_bytes();
    let mut guard = 64usize;
    while let Some(indices) = cursor.next(ctx, &mut search, program, text)? {
        count += 1;
        guard = guard
            .saturating_add(32)
            .saturating_add(reference_element(&indices)?);
        if guard > super::MAX_TEXT {
            return ctx.fail(
                ErrorKind::OutputLimit,
                "output limit exceeded: string.scan output exceeds limit 1048576 bytes",
            );
        }
        if grow {
            if output.data.len() == output.data.capacity() {
                output.ensure(ctx, (2 * output.data.len()).max(1))?;
            }
            output.data.push(element(ctx, subject, &indices)?);
        } else {
            projected = projected
                .saturating_add(size_of::<Value>())
                .saturating_add(element_bytes(text, &indices)?);
            ctx.check_memory(projected)?;
        }
        indices.retain(ctx);
    }
    if !grow {
        output.ensure(ctx, count)?;
        cursor = Cursor::default();
        while let Some(indices) = cursor.next(ctx, &mut search, program, text)? {
            output.data.push(element(ctx, subject, &indices)?);
            indices.retain(ctx);
        }
    }
    ctx.grown_arrays |= output.data.capacity() > output.data.len();
    Value::from_array(ctx, output)
}

pub(crate) struct Driver {
    regex: Arc<Regex>,
    receiver: Value,
    search: Search,
    cursor: Cursor,
    single: bool,
    pub waiting: bool,
}

impl Driver {
    pub fn new(
        ctx: &mut CallContext,
        name: &str,
        receiver: &Value,
        args: &[Value],
        keywords: bool,
        block: bool,
    ) -> Result<Option<Self>> {
        if !block || !matches!(name, "match" | "scan") || !matches!(receiver.0, Kind::Bytes(_)) {
            return Ok(None);
        }
        let single = name == "match";
        let (regex, start) = arguments(ctx, single, receiver, args, keywords)?;
        let position = if single {
            offset(ctx, receiver, start)?
        } else {
            Some(0)
        };
        let search = Search::new(ctx, regex.view()?, true)?;
        Ok(Some(Self {
            regex,
            receiver: receiver.clone(),
            search,
            cursor: Cursor {
                position: position.unwrap_or(0),
                previous_end: None,
                done: position.is_none(),
            },
            single,
            waiting: false,
        }))
    }

    pub fn advance(&mut self, ctx: &mut CallContext, returned: Option<Value>) -> Result<Progress> {
        if self.single && self.waiting {
            self.waiting = false;
            return Ok(Progress::Done(
                returned.ok_or(violation("match block must return a value"))?,
            ));
        }
        drop(returned);
        self.waiting = false;
        ctx.checkpoint()?;
        let Some(indices) = self.cursor.next(
            ctx,
            &mut self.search,
            self.regex.view()?,
            self.receiver.require_bytes()?,
        )?
        else {
            return Ok(Progress::Done(if self.single {
                Value::nil()
            } else {
                self.receiver.clone()
            }));
        };
        ctx.check_memory(if self.single {
            0
        } else {
            element_bytes(self.receiver.require_bytes()?, &indices)?
        })?;
        let value = if self.single {
            matches::data(ctx, self.regex.view()?, &self.receiver, &indices)?
        } else {
            element(ctx, &self.receiver, &indices)?
        };
        self.waiting = true;
        Ok(Progress::Yield([value, Value::nil(), Value::nil()], 1))
    }
}
