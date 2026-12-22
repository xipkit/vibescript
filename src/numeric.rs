use crate::checked::{Checked, violation};
use crate::{CallContext, Error, ErrorKind, Result, Value, bytes, integer, ops, value::Kind};
use std::cmp::Ordering;

/// Converts a count, a length or another unsigned value known to fit. Nothing
/// in memory is larger than `isize::MAX`, so the limit stays out of reach; past
/// it the result saturates instead of turning negative.
#[inline]
pub(crate) fn to_i64<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

/// Converts a position or size known to be non-negative and to fit. Anything
/// else becomes `usize::MAX`, so a bad index still fails its bounds check
/// instead of reaching another element.
#[inline]
pub(crate) fn to_usize<T: TryInto<usize>>(value: T) -> usize {
    value.try_into().unwrap_or(usize::MAX)
}

/// Converts a count or bound known to be non-negative and to fit; anything else
/// becomes `u64::MAX`.
#[inline]
pub(crate) fn to_u64<T: TryInto<u64>>(value: T) -> u64 {
    value.try_into().unwrap_or(u64::MAX)
}

/// Reads `value`'s bits as two's complement, for arithmetic that wraps on
/// purpose.
#[inline]
pub(crate) const fn wrapped(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

/// Reads `value`'s two's complement bits as unsigned; the inverse of [`wrapped`].
#[inline]
pub(crate) const fn unsigned_bits(value: i64) -> u64 {
    u64::from_ne_bytes(value.to_ne_bytes())
}

/// Returns the low 32 bits, for arithmetic modulo 2^32.
#[inline]
pub(crate) fn low_u32(value: impl Into<u128>) -> u32 {
    let [a, b, c, d, ..] = value.into().to_le_bytes();
    u32::from_le_bytes([a, b, c, d])
}

/// Returns the low 64 bits, for arithmetic modulo 2^64.
#[inline]
pub(crate) fn low_u64(value: u128) -> u64 {
    let [a, b, c, d, e, f, g, h, ..] = value.to_le_bytes();
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

/// Keeps a hash's low pointer-sized word on both 32-bit and 64-bit targets.
#[inline]
pub(crate) fn hash_word(value: u64) -> usize {
    let mut bytes = [0; size_of::<usize>()];
    for (byte, source) in bytes.iter_mut().zip(value.to_le_bytes()) {
        *byte = source;
    }
    usize::from_le_bytes(bytes)
}

/// Rounds toward zero, saturating outside i64's range and returning 0 for NaN.
#[inline]
#[allow(
    clippy::cast_possible_truncation,
    reason = "floats have no try_from; as provides the documented rounding and saturation"
)]
pub(crate) fn float_to_i64(value: f64) -> i64 {
    value as i64
}

/// Rounds toward zero. NaN and anything negative become 0, and a value past the
/// range saturates.
#[inline]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "floats have no `try_from`, and `as` saturates as documented"
)]
pub(crate) fn float_to_u64(value: f64) -> u64 {
    value as u64
}

/// Numeric members and their diagnostic names, resolved once for a bound call.
macro_rules! members {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Member {
            $($variant),+
        }

        impl Member {
            /// Resolves a member supported by the given numeric kind.
            pub(crate) fn parse(name: &str, integer: bool) -> Option<Self> {
                let member = match name {
                    $($name => Self::$variant,)+
                    _ => return None,
                };
                match member {
                    Self::Succ | Self::Pred if !integer => None,
                    Self::Nan | Self::Finite | Self::Infinite if integer => None,
                    _ => Some(member),
                }
            }

            fn label(self, integer: bool) -> &'static str {
                match self {
                    $(Self::$variant => if integer {
                        concat!("int.", $name)
                    } else {
                        concat!("float.", $name)
                    },)+
                }
            }
        }
    };
}

