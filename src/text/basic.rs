use crate::checked::Checked;
use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::Buffer,
    ops,
    value::{Bytes, Kind},
};
use std::cmp::Ordering;

fn argument(message: &str) -> Error {
    Error::new(ErrorKind::Argument, message)
}

/// Refuses arguments, keywords and then a block passed to the conversion
/// `name`, which takes none, in the reference's order.
fn nullary(name: &str, args: &[Value], keywords: bool, block: bool) -> Result<()> {
    let refusal = if !args.is_empty() {
        "does not take arguments"
    } else if keywords {
        "does not take keyword arguments"
    } else if block {
        "does not take a block"
    } else {
        return Ok(());
    };
    Err(argument(&format!("string.{name} {refusal}")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Member {
    Concat,
    Index,
    Rindex,
    Hex,
    Oct,
    Clamp,
    Between,
    ToSymbol,
    ToString,
    ToInt,
    ToFloat,
}

impl Member {
    /// Resolves a string operation or conversion.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "concat" => Self::Concat,
            "index" => Self::Index,
            "rindex" => Self::Rindex,
            "hex" => Self::Hex,
            "oct" => Self::Oct,
            "clamp" => Self::Clamp,
            "between?" => Self::Between,
            "to_sym" => Self::ToSymbol,
            "to_s" => Self::ToString,
            "to_i" => Self::ToInt,
            "to_f" => Self::ToFloat,
            _ => return None,
        })
    }
}

pub(crate) fn call(
    ctx: &mut CallContext,
    name: &str,
    receiver: &mut Value,
    args: &[Value],
    keywords: bool,
    block: bool,
) -> Result<Option<Value>> {
    if !matches!(receiver.0, Kind::Bytes(_)) {
        return Ok(None);
    }
    let Some(member) = Member::parse(name) else {
        return Ok(None);
    };
    method(ctx, member, name, receiver, args, keywords, block).map(Some)
}

/// Runs an already resolved string operation, including its shape checks.
pub(crate) fn method(
    ctx: &mut CallContext,
    member: Member,
    name: &str,
    receiver: &mut Value,
    args: &[Value],
    keywords: bool,
    block: bool,
) -> Result<Value> {
    use Member::*;
    let Kind::Bytes(bytes) = &receiver.0 else {
        return Err(crate::checked::internal("string receiver expected"));
    };
    ctx.checkpoint()?;
    if matches!(member, ToSymbol | ToString | ToInt | ToFloat) {
        nullary(name, args, keywords, block)?;
    }
    if member == Clamp && (keywords || block) {
        return Err(argument(if keywords {
            "string.clamp does not take keyword arguments"
        } else {
            "string.clamp does not accept blocks"
        }));
    }
    if member == Between {
        crate::arguments::between("string.between?", args, keywords, block)?;
    }
    let value = match member {
        Concat => concat_in_place(ctx, receiver, args)?,
        Index | Rindex => super::index::call(ctx, bytes, args, member == Rindex)?,
        Hex | Oct => {
            if !args.is_empty() {
                return Err(argument(&format!("string.{name} does not take arguments")));
            }
            inum(ctx, bytes.data(), member == Oct)?
        }
        Clamp => clamp(ctx, receiver, args)?,
        Between => {
            let lower = ops::compare(ctx, args.at(0)?, receiver)?;
            let within = matches!(lower, Some(Ordering::Less | Ordering::Equal))
                && matches!(
                    ops::compare(ctx, receiver, args.at(1)?)?,
                    Some(Ordering::Less | Ordering::Equal)
                );
            Value::boolean(within)
        }
        ToSymbol => Value(Kind::Symbol(bytes.clone())),
        ToString => receiver.clone(),
        ToInt => crate::conversion::integer(ctx, bytes.data(), "string.to_i")?,
        ToFloat => Value::float(crate::conversion::float(ctx, bytes.data(), "string.to_f")?),
    };
    Ok(value)
}

fn concat_total_length(ctx: &mut CallContext, receiver: &Value, args: &[Value]) -> Result<usize> {
    let mut length = receiver.require_bytes()?.len();
    for value in args {
        ctx.charge(1)?;
        let Kind::Bytes(bytes) = &value.0 else {
            return Err(Error::new(
                ErrorKind::Type,
                "string.concat expects string arguments",
            ));
        };
        length = match length.checked_add(bytes.data().len()) {
            Some(length) => length,
            None => return ctx.fail(ErrorKind::Memory, "concatenation size overflow"),
        };
    }
    Ok(length)
}

