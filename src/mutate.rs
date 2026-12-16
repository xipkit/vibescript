use crate::checked::Checked;
use crate::{
    CallContext, Error, ErrorKind, Result, Value, budget::Buffer, bytecode::Method, hash::Hash,
    numeric::to_usize, ops, sequence, value::Kind,
};

fn argument(message: &str) -> Error {
    Error::new(ErrorKind::Argument, message)
}
fn size(ctx: &mut CallContext, value: i128) -> Result<usize> {
    match usize::try_from(value) {
        Ok(value) => Ok(value),
        Err(_) => ctx.fail(ErrorKind::Memory, "collection size overflow"),
    }
}

pub(crate) fn call(
    ctx: &mut CallContext,
    method: Method,
    name: &str,
    receiver: &mut Value,
    args: &[Value],
) -> Result<Value> {
    use Method::*;
    if matches!(&receiver.0, Kind::Hash(hash) if hash.tag.protected()) {
        let Kind::Hash(hash) = &receiver.0 else {
            return Err(crate::checked::internal("protected receiver is not a hash"));
        };
        return Err(hash.tag.mutation_error(name));
    }
    if matches!(receiver.0, Kind::Bytes(_)) {
        return string(ctx, method, receiver, args);
    }
    match (&receiver.0, method) {
        (Kind::Array(_), Push) => {
            receiver.extend_array(ctx, args)?;
            Ok(receiver.clone())
        }
        (Kind::Array(_), Pop | Shift) => remove_end(ctx, receiver, args, matches!(method, Shift)),
        (Kind::Array(array), Prepend | Insert) => {
            let (at, values) = if matches!(method, Prepend) {
                (0, args)
            } else {
                let Some((index, values)) = args.split_first() else {
                    return Err(argument("array.insert expects an index"));
                };
                let index = i128::from(sequence::integer(index).map_err(|error| {
                    error.with_message("array.insert index must be integer".to_owned())
                })?);
                if args.len() == 1 {
                    return Ok(receiver.clone());
                }
                let at = if index < 0 {
                    index + array.buffer.data.len() as i128 + 1
                } else {
                    index
                };
                // Inserting past the end would pad the gap with nil, which
                // the array's element type may exclude (ADR-008).
                if at < 0 || at > array.buffer.data.len() as i128 {
                    return Err(argument(&format!(
                        "array.insert index {index} out of range"
                    )));
                }
                (size(ctx, at)?, values)
            };
            if values.is_empty() {
                return Ok(receiver.clone());
            }
            let source = &array.buffer.data;
            let length = size(ctx, at.max(source.len()) as i128 + values.len() as i128)?;
            let mut out = Buffer::with_capacity(ctx, length)?;
            let (before, after) = source.split_at_checked(at).unwrap_or((source, &[]));
            out.extend(ctx, before)?;
            while out.data.len() < at {
                ctx.charge(1)?;
                out.data.push(Value::nil());
            }
            out.extend(ctx, values)?;
            out.extend(ctx, after)?;
            let result = Value::from_array(ctx, out)?;
            ctx.replace_value(receiver, result.clone());
            Ok(result)
        }
        (Kind::Array(_), Clear) => {
            if !args.is_empty() {
                return Err(argument("array.clear does not take arguments"));
            }
            let value = Value::from_array(ctx, Buffer::empty())?;
            ctx.replace_value(receiver, value.clone());
            Ok(value)
        }
        (Kind::Hash(original), Clear) => {
            if !args.is_empty() {
                return Err(argument("hash.clear does not take arguments"));
            }
            let mut hash = Hash::empty();
            hash.object = original.object;
            let value = Value::from_hash(ctx, hash)?;
            ctx.replace_value(receiver, value.clone());
            Ok(value)
        }
        (Kind::Array(array), Delete) => {
            let [wanted] = args else {
                return Err(argument("array.delete expects exactly one value"));
            };
            let mut out = Buffer::empty();
            let mut removed = None;
            for (i, item) in array.buffer.data.iter().enumerate() {
                if ops::equal(ctx, item, wanted, 0)? {
                    if removed.is_none() {
                        out.extend(ctx, array.buffer.span(0, i)?)?;
                    }
                    removed = Some(item.clone());
                } else if removed.is_some() {
                    out.push(ctx, item.clone())?;
                }
            }
            if let Some(removed) = removed {
                let updated = Value::from_array(ctx, out)?;
                ctx.replace_value(receiver, updated);
                Ok(removed)
            } else {
                Ok(Value::nil())
            }
        }
        (Kind::Hash(_), Delete) => {
            let [key] = args else {
                return Err(argument("hash.delete expects a key"));
            };
            key.hash_key_for("hash.delete key is an")?;
            receiver.delete_hash(ctx, key)
        }
        (Kind::Hash(original), Replace) => {
            let [value] = args else {
                return Err(argument("hash.replace expects a single hash argument"));
            };
            if !matches!(value.0, Kind::Hash(_)) {
                return Err(argument("hash.replace expects a single hash argument"));
            }
            if value.depth() > ctx.depth_limit() {
                return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
            }
            let mut value = value.clone();
            if let Kind::Hash(hash) = &mut value.0
                && hash.object != original.object
            {
                Hash::make_mut(ctx, hash)?.object = original.object;
            }
            ctx.replace_value(receiver, value.clone());
            Ok(value)
        }
        (Kind::Array(array), Fill) => {
            let Some((value, selectors)) = args.split_first() else {
                return Err(argument("array.fill requires a value or a block"));
            };
            let source = &array.buffer.data;
            let (start, end, length) = fill_span(ctx, selectors, source.len())?;
            if start == end && length == source.len() {
                return Ok(receiver.clone());
            }
            let mut out = Buffer::empty();
            for i in 0..length {
                ctx.charge(1)?;
                let next = if i >= start && i < end {
                    value.clone()
                } else {
                    source.get(i).cloned().unwrap_or_default()
                };
                out.push(ctx, next)?;
            }
            let value = Value::from_array(ctx, out)?;
            ctx.replace_value(receiver, value.clone());
            Ok(value)
        }
        _ => Err(Error::new(ErrorKind::Type, "unsupported mutating method")),
    }
}