members! {
    Zero => "zero?", Positive => "positive?", Negative => "negative?", Nonzero => "nonzero?",
    Nan => "nan?", Infinite => "infinite?", Finite => "finite?",
    Succ => "succ", Pred => "pred",
    Round => "round", Floor => "floor", Ceil => "ceil",
    Div => "div", Divmod => "divmod", Fdiv => "fdiv", Remainder => "remainder",
    Clamp => "clamp", Between => "between?",
}

pub(crate) fn call(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
) -> Result<Option<Value>> {
    if !matches!(receiver.0, Kind::Int(_) | Kind::Big(_) | Kind::Float(_)) {
        return Ok(None);
    }
    let Some(member) = Member::parse(name, receiver.is_integer()) else {
        return Ok(None);
    };
    method(ctx, member, receiver, args).map(Some)
}

/// Evaluates a numeric member on a number of the kind it was bound to.
pub(crate) fn method(
    ctx: &mut CallContext,
    member: Member,
    receiver: &Value,
    args: &[Value],
) -> Result<Value> {
    use Member::*;
    let method = member.label(receiver.is_integer());
    let nullary = || {
        if args.is_empty() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Argument,
                format!("{method} does not take arguments"),
            ))
        }
    };
    let value = match member {
        Zero | Positive | Negative | Nonzero => {
            nullary()?;
            let number = receiver
                .as_float()
                .ok_or(violation("numeric operand expected"))?;
            match member {
                Zero => Value::boolean(number == 0.0),
                Positive => Value::boolean(number > 0.0),
                Negative => Value::boolean(number < 0.0),
                _ if number == 0.0 => Value::nil(),
                _ => receiver.clone(),
            }
        }
        Nan | Infinite | Finite => {
            nullary()?;
            let number = receiver
                .as_float()
                .ok_or(violation("numeric operand expected"))?;
            match member {
                Nan => Value::boolean(number.is_nan()),
                Finite => Value::boolean(number.is_finite()),
                _ if number.is_infinite() => Value::int(if number < 0.0 { -1 } else { 1 }),
                _ => Value::nil(),
            }
        }
        Succ | Pred => {
            nullary()?;
            calculate(
                ctx,
                if member == Pred { "-" } else { "+" },
                receiver,
                &Value::int(1),
            )?
        }
        Round | Floor | Ceil => round(ctx, receiver, args, member, method)?,
        Div | Divmod | Fdiv | Remainder => {
            if args.len() != 1 {
                return Err(Error::new(
                    ErrorKind::Argument,
                    format!("{method} expects one numeric argument"),
                ));
            }
            if args.at(0)?.as_float().is_none() {
                return Err(Error::new(
                    ErrorKind::Type,
                    format!("{method} expects a numeric argument"),
                ));
            }
            division(ctx, member, receiver, args.at(0)?)?
        }
        Clamp => clamp(ctx, method, receiver, args)?,
        Between => {
            crate::arguments::between(method, args, false, false)?;
            let lower = ops::compare(ctx, args.at(0)?, receiver)?;
            let inside = matches!(lower, Some(Ordering::Less | Ordering::Equal))
                && matches!(
                    ops::compare(ctx, receiver, args.at(1)?)?,
                    Some(Ordering::Less | Ordering::Equal)
                );
            Value::boolean(inside)
        }
    };
    Ok(value)
}

fn calculate(ctx: &mut CallContext, op: &'static str, a: &Value, b: &Value) -> Result<Value> {
    ops::binary(ctx, op, a.clone(), b.clone())
}