fn concat_copy(
    ctx: &mut CallContext,
    receiver: &Value,
    args: &[Value],
    length: usize,
) -> Result<Value> {
    let projected = Bytes::buffered_bytes(length);
    ctx.check_memory(projected)?;
    let mut output = Buffer::with_capacity(ctx, length)?;
    output.extend(ctx, receiver.require_bytes()?)?;
    for value in args {
        output.extend(ctx, value.require_bytes()?)?;
    }
    Value::from_bytes(ctx, output)
}

#[cfg(test)]
fn concat(ctx: &mut CallContext, receiver: &Value, args: &[Value]) -> Result<Value> {
    let length = concat_total_length(ctx, receiver, args)?;
    if length == receiver.require_bytes()?.len() {
        return Ok(receiver.clone());
    }
    concat_copy(ctx, receiver, args, length)
}

/// Appends `args` to `receiver`, reusing `receiver`'s heap buffer in place
/// when uniquely owned so chained `.concat` and `s = s.concat(...)` avoid
/// quadratic copying.
pub(crate) fn concat_in_place(
    ctx: &mut CallContext,
    receiver: &mut Value,
    args: &[Value],
) -> Result<Value> {
    let length = concat_total_length(ctx, receiver, args)?;
    if length == receiver.require_bytes()?.len() {
        return Ok(receiver.clone());
    }
    let appended = try_append_args(ctx, receiver, args)?;
    if appended {
        return Ok(std::mem::take(receiver));
    }
    concat_copy(ctx, receiver, args, length)
}

/// Appends string `args` onto `slot` in place when `left` still shares its
/// `Bytes` storage, returning `Ok(updated)` or `Err(left)` if `slot` changed
/// or `left` is not a string.
pub(crate) fn concat_slot(
    ctx: &mut CallContext,
    slot: &mut Value,
    left: Value,
    args: &[Value],
) -> Result<std::result::Result<Value, Value>> {
    if !matches!(left.0, Kind::Bytes(_)) || !crate::address::same_storage(slot, &left) {
        return Ok(Err(left));
    }
    drop(left);
    let updated = concat_in_place(ctx, slot, args)?;
    *slot = updated.clone();
    Ok(Ok(updated))
}

fn try_append_args(ctx: &mut CallContext, receiver: &mut Value, args: &[Value]) -> Result<bool> {
    let mut stack: [&[u8]; 8] = [&[]; 8];
    if let Some(prefix) = stack.get_mut(..args.len()) {
        for (slot, value) in prefix.iter_mut().zip(args) {
            *slot = value.require_bytes()?;
        }
        let Kind::Bytes(bytes) = &mut receiver.0 else {
            return Ok(false);
        };
        return bytes.try_append_all_in_place(ctx, prefix);
    }
    let mut slices = Buffer::with_capacity(ctx, args.len())?;
    for value in args {
        slices.data.push(value.require_bytes()?);
    }
    let Kind::Bytes(bytes) = &mut receiver.0 else {
        return Ok(false);
    };
    bytes.try_append_all_in_place(ctx, &slices.data)
}

fn clamp(ctx: &mut CallContext, receiver: &Value, args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(argument("string.clamp expects min and max"));
    }
    for value in args {
        if !matches!(value.0, Kind::Bytes(_) | Kind::Nil) {
            return Err(argument("string.clamp bounds must be strings or nil"));
        }
    }
    let lower = !matches!(args.at(0)?.0, Kind::Nil);
    let upper = !matches!(args.at(1)?.0, Kind::Nil);
    if lower && upper && ops::compare(ctx, args.at(0)?, args.at(1)?)? == Some(Ordering::Greater) {
        return Err(argument("string.clamp min must be <= max"));
    }
    if lower && ops::compare(ctx, receiver, args.at(0)?)? == Some(Ordering::Less) {
        return Ok(args.at(0)?.clone());
    }
    if upper && ops::compare(ctx, receiver, args.at(1)?)? == Some(Ordering::Greater) {
        return Ok(args.at(1)?.clone());
    }
    Ok(receiver.clone())
}