fn remove_end(
    ctx: &mut CallContext,
    receiver: &mut Value,
    args: &[Value],
    front: bool,
) -> Result<Value> {
    let member = if front { "array.shift" } else { "array.pop" };
    if args.len() > 1 {
        return Err(argument(&format!("{member} accepts at most one argument")));
    }
    let source = receiver.as_array().ok_or(crate::checked::violation(
        "mutation receiver must be an array",
    ))?;
    let count = if let Some(count) = args.first() {
        let invalid = || format!("{member} expects non-negative integer");
        let n = sequence::integer(count).map_err(|error| error.with_message(invalid()))?;
        if n < 0 {
            return Err(argument(&invalid()));
        }
        usize::try_from(n).unwrap_or(usize::MAX).min(source.len())
    } else {
        1.min(source.len())
    };
    let (start, end) = if front {
        (count, source.len())
    } else {
        (0, source.len() - count)
    };
    let removed = if args.is_empty() {
        (if front { source.first() } else { source.last() })
            .cloned()
            .unwrap_or_default()
    } else {
        ctx.array(if front {
            source.span(0, count)?
        } else {
            source.tail(end)?
        })?
    };
    receiver.keep_array_range(ctx, start, end)?;
    Ok(removed)
}

/// The window `array.fill` overwrites, from its start and length or range
/// arguments, as the start and end of the window and the length of the
/// result, which is the array's own: a window past the end raises instead
/// of padding the gap with nil, which the element type may exclude
/// (ADR-008).
pub(crate) fn fill_span(
    ctx: &mut CallContext,
    args: &[Value],
    length: usize,
) -> Result<(usize, usize, usize)> {
    let (start, end, grown) = fill_window(ctx, args, length)?;
    if grown > length {
        return Err(match args.first() {
            Some(Value(Kind::Range(range))) => {
                crate::collections::range_out_of_range("fill", range)
            }
            _ => argument(&format!(
                "array.fill window {start}...{end} is past the end of the array (length {length})"
            )),
        });
    }
    Ok((start, end, grown))
}