fn division(ctx: &mut CallContext, member: Member, a: &Value, b: &Value) -> Result<Value> {
    let method = member.label(a.is_integer());
    if member == Member::Fdiv {
        return Ok(Value::float(
            a.as_float().ok_or(violation("numeric operand expected"))?
                / b.as_float().ok_or(violation("numeric operand expected"))?,
        ));
    }
    if b.as_float() == Some(0.0) {
        return Err(zero_division(method));
    }
    if a.is_integer() && b.is_integer() {
        return match member {
            Member::Div => calculate(ctx, "//", a, b),
            Member::Remainder => match (a.as_int(), b.as_int()) {
                (Some(a), Some(b)) => Ok(Value::int(a.checked_rem(b).unwrap_or(0))),
                _ => integer::binary(ctx, "remainder", a, b),
            },
            Member::Divmod => {
                let (q, r) = if a.as_int().is_some() && b.as_int().is_some() {
                    (calculate(ctx, "//", a, b)?, calculate(ctx, "%", a, b)?)
                } else {
                    integer::divmod(ctx, a, b)?
                };
                ctx.array(&[q, r])
            }
            _ => {
                return Err(crate::checked::internal(
                    "unsupported numeric division method",
                ));
            }
        };
    }
    let a = a.as_float().ok_or(violation("numeric operand expected"))?;
    let b = b.as_float().ok_or(violation("numeric operand expected"))?;
    if member == Member::Div {
        return integer::from_float(ctx, (a / b).floor(), method);
    }
    let remainder = a % b;
    if member == Member::Remainder {
        return Ok(Value::float(
            if b.is_infinite()
                && a.is_finite()
                && a != 0.0
                && a.is_sign_negative() != b.is_sign_negative()
            {
                f64::NAN
            } else {
                remainder
            },
        ));
    }
    let modulo = if remainder != 0.0 && (remainder < 0.0) != (b < 0.0) {
        remainder + b
    } else {
        remainder
    };
    let quotient = if b.is_infinite() && a.is_finite() {
        Value::int(if a != 0.0 && (a < 0.0) != (b < 0.0) {
            -1
        } else {
            0
        })
    } else {
        integer::from_float(ctx, ((a - modulo) / b).round(), method)?
    };
    ctx.array(&[quotient, Value::float(modulo)])
}

fn zero_division(method: &str) -> Error {
    Error::new(ErrorKind::Arithmetic, format!("{method} by zero"))
        .with_class(crate::ErrorClass::ZeroDivision)
}

fn exact_order(ctx: &mut CallContext, method: &str, a: &Value, b: &Value) -> Result<Ordering> {
    let order = match (&a.0, &b.0) {
        (Kind::Float(a), Kind::Float(b)) => Some(ops::float_order(*a, *b)),
        (Kind::Int(_) | Kind::Big(_), Kind::Float(b)) => integer::compare_float(ctx, a, *b)?,
        (Kind::Float(a), Kind::Int(_) | Kind::Big(_)) => {
            integer::compare_float(ctx, b, *a)?.map(Ordering::reverse)
        }
        _ => ops::compare(ctx, a, b)?,
    };
    order.ok_or_else(|| {
        Error::new(
            ErrorKind::Argument,
            format!("{method} values must not be NaN"),
        )
    })
}

fn clamp(ctx: &mut CallContext, method: &str, receiver: &Value, args: &[Value]) -> Result<Value> {
    let (lower, upper) = match args {
        [Value(Kind::Range(range))] if !range.exclusive => {
            (range.start.map(Value::int), range.end.map(Value::int))
        }
        [Value(Kind::Range(_))] => {
            return Err(Error::new(
                ErrorKind::Argument,
                format!("{method} cannot clamp with exclusive range"),
            ));
        }
        [lower, upper] => {
            let bound = |value: &Value| match &value.0 {
                Kind::Nil => Ok(None),
                Kind::Int(_) | Kind::Big(_) | Kind::Float(_) => Ok(Some(value.clone())),
                _ => Err(Error::new(
                    ErrorKind::Type,
                    format!("{method} bounds must be numeric or nil"),
                )),
            };
            (bound(lower)?, bound(upper)?)
        }
        _ => {
            return Err(Error::new(
                ErrorKind::Argument,
                format!("{method} expects min and max or range"),
            ));
        }
    };
    if let (Some(lower), Some(upper)) = (&lower, &upper)
        && exact_order(ctx, method, lower, upper)? == Ordering::Greater
    {
        return Err(Error::new(
            ErrorKind::Argument,
            format!("{method} min must be <= max"),
        ));
    }
    if let Some(lower) = lower
        && exact_order(ctx, method, receiver, &lower)? == Ordering::Less
    {
        return Ok(lower);
    }
    if let Some(upper) = upper
        && exact_order(ctx, method, receiver, &upper)? == Ordering::Greater
    {
        return Ok(upper);
    }
    Ok(receiver.clone())
}