fn inum(ctx: &mut CallContext, text: &[u8], detect_base: bool) -> Result<Value> {
    let overflow = || {
        Error::new(
            ErrorKind::Arithmetic,
            if detect_base {
                "string.oct integer out of range"
            } else {
                "string.hex integer out of range"
            },
        )
    };
    let mut position = 0;
    while text
        .get(position)
        .is_some_and(|&byte| super::split::space(byte))
    {
        ctx.charge(1)?;
        position += 1;
    }
    let negative = text.get(position) == Some(&b'-');
    if matches!(text.get(position), Some(b'+' | b'-')) {
        position += 1;
    }
    let mut base = if detect_base { 8u64 } else { 16 };
    if text.get(position) == Some(&b'0') {
        let prefix = match text.get(position + 1) {
            Some(b'x' | b'X') => Some(16),
            Some(b'b' | b'B') if detect_base => Some(2),
            Some(b'o' | b'O') if detect_base => Some(8),
            Some(b'd' | b'D') if detect_base => Some(10),
            _ => None,
        };
        if let Some(next) = prefix {
            base = next;
            position += 2;
        }
    }
    let mut magnitude = 0u64;
    let mut parsed = false;
    let mut underscore = false;
    while let Some(&byte) = text.get(position) {
        ctx.charge(1)?;
        if byte == b'_' {
            if !parsed || underscore {
                break;
            }
            underscore = true;
            position += 1;
            continue;
        }
        let digit = match byte {
            b'0'..=b'9' => u64::from(byte - b'0'),
            b'a'..=b'f' => u64::from(byte - b'a') + 10,
            b'A'..=b'F' => u64::from(byte - b'A') + 10,
            _ => break,
        };
        if digit >= base {
            break;
        }
        magnitude = magnitude
            .checked_mul(base)
            .and_then(|n| n.checked_add(digit))
            .ok_or_else(overflow)?;
        parsed = true;
        underscore = false;
        position += 1;
    }
    let value = if negative {
        -(magnitude as i128)
    } else {
        magnitude as i128
    };
    i64::try_from(value).map(Value::int).map_err(|_| overflow())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn concatenation_preflights_exact_storage_and_reclaims_the_result() {
        for short in [false, true] {
            let mut ctx = CallContext::new(CallOptions::default());
            let receiver = ctx.bytes(&vec![b'a'; 8192]).unwrap();
            let suffix = ctx.bytes(b"tail").unwrap();
            let baseline = ctx.stats();
            let storage = Bytes::header_bytes() + 8196;
            ctx.options.limits.memory_bytes =
                Some(baseline.retained_memory_bytes + storage - usize::from(short));
            let output = concat(&mut ctx, &receiver, &[suffix]);
            if short {
                assert_eq!(output.unwrap_err().kind, ErrorKind::Memory);
                assert_eq!(ctx.stats().peak_memory_bytes, baseline.peak_memory_bytes);
                assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);
            } else {
                let output = output.unwrap();
                assert_eq!(&output.as_bytes().unwrap()[8192..], b"tail");
                assert_eq!(
                    ctx.stats().peak_memory_bytes,
                    baseline.retained_memory_bytes + storage
                );
                drop(output);
            }
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                Bytes::header_bytes() + 8192
            );
        }
    }

    #[test]
    fn symbol_conversion_shares_storage_and_imports_keep_independent_charges() {
        let mut origin = CallContext::new(CallOptions::default());
        let mut input = origin.bytes(b"heap symbol name\xff\0").unwrap();
        let baseline = origin.stats().retained_memory_bytes;
        origin.options.limits.memory_bytes = Some(baseline);
        let symbol = call(&mut origin, "to_sym", &mut input, &[], false, false)
            .unwrap()
            .unwrap();
        assert_eq!(symbol.type_name(), "symbol");
        assert_eq!(
            symbol.as_bytes().unwrap().as_ptr(),
            input.as_bytes().unwrap().as_ptr()
        );
        assert_eq!(origin.stats().peak_memory_bytes, baseline);
        drop(input);
        assert_eq!(origin.stats().retained_memory_bytes, baseline);
        let mut other = CallContext::new(CallOptions::default());
        let imported = other.import(&symbol).unwrap();
        let imported_bytes = Bytes::storage_bytes(b"heap symbol name\xff\0".len());
        assert_eq!(other.stats().retained_memory_bytes, imported_bytes);
        drop(symbol);
        assert_eq!(origin.stats().retained_memory_bytes, 0);
        assert_eq!(imported.as_bytes().unwrap(), b"heap symbol name\xff\0");
        assert_eq!(other.stats().retained_memory_bytes, imported_bytes);
        drop(imported);
        assert_eq!(other.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn bounds_reuse_values_and_long_comparisons_observe_work_limits() {
        let mut ctx = CallContext::new(CallOptions::default());
        let receiver = ctx.bytes(b"a").unwrap();
        let lower = ctx.bytes(b"middle bound string").unwrap();
        let upper = ctx.bytes(b"z").unwrap();
        let baseline = ctx.stats().retained_memory_bytes;
        ctx.options.limits.memory_bytes = Some(baseline);
        let output = clamp(&mut ctx, &receiver, &[lower.clone(), upper]).unwrap();
        assert_eq!(
            output.as_bytes().unwrap().as_ptr(),
            lower.as_bytes().unwrap().as_ptr()
        );
        assert_eq!(ctx.stats().peak_memory_bytes, baseline);

        let mut ctx = CallContext::new(CallOptions::default());
        let receiver = ctx.bytes(&vec![b'a'; 65536]).unwrap();
        let bound = ctx.bytes(&vec![b'a'; 65536]).unwrap();
        let baseline = ctx.stats();
        ctx.options.limits.steps = Some(baseline.steps + 1);
        assert_eq!(
            clamp(&mut ctx, &receiver, &[bound, Value::nil()])
                .unwrap_err()
                .kind,
            ErrorKind::Steps
        );
        assert_eq!(ctx.stats().peak_memory_bytes, baseline.peak_memory_bytes);
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
    }

    #[test]
    fn radix_scans_use_constant_storage_and_latch_work_exhaustion() {
        for octal in [false, true] {
            let mut ctx = CallContext::new(CallOptions::default());
            ctx.options.limits.memory_bytes = Some(0);
            assert_eq!(
                inum(&mut ctx, b"  -17_tail", octal).unwrap().as_int(),
                Some(if octal { -15 } else { -23 })
            );
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
            ctx.options.limits.steps = Some(ctx.stats().steps + 20);
            assert_eq!(
                inum(&mut ctx, &vec![b'0'; 65536], octal).unwrap_err().kind,
                ErrorKind::Steps
            );
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
        }
    }

    #[test]
    fn concat_in_place_reuses_unique_buffer_and_preserves_on_failure() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 64).unwrap();
        buf.extend(&mut ctx, b"long prefix buffer value!").unwrap();
        let mut unique = Value::from_bytes(&mut ctx, buf).unwrap();
        let ptr = unique.as_bytes().unwrap().as_ptr();
        let tail = ctx.bytes(b" + tail").unwrap();
        let out = concat_in_place(&mut ctx, &mut unique, std::slice::from_ref(&tail)).unwrap();
        assert_eq!(out.as_bytes().unwrap(), b"long prefix buffer value! + tail");
        assert_eq!(out.as_bytes().unwrap().as_ptr(), ptr);
        assert!(matches!(unique.0, Kind::Nil));

        // Shared alias stops in-place reuse and remains unchanged.
        let mut aliased = out;
        let alias = aliased.clone();
        let copy = concat_in_place(&mut ctx, &mut aliased, &[tail]).unwrap();
        assert_eq!(
            alias.as_bytes().unwrap(),
            b"long prefix buffer value! + tail"
        );
        assert_eq!(
            copy.as_bytes().unwrap(),
            b"long prefix buffer value! + tail + tail"
        );
        assert_ne!(copy.as_bytes().unwrap().as_ptr(), ptr);

        // Type error and mid-append step limit leave the receiver intact.
        let mut kept = ctx.bytes(b"original string bytes").unwrap();
        let ok_part = ctx.bytes(b"-a").unwrap();
        assert_eq!(
            concat_in_place(&mut ctx, &mut kept, &[ok_part, Value::int(9)])
                .unwrap_err()
                .kind,
            ErrorKind::Type
        );
        assert_eq!(kept.as_bytes().unwrap(), b"original string bytes");

        let large = ctx.bytes(&[b'x'; 2 * crate::budget::CHUNK]).unwrap();
        ctx.options.limits.steps = Some(ctx.stats().steps + 4);
        assert_eq!(
            concat_in_place(&mut ctx, &mut kept, &[large])
                .unwrap_err()
                .kind,
            ErrorKind::Steps
        );
        assert_eq!(kept.as_bytes().unwrap(), b"original string bytes");
    }
}