fn fill_window(
    ctx: &mut CallContext,
    args: &[Value],
    length: usize,
) -> Result<(usize, usize, usize)> {
    if args.len() > 2 {
        return Err(argument("array.fill accepts at most a start and length"));
    }
    let length = length as i128;
    if let Some(Value(Kind::Range(range))) = args.first() {
        if args.len() != 1 {
            return Err(argument("array.fill does not accept a length with a range"));
        }
        let start = range.start.map_or(0, i128::from);
        let start = if start < 0 { start + length } else { start };
        if start < 0 {
            return Err(crate::collections::range_out_of_range("fill", range));
        }
        let end = range.end.map_or(length - 1, i128::from);
        let end = if end < 0 { end + length } else { end };
        let end = (end + i128::from(range.end.is_none() || !range.exclusive)).max(start);
        if end > isize::MAX as i128 {
            return ctx.guard(ErrorKind::Arithmetic, "array.fill window is too large");
        }
        return Ok((
            size(ctx, start)?,
            size(ctx, end)?,
            size(ctx, end.max(length))?,
        ));
    }
    let start =
        match args.first() {
            None | Some(Value(Kind::Nil)) => 0,
            Some(value) => i128::from(sequence::integer(value).map_err(|error| {
                error.with_message("array.fill start must be integer".to_owned())
            })?),
        };
    let start = if start < 0 {
        (start + length).max(0)
    } else {
        start
    };
    let count =
        match args.get(1) {
            None | Some(Value(Kind::Nil)) => length - start,
            Some(value) => i128::from(sequence::integer(value).map_err(|error| {
                error.with_message("array.fill length must be integer".to_owned())
            })?),
        };
    if count < 0 {
        return Ok((0, 0, size(ctx, length)?));
    }
    let end = start + count;
    if end > isize::MAX as i128 {
        return ctx.guard(ErrorKind::Arithmetic, "array.fill window is too large");
    }
    Ok((
        size(ctx, start)?,
        size(ctx, end)?,
        size(ctx, end.max(length))?,
    ))
}

fn string(
    ctx: &mut CallContext,
    method: Method,
    receiver: &Value,
    args: &[Value],
) -> Result<Value> {
    let bytes = receiver.require_bytes()?;
    let strict = |v: &Value, message: &str| -> Result<()> {
        if !matches!(v.0, Kind::Bytes(_)) {
            return Err(Error::new(ErrorKind::Type, message));
        }
        Ok(())
    };
    match method {
        Method::Prepend => {
            let mut length = bytes.len();
            for arg in args {
                ctx.charge(1)?;
                strict(arg, "string.prepend expects string arguments")?;
                length = size(ctx, length as i128 + arg.require_bytes()?.len() as i128)?;
            }
            let mut out = Buffer::with_capacity(ctx, length)?;
            for arg in args {
                out.extend(ctx, arg.require_bytes()?)?;
            }
            out.extend(ctx, bytes)?;
            Value::from_bytes(ctx, out)
        }
        Method::Insert => {
            let [index, inserted] = args else {
                return Err(argument("string.insert expects an index and a string"));
            };
            let requested = sequence::integer(index).map_err(|mut error| {
                error.message = "string.insert index must be integer".into();
                error
            })?;
            strict(inserted, "string.insert value must be string")?;
            let length = ops::runes(ctx, bytes)?.0 as i128;
            let index = i128::from(requested);
            let index = if index < 0 { length + index + 1 } else { index };
            if index < 0 || index > length {
                return Err(argument(&format!(
                    "string.insert index {requested} out of string"
                )));
            }
            let offset = sequence::rune_offset(ctx, bytes, to_usize(index))?;
            let inserted = inserted.require_bytes()?;
            let capacity = size(ctx, bytes.len() as i128 + inserted.len() as i128)?;
            let mut out = Buffer::with_capacity(ctx, capacity)?;
            out.extend(ctx, bytes.span(0, offset)?)?;
            out.extend(ctx, inserted)?;
            out.extend(ctx, bytes.tail(offset)?)?;
            Value::from_bytes(ctx, out)
        }
        _ => Err(Error::new(
            ErrorKind::Name,
            "string method is not implemented",
        )),
    }
}