#[derive(Clone, Copy)]
enum Rounding {
    Nearest,
    Floor,
    Ceil,
}

/// Rounds a number for `method`, such as `float.round`, reading its precision as Go does.
fn round(
    ctx: &mut CallContext,
    receiver: &Value,
    args: &[Value],
    member: Member,
    method: &str,
) -> Result<Value> {
    let range = |direction: &str, value: Option<i64>| {
        Error::new(
            ErrorKind::Argument,
            match value {
                Some(value) => {
                    format!("{method} precision {value} too {direction} to convert to int")
                }
                None => format!("{method} precision too {direction} to convert to int"),
            },
        )
    };
    let digits = match args {
        [] => 0,
        [Value(Kind::Int(n))] => {
            i32::try_from(*n).map_err(|_| range(if *n > 0 { "big" } else { "small" }, Some(*n)))?
        }
        [Value(Kind::Big(n))] => {
            return Err(range(if n.negative { "small" } else { "big" }, None));
        }
        [_] => {
            return Err(Error::new(
                ErrorKind::Argument,
                format!("{method} precision must be an Integer"),
            ));
        }
        _ => {
            return Err(Error::new(
                ErrorKind::Argument,
                format!("{method} expects at most one precision argument"),
            ));
        }
    };
    let mode = match member {
        Member::Floor => Rounding::Floor,
        Member::Ceil => Rounding::Ceil,
        _ => Rounding::Nearest,
    };
    if receiver.is_integer() {
        return integer_round(ctx, receiver, digits, mode);
    }
    let number = receiver
        .as_float()
        .ok_or(violation("numeric operand expected"))?;
    if digits > 0 {
        return float_digits(ctx, number, digits, mode).map(Value::float);
    }
    let whole = match mode {
        Rounding::Floor => number.floor(),
        Rounding::Ceil => number.ceil(),
        Rounding::Nearest if digits == 0 => number.round(),
        Rounding::Nearest => number.trunc(),
    };
    let whole = integer::from_float(ctx, whole, method)?;
    integer_round(ctx, &whole, digits, mode)
}

fn pow10(ctx: &mut CallContext, digits: u32) -> Result<Value> {
    integer::binary(ctx, "**", &Value::int(10), &Value::int(digits as i64))
}

fn integer_round(
    ctx: &mut CallContext,
    value: &Value,
    digits: i32,
    mode: Rounding,
) -> Result<Value> {
    if digits >= 0 || value.as_int() == Some(0) {
        return Ok(value.clone());
    }
    let negative = match &value.0 {
        Kind::Int(n) => *n < 0,
        Kind::Big(n) => n.negative,
        _ => {
            return Err(crate::checked::internal(
                "integer rounding requires an integer",
            ));
        }
    };
    let away =
        matches!(mode, Rounding::Floor) && negative || matches!(mode, Rounding::Ceil) && !negative;
    let digits = digits.unsigned_abs();
    // This conservative bit bound proves the bucket exceeds twice the magnitude.
    // Extreme precisions that return zero never need to construct that bucket.
    if digits as usize > integer::bits(value)? / 3 + 1 && !away {
        return Ok(Value::int(0));
    }
    let bucket = pow10(ctx, digits)?;
    let remainder = division(ctx, Member::Remainder, value, &bucket)?;
    let base = calculate(ctx, "-", value, &remainder)?;
    let round_away = if matches!(mode, Rounding::Nearest) {
        let twice = calculate(
            ctx,
            "*",
            &remainder,
            &Value::int(if negative { -2 } else { 2 }),
        )?;
        integer::compare(ctx, &twice, &bucket)? != Ordering::Less
    } else {
        away && remainder.as_int() != Some(0)
    };
    if round_away {
        calculate(ctx, if negative { "-" } else { "+" }, &base, &bucket)
    } else {
        Ok(base)
    }
}

// Decimal corrections and precision guards follow Go Vibescript's rounding.go.
// The shared MIT license is included in LICENSE.
fn float_digits(ctx: &mut CallContext, number: f64, digits: i32, mode: Rounding) -> Result<f64> {
    if number == 0.0 || !number.is_finite() {
        return Ok(number);
    }
    let bits = number.abs().to_bits();
    let raw = ((bits >> 52) & 0x7ff) as i32;
    let exponent = if raw == 0 {
        (64i32 - 1074).saturating_sub_unsigned(bits.leading_zeros())
    } else {
        raw - 1022
    };
    let overflow = if exponent > 0 {
        17 - exponent / 4
    } else {
        18 - exponent / 3
    };
    if digits >= overflow {
        return Ok(number);
    }
    let underflow = digits
        < if exponent > 0 {
            -(exponent / 3 + 1)
        } else {
            -(exponent / 4)
        };
    if underflow
        && match mode {
            Rounding::Nearest => true,
            Rounding::Floor => number > 0.0,
            Rounding::Ceil => number < 0.0,
        }
    {
        return Ok(0.0);
    }
    if matches!(mode, Rounding::Nearest) && digits >= 15 {
        return rational_round(ctx, number, digits.unsigned_abs());
    }
    let scale = pow10(ctx, digits.unsigned_abs())?
        .as_float()
        .ok_or(violation("numeric operand expected"))?;
    Ok(match mode {
        Rounding::Floor => {
            let whole = (number * scale).floor();
            let corrected = (whole + 1.0) / scale;
            if corrected > number {
                whole / scale
            } else {
                corrected
            }
        }
        Rounding::Ceil => (number * scale).ceil() / scale,
        Rounding::Nearest => {
            let mut whole = (number * scale).round();
            if number > 0.0 && (whole + 0.5) / scale <= number {
                whole += 1.0;
            } else if number < 0.0 && (whole - 0.5) / scale >= number {
                whole -= 1.0;
            }
            whole / scale
        }
    })
}

fn rational_round(ctx: &mut CallContext, number: f64, digits: u32) -> Result<f64> {
    let bits = number.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1u64 << 52) - 1) | if exponent == 0 { 0 } else { 1u64 << 52 };
    let shift = exponent.max(1) - 1075;
    let scale = pow10(ctx, digits)?;
    let numerator = calculate(ctx, "*", &Value::int(to_i64(mantissa)), &scale)?;
    let power = integer::binary(
        ctx,
        "**",
        &Value::int(2),
        &Value::int(shift.unsigned_abs() as i64),
    )?;
    let mut rounded = if shift >= 0 {
        calculate(ctx, "*", &numerator, &power)?
    } else {
        let (quotient, remainder) = integer::divmod(ctx, &numerator, &power)?;
        let twice = calculate(ctx, "*", &remainder, &Value::int(2))?;
        if integer::compare(ctx, &twice, &power)? == Ordering::Less {
            quotient
        } else {
            calculate(ctx, "+", &quotient, &Value::int(1))?
        }
    };
    if number < 0.0 {
        rounded = ops::unary(ctx, "-", rounded)?;
    }
    // A decimal token gives the final division one correctly rounded conversion.
    // The precision guards bound this token and all preceding scratch storage.
    let mut text = integer::format(ctx, &rounded, 10)?;
    let mut suffix = bytes::Number::new();
    suffix.format(format_args!("e-{digits}"))?;
    text.extend(ctx, suffix.bytes()?)?;
    ctx.work_bytes(text.data.len())?;
    std::str::from_utf8(&text.data)
        .map_err(|_| violation("rounded decimal must be UTF-8"))?
        .parse()
        .map_err(|_| Error::new(ErrorKind::Arithmetic, "float rounding failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_words_preserve_the_requested_bits() {
        let wide = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        assert_eq!(low_u32(wide), 0x7654_3210);
        assert_eq!(low_u32(0x0123_4567_89ab_cdefu64), 0x89ab_cdef);
        assert_eq!(low_u64(wide), 0xfedc_ba98_7654_3210);
        assert_eq!(low_u32(u128::MAX), u32::MAX);
        assert_eq!(low_u64(u128::MAX), u64::MAX);
        assert_eq!(hash_word(u64::MAX), usize::MAX);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(hash_word(0x0123_4567_89ab_cdef), 0x89ab_cdef);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(hash_word(0x0123_4567_89ab_cdef), 0x0123_4567_89ab_cdef);
    }

    #[test]
    fn float_to_i64_truncates_and_saturates_at_the_signed_bounds() {
        assert_eq!(float_to_i64(1.9), 1);
        assert_eq!(float_to_i64(-1.9), -1);
        assert_eq!(float_to_i64(-0.0), 0);
        assert_eq!(float_to_i64(f64::NAN), 0);
        assert_eq!(float_to_i64(-9223372036854775808.0), i64::MIN);
        assert_eq!(float_to_i64(9223372036854775808.0), i64::MAX);
        assert_eq!(float_to_i64(f64::INFINITY), i64::MAX);
        assert_eq!(float_to_i64(f64::NEG_INFINITY), i64::MIN);
    }

    #[test]
    fn to_i64_keeps_what_fits_and_never_turns_negative() {
        assert_eq!(to_i64(0usize), 0);
        assert_eq!(to_i64(i64::MAX as u64), i64::MAX);
        assert_eq!(to_i64(1u64 << 63), i64::MAX);
        assert_eq!(to_i64(u64::MAX), i64::MAX);
    }

    #[test]
    fn wrapped_reads_the_bits_as_twos_complement() {
        assert_eq!(wrapped(5), 5);
        assert_eq!(wrapped(i64::MAX as u64), i64::MAX);
        assert_eq!(wrapped(1u64 << 63), i64::MIN);
        assert_eq!(wrapped(u64::MAX), -1);
    }

    #[test]
    fn unsigned_conversions_keep_what_fits_and_put_the_rest_out_of_range() {
        assert_eq!(to_usize(7i64), 7);
        assert_eq!(to_usize(-1i64), usize::MAX);
        assert_eq!(to_usize(i128::MAX), usize::MAX);
        assert_eq!(to_u64(i128::from(u64::MAX)), u64::MAX);
        assert_eq!(to_u64(7i32), 7);
        assert_eq!(to_u64(-1i128), u64::MAX);
    }

    #[test]
    fn unsigned_bits_is_the_inverse_of_wrapped() {
        assert_eq!(unsigned_bits(5), 5);
        assert_eq!(unsigned_bits(-1), u64::MAX);
        assert_eq!(unsigned_bits(i64::MIN), 1u64 << 63);
        for value in [0, 1, -1, i64::MAX, i64::MIN] {
            assert_eq!(wrapped(unsigned_bits(value)), value);
        }
    }

    #[test]
    fn float_to_u64_rounds_toward_zero_and_saturates() {
        assert_eq!(float_to_u64(2.9), 2);
        assert_eq!(float_to_u64(9.3e18), 9_300_000_000_000_000_000);
        assert_eq!(float_to_u64(-1.5), 0);
        assert_eq!(float_to_u64(f64::NAN), 0);
        assert_eq!(float_to_u64(1e30), u64::MAX);
        assert_eq!(float_to_u64(f64::INFINITY), u64::MAX);
    }
}
