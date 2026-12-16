use crate::checked::{Checked, convert, violation};
use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::{Buffer, Charge},
    numeric::{to_i64, to_usize, unsigned_bits},
    value::Kind,
};
use std::{
    cmp::Ordering,
    mem::{size_of, size_of_val},
    sync::Arc,
};

mod division;
mod limbs;
mod ntt;
mod radix;

const CHUNK: usize = 256;

pub(crate) fn unlimited_context() -> CallContext {
    CallContext::new(crate::CallOptions {
        limits: crate::Limits {
            steps: None,
            memory_bytes: None,
            ..crate::Limits::default()
        },
        ..crate::CallOptions::default()
    })
}

#[derive(Debug)]
pub(crate) struct Big {
    pub negative: bool,
    #[allow(
        clippy::rc_buffer,
        reason = "finish moves the charged Vec in where Arc<[u32]> would copy it, and budgets charge its capacity"
    )]
    words: Arc<Vec<u32>>,
    zeros: usize,
    // Opposite signs in the same invocation share the charge for the words.
    storage: Option<Arc<Charge>>,
    header: Option<Charge>,
}

impl Big {
    fn header_bytes() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }

    fn storage(ctx: &mut CallContext, mut words: Option<Charge>) -> Result<Option<Arc<Charge>>> {
        let headers = size_of::<Vec<u32>>() + size_of::<Charge>() + 4 * size_of::<usize>();
        Charge::merge(&mut words, ctx.reserve(headers)?);
        Ok(words.map(Arc::new))
    }

    /// Shares immutable words across calls, accounting for them independently in each.
    pub fn import(ctx: &mut CallContext, value: &Arc<Self>) -> Result<Arc<Self>> {
        Self::with_sign(ctx, value, value.negative)
    }

    fn with_sign(ctx: &mut CallContext, value: &Arc<Self>, negative: bool) -> Result<Arc<Self>> {
        let storage = if ctx.owns(&value.header) {
            if negative == value.negative {
                return Ok(value.clone());
            }
            value.storage.clone()
        } else {
            let words = ctx.reserve(value.words.capacity() * size_of::<u32>())?;
            Self::storage(ctx, words)?
        };
        let header = ctx.reserve(Self::header_bytes())?;
        Ok(Arc::new(Self {
            negative,
            words: value.words.clone(),
            zeros: value.zeros,
            storage,
            header,
        }))
    }

    /// Returns the float equal to this integer, when one exists.
    pub(crate) fn exact_float(&self) -> Option<f64> {
        let bits = Magnitude::Words(&self.words).bits();
        (bits <= 1024 && bits - self.zeros <= 53).then(|| self.to_float())
    }

    /// Returns the magnitude's little-endian words, without high zero words.
    pub(crate) fn words(&self) -> &[u32] {
        &self.words
    }

    pub fn to_float(&self) -> f64 {
        let magnitude = Magnitude::Words(&self.words);
        let bits = magnitude.bits();
        let shift = bits.saturating_sub(53);
        let mut significand = magnitude.window(shift) & ((1u64 << 53) - 1);
        if shift != 0 {
            let round = magnitude.word((shift - 1) / 32) >> ((shift - 1) % 32) & 1;
            if round != 0 && (self.zeros < shift - 1 || significand & 1 != 0) {
                significand += 1;
            }
        }
        let value = if bits > 1024 {
            f64::INFINITY
        } else {
            (significand as f64) * 2.0f64.powi(i32::try_from(shift).unwrap_or(i32::MAX))
        };
        if self.negative { -value } else { value }
    }
}

#[derive(Clone, Copy)]
enum Magnitude<'a> {
    Small(u64),
    Words(&'a [u32]),
}

impl Magnitude<'_> {
    fn len(self) -> usize {
        match self {
            Self::Small(0) => 0,
            Self::Small(n) => {
                if n > u32::MAX as u64 {
                    2
                } else {
                    1
                }
            }
            Self::Words(words) => words.len(),
        }
    }

    fn word(self, index: usize) -> u32 {
        match self {
            Self::Small(n) => match index {
                0 => crate::numeric::low_u32(n),
                1 => (n >> 32) as u32,
                _ => 0,
            },
            Self::Words(words) => words.get(index).copied().unwrap_or(0),
        }
    }

    fn bits(self) -> usize {
        let len = self.len();
        if len == 0 {
            0
        } else {
            (len - 1) * 32 + 32 - self.word(len - 1).leading_zeros() as usize
        }
    }

    fn window(self, shift: usize) -> u64 {
        let index = shift / 32;
        let offset = shift % 32;
        let value = self.word(index) as u128
            | (self.word(index + 1) as u128) << 32
            | (self.word(index + 2) as u128) << 64;
        crate::numeric::low_u64(value >> offset)
    }
}

impl<'a> Magnitude<'a> {
    /// Returns the words, using `scratch` to hold a compact magnitude's.
    fn slice<'b>(self, scratch: &'b mut [u32; 2]) -> &'b [u32]
    where
        'a: 'b,
    {
        match self {
            Self::Small(n) => {
                *scratch = [crate::numeric::low_u32(n), (n >> 32) as u32];
                match self {
                    Self::Small(0) => &[],
                    Self::Small(n) if n <= u32::MAX as u64 => {
                        let [low, _] = scratch;
                        std::slice::from_ref(low)
                    }
                    _ => scratch,
                }
            }
            Self::Words(words) => words,
        }
    }
}

fn parts(value: &Value) -> crate::checked::Access<(bool, Magnitude<'_>)> {
    match &value.0 {
        Kind::Int(n) => Ok((*n < 0, Magnitude::Small(n.unsigned_abs()))),
        Kind::Big(n) => Ok((n.negative, Magnitude::Words(&n.words))),
        _ => Err(crate::checked::violation(
            "integer magnitude requires an integer",
        )),
    }
}

fn work(ctx: &mut CallContext, index: usize, length: usize) -> Result<()> {
    if index.is_multiple_of(CHUNK) {
        ctx.work_bytes((length - index).min(CHUNK) * size_of::<u32>())?;
    }
    Ok(())
}

fn copy(ctx: &mut CallContext, value: Magnitude<'_>) -> Result<Buffer<u32>> {
    let mut out = Buffer::with_capacity(ctx, value.len())?;
    for i in 0..value.len() {
        work(ctx, i, value.len())?;
        out.data.push(value.word(i));
    }
    Ok(out)
}

fn zeros(ctx: &mut CallContext, length: usize) -> Result<Buffer<u32>> {
    let mut out = Buffer::with_capacity(ctx, length)?;
    for start in (0..length).step_by(CHUNK) {
        let count = (length - start).min(CHUNK);
        ctx.work_bytes(count * size_of::<u32>())?;
        out.data.resize(start + count, 0);
    }
    Ok(out)
}

fn trim(ctx: &mut CallContext, words: &mut Vec<u32>) -> Result<()> {
    let mut removed = 0;
    while words.last() == Some(&0) {
        if removed % 16 == 0 {
            ctx.charge(1)?;
        }
        words.pop();
        removed += 1;
    }
    Ok(())
}

fn finish(ctx: &mut CallContext, negative: bool, mut words: Buffer<u32>) -> Result<Value> {
    trim(ctx, &mut words.data)?;
    if words.data.len() <= 2 {
        let magnitude = Magnitude::Words(&words.data).window(0);
        if let Ok(n) = i64::try_from(magnitude) {
            return Ok(Value::int(if negative { -n } else { n }));
        }
        if negative && magnitude == 1u64 << 63 {
            return Ok(Value::int(i64::MIN));
        }
    }
    if words.data.len() < words.data.capacity() / 2 {
        words = copy(ctx, Magnitude::Words(&words.data))?;
    }
    let mut low_zero_bits = 0;
    for (i, &word) in words.data.iter().enumerate() {
        work(ctx, i, words.data.len())?;
        low_zero_bits += word.trailing_zeros() as usize;
        if word != 0 {
            break;
        }
    }
    let header = ctx.reserve(Big::header_bytes())?;
    let (data, storage) = words.into_parts();
    let storage = Big::storage(ctx, storage)?;
    Ok(Value(Kind::Big(Arc::new(Big {
        negative,
        words: Arc::new(data),
        zeros: low_zero_bits,
        storage,
        header,
    }))))
}

fn compare_magnitude(
    ctx: &mut CallContext,
    a: Magnitude<'_>,
    b: Magnitude<'_>,
) -> Result<Ordering> {
    if a.len() != b.len() {
        return Ok(a.len().cmp(&b.len()));
    }
    for i in 0..a.len() {
        work(ctx, i, a.len())?;
        let order = a.word(a.len() - 1 - i).cmp(&b.word(a.len() - 1 - i));
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

pub(crate) fn compare(ctx: &mut CallContext, a: &Value, b: &Value) -> Result<Ordering> {
    let (an, a) = parts(a)?;
    let (bn, b) = parts(b)?;
    if an != bn {
        return Ok(bn.cmp(&an));
    }
    let order = compare_magnitude(ctx, a, b)?;
    Ok(if an { order.reverse() } else { order })
}

pub(crate) fn compare_float(
    ctx: &mut CallContext,
    integer: &Value,
    float: f64,
) -> Result<Option<Ordering>> {
    if float.is_nan() {
        return Ok(None);
    }
    if float.is_infinite() {
        return Ok(Some(if float.is_sign_negative() {
            Ordering::Greater
        } else {
            Ordering::Less
        }));
    }
    let (negative, magnitude) = parts(integer)?;
    let bits = float.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1u64 << 52) - 1) | if exponent == 0 { 0 } else { 1u64 << 52 };
    let shift = exponent.max(1) - 1075;
    let mut words = [0u32; 34];
    let (length, fractional) = if shift >= 0 {
        let start = to_usize(shift) / 32;
        let wide = (mantissa as u128) << (to_usize(shift) % 32);
        for i in 0..3 {
            *words.at_mut(start + i)? = crate::numeric::low_u32(wide >> (i * 32));
        }
        (start + 3, false)
    } else {
        let shift = shift.unsigned_abs();
        let whole = mantissa.checked_shr(shift).unwrap_or(0);
        words[0] = crate::numeric::low_u32(whole);
        words[1] = (whole >> 32) as u32;
        (
            2,
            shift >= 64 && mantissa != 0 || shift < 64 && mantissa & ((1u64 << shift) - 1) != 0,
        )
    };
    let length = words
        .span(0, length)?
        .iter()
        .rposition(|&n| n != 0)
        .map_or(0, |i| i + 1);
    let float_negative = float < 0.0;
    if negative != float_negative {
        return Ok(Some(float_negative.cmp(&negative)));
    }
    let mut order = compare_magnitude(ctx, magnitude, Magnitude::Words(words.span(0, length)?))?;
    if order == Ordering::Equal && fractional {
        order = Ordering::Less;
    }
    Ok(Some(if negative { order.reverse() } else { order }))
}

fn add(ctx: &mut CallContext, a: Magnitude<'_>, b: Magnitude<'_>) -> Result<Buffer<u32>> {
    let length = a.len().max(b.len());
    let mut out = Buffer::with_capacity(ctx, length + 1)?;
    let mut carry = 0u64;
    for i in 0..length {
        work(ctx, i, length)?;
        carry += a.word(i) as u64 + b.word(i) as u64;
        out.data.push(crate::numeric::low_u32(carry));
        carry >>= 32;
    }
    if carry != 0 {
        out.data.push(crate::numeric::low_u32(carry));
    }
    Ok(out)
}

fn subtract(ctx: &mut CallContext, a: &mut [u32], b: Magnitude<'_>) -> Result<()> {
    let mut borrow = 0u64;
    let length = a.len();
    for (i, slot) in a.iter_mut().enumerate() {
        work(ctx, i, length)?;
        let sub = b.word(i) as u64 + borrow;
        let word = *slot as u64;
        *slot = crate::numeric::low_u32(word.wrapping_sub(sub));
        borrow = u64::from(word < sub);
    }
    debug_assert_eq!(borrow, 0);
    Ok(())
}

/// Operands shorter than this many words multiply by the schoolbook method.
const KARATSUBA: usize = 64;
/// Operands at least this many words long multiply through number-theoretic
/// transforms.
const TRANSFORM: usize = 128;

fn multiply(ctx: &mut CallContext, a: Magnitude<'_>, b: Magnitude<'_>) -> Result<Buffer<u32>> {
    if a.len() == 0 || b.len() == 0 {
        return Ok(Buffer::empty());
    }
    let length = a
        .len()
        .checked_add(b.len())
        .ok_or_else(|| Error::new(ErrorKind::Memory, "integer size overflow"))?;
    let mut out = zeros(ctx, length)?;
    let (mut x, mut y) = ([0; 2], [0; 2]);
    multiply_into(ctx, &mut out.data, a.slice(&mut x), b.slice(&mut y))?;
    Ok(out)
}

/// Returns `a * b` in a new buffer of `a.len() + b.len()` words.
fn product(ctx: &mut CallContext, a: &[u32], b: &[u32]) -> Result<Buffer<u32>> {
    let mut out = zeros(ctx, a.len() + b.len())?;
    multiply_into(ctx, &mut out.data, a, b)?;
    Ok(out)
}

/// Adds `a * b` into `out`, which must hold the sum.
///
/// Short operands use the schoolbook method, charged one step per row and
/// one per sixteen word products. Longer ones split Karatsuba-style into
/// three half-size products, so an n-word product costs O(n^1.59) work, and
/// the longest convolve through number-theoretic transforms in O(n log n).
fn multiply_into(ctx: &mut CallContext, out: &mut [u32], a: &[u32], b: &[u32]) -> Result<()> {
    let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
    if b.is_empty() {
        return Ok(());
    }
    if b.len() >= TRANSFORM {
        return ntt::multiply_into(ctx, out, a, b);
    }
    if b.len() < KARATSUBA {
        for (i, &y) in b.iter().enumerate() {
            ctx.charge(1)?;
            let mut carry = 0u64;
            let row = out.span_mut(i, i + a.len())?;
            for (xs, slots) in a.chunks(CHUNK).zip(row.chunks_mut(CHUNK)) {
                ctx.work_bytes(size_of_val(xs))?;
                for (&x, slot) in xs.iter().zip(slots) {
                    carry += x as u64 * y as u64 + *slot as u64;
                    *slot = crate::numeric::low_u32(carry);
                    carry >>= 32;
                }
            }
            if carry != 0 {
                add_into(
                    ctx,
                    out.span_mut(i + a.len(), out.len())?,
                    &[crate::numeric::low_u32(carry)],
                )?;
            }
        }
        return Ok(());
    }
    if a.len() >= 2 * b.len() {
        for (index, chunk) in a.chunks(b.len()).enumerate() {
            multiply_into(ctx, out.span_mut(index * b.len(), out.len())?, chunk, b)?;
        }
        return Ok(());
    }
    let half = b.len() / 2;
    let (a0, a1) = a
        .split_at_checked(half)
        .ok_or(violation("Karatsuba halves must fit both operands"))?;
    let (b0, b1) = b
        .split_at_checked(half)
        .ok_or(violation("Karatsuba halves must fit both operands"))?;
    let low = product(ctx, a0, b0)?;
    let high = product(ctx, a1, b1)?;
    let mut middle = {
        let x = sum(ctx, a0, a1)?;
        let y = sum(ctx, b0, b1)?;
        product(ctx, significant(&x.data), significant(&y.data))?
    };
    // (a0 + a1)(b0 + b1) - a0 b0 - a1 b1 = a0 b1 + a1 b0 >= 0.
    subtract(
        ctx,
        &mut middle.data,
        Magnitude::Words(significant(&low.data)),
    )?;
    subtract(
        ctx,
        &mut middle.data,
        Magnitude::Words(significant(&high.data)),
    )?;
    add_into(ctx, out, significant(&low.data))?;
    add_into(
        ctx,
        out.span_mut(half, out.len())?,
        significant(&middle.data),
    )?;
    add_into(
        ctx,
        out.span_mut(2 * half, out.len())?,
        significant(&high.data),
    )
}

/// Returns `a + b` in a new buffer one word longer than the longer operand.
fn sum(ctx: &mut CallContext, a: &[u32], b: &[u32]) -> Result<Buffer<u32>> {
    add(ctx, Magnitude::Words(a), Magnitude::Words(b))
}

/// Drops high zero words without charging; callers charge the words they then read.
fn significant(mut words: &[u32]) -> &[u32] {
    while let Some((0, rest)) = words.split_last() {
        words = rest;
    }
    words
}

/// Adds `value` into `out`, propagating the carry; `out` must hold the sum.
fn add_into(ctx: &mut CallContext, out: &mut [u32], value: &[u32]) -> Result<()> {
    let mut carry = 0u64;
    let slots = out.span_mut(0, value.len())?;
    for (words, slots) in value.chunks(CHUNK).zip(slots.chunks_mut(CHUNK)) {
        ctx.work_bytes(size_of_val(words))?;
        for (&word, slot) in words.iter().zip(slots) {
            carry += *slot as u64 + word as u64;
            *slot = crate::numeric::low_u32(carry);
            carry >>= 32;
        }
    }
    // A carry ripples through words that were all ones, at the same rate.
    let mut i = value.len();
    while carry != 0 {
        if (i - value.len()).is_multiple_of(16) {
            ctx.charge(1)?;
        }
        let slot = out.at_mut(i)?;
        carry += *slot as u64;
        *slot = crate::numeric::low_u32(carry);
        carry >>= 32;
        i += 1;
    }
    Ok(())
}

fn divide_small(ctx: &mut CallContext, words: &mut Vec<u32>, divisor: u32) -> Result<u32> {
    let mut remainder = 0u64;
    let length = words.len();
    for (i, word) in words.iter_mut().rev().enumerate() {
        work(ctx, i, length)?;
        let value = remainder << 32 | *word as u64;
        *word = convert(value / divisor as u64)?;
        remainder = value % divisor as u64;
    }
    trim(ctx, words)?;
    Ok(convert(remainder)?)
}

fn divide(
    ctx: &mut CallContext,
    a: Magnitude<'_>,
    b: Magnitude<'_>,
) -> Result<(Buffer<u32>, Buffer<u32>)> {
    if b.len() == 0 {
        return Err(Error::new(ErrorKind::Arithmetic, "division by zero")
            .with_class(crate::ErrorClass::ZeroDivision));
    }
    if compare_magnitude(ctx, a, b)? == Ordering::Less {
        return Ok((Buffer::empty(), copy(ctx, a)?));
    }
    if b.len() == 1 {
        let mut quotient = copy(ctx, a)?;
        let remainder = divide_small(ctx, &mut quotient.data, b.word(0))?;
        return Ok((quotient, copy(ctx, Magnitude::Small(remainder as u64))?));
    }
    let (mut x, mut y) = ([0; 2], [0; 2]);
    let (a, b) = (a.slice(&mut x), b.slice(&mut y));
    let quotient = a.len() - b.len();
    if b.len().min(quotient) >= division::THRESHOLD && b.len().max(quotient) >= division::LONG {
        return division::divide(ctx, a, b);
    }
    long_divide(ctx, a, b)
}

/// Shifts `words` left by `shift` bits below 32 into a new buffer of
/// `length` words, which must hold the result.
fn shifted(ctx: &mut CallContext, words: &[u32], shift: u32, length: usize) -> Result<Buffer<u32>> {
    let mut out = zeros(ctx, length)?;
    for (i, &word) in words.iter().enumerate() {
        work(ctx, i, words.len())?;
        let wide = (word as u64) << shift;
        *out.at_mut(i)? |= crate::numeric::low_u32(wide);
        if (wide >> 32) != 0 {
            *out.at_mut(i + 1)? = (wide >> 32) as u32;
        }
    }
    Ok(out)
}

/// The low word of `value`'s two's complement, for arithmetic that keeps its
/// borrow in the high word.
#[inline]
fn low_word(value: i64) -> u32 {
    let [a, b, c, d, ..] = value.to_le_bytes();
    u32::from_le_bytes([a, b, c, d])
}

/// Divides by a divisor of at least two words with Knuth's algorithm D,
/// estimating one quotient word at a time from the leading words. Each
/// quotient word costs one step and a charged pass over the divisor, so the
/// work is proportional to the product of the quotient and divisor lengths.
fn long_divide(ctx: &mut CallContext, a: &[u32], b: &[u32]) -> Result<(Buffer<u32>, Buffer<u32>)> {
    let n = b.len();
    let m = a.len() - n;
    // Normalizing puts the divisor's top bit in its leading word.
    let shift = b.at(n - 1)?.leading_zeros();
    let divisor = shifted(ctx, b, shift, n)?;
    let mut rest = shifted(ctx, a, shift, a.len() + 1)?;
    let (v, u) = (&divisor.data, &mut rest.data);
    let mut quotient = zeros(ctx, m + 1)?;
    for j in (0..=m).rev() {
        ctx.charge(1)?;
        let top = (*u.at(j + n)? as u64) << 32 | *u.at(j + n - 1)? as u64;
        let mut estimate = top / *v.at(n - 1)? as u64;
        let mut remainder = top % *v.at(n - 1)? as u64;
        while estimate > u32::MAX as u64
            || estimate * *v.at(n - 2)? as u64 > (remainder << 32 | *u.at(j + n - 2)? as u64)
        {
            estimate -= 1;
            remainder += *v.at(n - 1)? as u64;
            if remainder > u32::MAX as u64 {
                break;
            }
        }
        let mut borrow = 0i64;
        let row = u.span_mut(j, j + n)?;
        for (divisors, slots) in v.chunks(CHUNK).zip(row.chunks_mut(CHUNK)) {
            ctx.work_bytes(size_of_val(divisors))?;
            for (&divisor, slot) in divisors.iter().zip(slots) {
                let product = estimate * divisor as u64;
                let difference = *slot as i64 - borrow - to_i64(product & u32::MAX as u64);
                *slot = low_word(difference);
                borrow = to_i64(product >> 32) - (difference >> 32);
            }
        }
        let difference = *u.at(j + n)? as i64 - borrow;
        *u.at_mut(j + n)? = low_word(difference);
        if difference < 0 {
            // The estimate was one too large: add the divisor back.
            estimate -= 1;
            let mut carry = 0u64;
            let row = u.span_mut(j, j + n)?;
            for (divisors, slots) in v.chunks(CHUNK).zip(row.chunks_mut(CHUNK)) {
                ctx.work_bytes(size_of_val(divisors))?;
                for (&divisor, slot) in divisors.iter().zip(slots) {
                    carry += *slot as u64 + divisor as u64;
                    *slot = crate::numeric::low_u32(carry);
                    carry >>= 32;
                }
            }
            let slot = u.at_mut(j + n)?;
            *slot = slot.wrapping_add(crate::numeric::low_u32(carry));
        }
        *quotient.at_mut(j)? = convert(estimate)?;
    }
    let mut remainder = zeros(ctx, n)?;
    for i in 0..n {
        work(ctx, i, n)?;
        let wide = (*u.at(i + 1)? as u64) << 32 | *u.at(i)? as u64;
        *remainder.at_mut(i)? = crate::numeric::low_u32(wide >> shift);
    }
    trim(ctx, &mut remainder.data)?;
    Ok((quotient, remainder))
}

/// Changes only the sign of a big integer unless the result fits in an i64.
pub(crate) fn negate(ctx: &mut CallContext, value: &Value, absolute: bool) -> Result<Value> {
    if let Kind::Big(big) = &value.0 {
        let negative = !absolute && !big.negative;
        if negative && big.words.as_slice() == [0, 1 << 31] {
            return Ok(Value::int(i64::MIN));
        }
        return Ok(Value(Kind::Big(Big::with_sign(ctx, big, negative)?)));
    }
    let (negative, magnitude) = parts(value)?;
    let words = copy(ctx, magnitude)?;
    finish(ctx, !absolute && !negative, words)
}

pub(crate) fn binary(ctx: &mut CallContext, op: &str, a: &Value, b: &Value) -> Result<Value> {
    if op == "**" {
        return power(ctx, a, b);
    }
    let (an, am) = parts(a)?;
    let (mut bn, bm) = parts(b)?;
    match op {
        "+" | "-" => {
            bn ^= op == "-" && bm.len() != 0;
            if an == bn {
                let words = add(ctx, am, bm)?;
                finish(ctx, an, words)
            } else {
                let (negative, larger, smaller) =
                    if compare_magnitude(ctx, am, bm)? == Ordering::Less {
                        (bn, bm, am)
                    } else {
                        (an, am, bm)
                    };
                let mut words = copy(ctx, larger)?;
                subtract(ctx, &mut words.data, smaller)?;
                finish(ctx, negative, words)
            }
        }
        "*" => {
            let words = multiply(ctx, am, bm)?;
            finish(ctx, an != bn, words)
        }
        "//" | "%" | "remainder" => {
            let (mut quotient, mut remainder) = divide(ctx, am, bm)?;
            if op != "remainder" && !remainder.data.is_empty() && an != bn {
                quotient = add(ctx, Magnitude::Words(&quotient.data), Magnitude::Small(1))?;
                let mut corrected = copy(ctx, bm)?;
                subtract(ctx, &mut corrected.data, Magnitude::Words(&remainder.data))?;
                remainder = corrected;
            }
            if op == "//" {
                finish(ctx, an != bn, quotient)
            } else {
                finish(ctx, if op == "remainder" { an } else { bn }, remainder)
            }
        }
        _ => Err(Error::new(ErrorKind::Type, "unsupported integer operator")),
    }
}

const FLOAT_DIGITS: i64 = f64::MANTISSA_DIGITS as i64;
const FLOAT_MIN_EXP: i64 = f64::MIN_EXP as i64;

/// Divides two integers to the float nearest their exact quotient, rounding
/// half to even, as `/` does (ADR-008). A zero divisor raises
/// `ZeroDivisionError` and a quotient beyond the float range raises; one
/// too small for a float is zero.
pub(crate) fn true_divide(ctx: &mut CallContext, a: &Value, b: &Value) -> Result<Value> {
    let (an, am) = parts(a)?;
    let (bn, bm) = parts(b)?;
    if bm.len() == 0 {
        return Err(Error::new(ErrorKind::Arithmetic, "division by zero")
            .with_class(crate::ErrorClass::ZeroDivision));
    }
    let signed = |value: f64| Value::float(if an != bn { -value } else { value });
    if am.len() == 0 {
        return Ok(signed(0.0));
    }
    let (a_bits, b_bits) = (to_i64(am.bits()), to_i64(bm.bits()));
    // Both operands are exact floats, so one float division rounds correctly.
    if a_bits <= FLOAT_DIGITS && b_bits <= FLOAT_DIGITS {
        return Ok(signed(am.window(0) as f64 / bm.window(0) as f64));
    }
    let overflow = || {
        Error::new(
            ErrorKind::Arithmetic,
            "integer division result is out of float range",
        )
    };
    let diff = a_bits - b_bits;
    if diff > i64::from(f64::MAX_EXP) {
        return Err(overflow());
    }
    if diff < FLOAT_MIN_EXP - FLOAT_DIGITS - 1 {
        return Ok(signed(0.0));
    }
    // Keep two or three extra bits beyond the normal or subnormal precision.
    let shift = diff.max(FLOAT_MIN_EXP) - FLOAT_DIGITS - 2;
    let rounded = match bounded_quotient(am, bm, diff, shift) {
        Some(rounded) => rounded,
        None => exact_quotient(ctx, am, bm, shift)?,
    };
    let bits = i64::from(u64::BITS - rounded.leading_zeros());
    if shift + bits > i64::from(f64::MAX_EXP) {
        return Err(overflow());
    }
    // Two exact steps, since 2^shift alone may not be a normal float.
    let half = shift / 2;
    Ok(signed(
        rounded as f64 * power_of_two(half) * power_of_two(shift - half),
    ))
}

/// Bound each normalized magnitude between its top 64 bits and that prefix
/// plus one. Rounding is monotone, so agreement at both ends proves the
/// result even if the discarded words put the quotient near a midpoint.
fn bounded_quotient(am: Magnitude<'_>, bm: Magnitude<'_>, diff: i64, shift: i64) -> Option<u64> {
    let prefix = |m: Magnitude<'_>| {
        let bits = m.bits();
        u128::from(m.window(bits.saturating_sub(64))) << 64usize.saturating_sub(bits)
    };
    let (a, b) = (prefix(am), prefix(bm));
    let endpoint = |n: u128, d: u128| {
        // diff - shift is at most 55, so even (2^64 << 55) fits.
        let scaled = n << (diff - shift);
        let whole = u64::try_from(scaled / d).ok()?;
        Some(round_quotient(whole, !scaled.is_multiple_of(d), shift))
    };
    let lower = endpoint(a, b + 1)?;
    let upper = endpoint(a + 1, b)?;
    (lower == upper).then_some(lower)
}

fn exact_quotient(
    ctx: &mut CallContext,
    am: Magnitude<'_>,
    bm: Magnitude<'_>,
    shift: i64,
) -> Result<u64> {
    let (scaled, mut inexact) = if shift <= 0 {
        (shift_left(ctx, am, to_usize(-shift))?, false)
    } else {
        shift_right(ctx, am, to_usize(shift))?
    };
    let (quotient, remainder) = divide(ctx, Magnitude::Words(&scaled.data), bm)?;
    inexact |= remainder.data.iter().any(|&word| word != 0);
    let whole = Magnitude::Words(&quotient.data).window(0);
    Ok(round_quotient(whole, inexact, shift))
}

/// Round a scaled quotient to nearest, breaking exact ties toward even.
fn round_quotient(whole: u64, inexact: bool, shift: i64) -> u64 {
    let bits = i64::from(u64::BITS - whole.leading_zeros());
    let extra = bits.max(FLOAT_MIN_EXP - shift) - FLOAT_DIGITS;
    let mask = 1u64 << (extra - 1);
    let mut low = whole | u64::from(inexact);
    if low & mask != 0 && low & (3 * mask - 1) != 0 {
        low += mask;
    }
    low & !(2 * mask - 1)
}

/// 2^`exponent`, for an exponent of a normal float.
fn power_of_two(exponent: i64) -> f64 {
    f64::from_bits(unsigned_bits(exponent + 1023) << 52)
}

fn shift_left(ctx: &mut CallContext, value: Magnitude<'_>, bits: usize) -> Result<Buffer<u32>> {
    let (words, offset) = (bits / 32, convert::<u32, _>(bits % 32)?);
    let mut out = zeros(ctx, words + value.len() + 1)?;
    for i in 0..value.len() {
        work(ctx, i, value.len())?;
        let wide = (value.word(i) as u64) << offset;
        *out.at_mut(words + i)? |= crate::numeric::low_u32(wide);
        *out.at_mut(words + i + 1)? = (wide >> 32) as u32;
    }
    trim(ctx, &mut out.data)?;
    Ok(out)
}

/// `value` shifted right by `bits`, and whether any bit shifted out was set.
fn shift_right(
    ctx: &mut CallContext,
    value: Magnitude<'_>,
    bits: usize,
) -> Result<(Buffer<u32>, bool)> {
    let (words, offset) = (bits / 32, convert::<u32, _>(bits % 32)?);
    let mut lost = false;
    for i in 0..words.min(value.len()) {
        work(ctx, i, value.len())?;
        lost |= value.word(i) != 0;
    }
    lost |= offset != 0 && value.word(words) & ((1 << offset) - 1) != 0;
    let length = value.len().saturating_sub(words);
    let mut out = zeros(ctx, length)?;
    for i in 0..length {
        work(ctx, i, length)?;
        let wide = (value.word(words + i + 1) as u64) << 32 | value.word(words + i) as u64;
        *out.at_mut(i)? = crate::numeric::low_u32(wide >> offset);
    }
    trim(ctx, &mut out.data)?;
    Ok((out, lost))
}

fn power(ctx: &mut CallContext, a: &Value, b: &Value) -> Result<Value> {
    let (negative, exponent) = parts(b)?;
    if negative {
        return Err(crate::ops::negative_integer_exponent());
    }
    if exponent.len() == 0 {
        return Ok(Value::int(1));
    }
    if let Kind::Int(base @ (-1..=1)) = a.0 {
        return Ok(Value::int(if base == -1 && exponent.word(0) & 1 == 0 {
            1
        } else {
            base
        }));
    }
    let Some(mut exponent) = b.as_int().and_then(|n| u64::try_from(n).ok()) else {
        return ctx.guard(
            ErrorKind::Arithmetic,
            "integer exponentiation exponent is too large",
        );
    };
    let bits = parts(a)?.1.bits() as u128;
    let projected = (bits - 1) * exponent as u128 + 1;
    let bytes = usize::try_from(projected.div_ceil(32) * 4)
        .map_err(|_| Error::new(ErrorKind::Memory, "integer size overflow"))?;
    // Reject impossible growth before starting repeated squaring.
    drop(ctx.reserve(bytes)?);
    ctx.charge(u64::try_from(projected.div_ceil(256)).unwrap_or(u64::MAX))?;
    let (negative, magnitude) = parts(a)?;
    let low_zero_bits = match &a.0 {
        Kind::Big(big) => big.zeros,
        _ => magnitude.word(0).trailing_zeros() as usize,
    };
    if low_zero_bits + 1 == magnitude.bits() {
        // A power of two raised to a power is a single bit, set directly.
        let bit = (projected - 1) as usize;
        let mut words = zeros(ctx, bit / 32 + 1)?;
        *words.at_mut(bit / 32)? = 1 << (bit % 32);
        return finish(ctx, negative && exponent & 1 != 0, words);
    }
    let mut result = Value::int(1);
    let mut base = a.clone();
    while exponent != 0 {
        ctx.charge(1)?;
        if exponent & 1 != 0 {
            result = binary(ctx, "*", &result, &base)?;
        }
        exponent >>= 1;
        if exponent != 0 {
            base = binary(ctx, "*", &base, &base)?;
        }
    }
    Ok(result)
}

pub(crate) fn odd(value: &Value) -> crate::checked::Access<bool> {
    Ok(parts(value)?.1.word(0) & 1 != 0)
}

pub(crate) fn bits(value: &Value) -> crate::checked::Access<usize> {
    Ok(parts(value)?.1.bits())
}

pub(crate) fn divmod(ctx: &mut CallContext, a: &Value, b: &Value) -> Result<(Value, Value)> {
    let (an, am) = parts(a)?;
    let (bn, bm) = parts(b)?;
    let (mut quotient, mut remainder) = divide(ctx, am, bm)?;
    if !remainder.data.is_empty() && an != bn {
        quotient = add(ctx, Magnitude::Words(&quotient.data), Magnitude::Small(1))?;
        let mut corrected = copy(ctx, bm)?;
        subtract(ctx, &mut corrected.data, Magnitude::Words(&remainder.data))?;
        remainder = corrected;
    }
    Ok((
        finish(ctx, an != bn, quotient)?,
        finish(ctx, bn, remainder)?,
    ))
}

/// Converts a float truncated toward zero; `method` names a non-finite value's
/// failure as Go does.
pub(crate) fn from_float(ctx: &mut CallContext, value: f64, method: &str) -> Result<Value> {
    if !value.is_finite() {
        return Err(Error::new(
            ErrorKind::Arithmetic,
            format!("{method} result out of int64 range"),
        ));
    }
    if value >= i64::MIN as f64 && value < 9223372036854775808.0 {
        return Ok(Value::int(crate::numeric::float_to_i64(value)));
    }
    let bits = value.abs().to_bits();
    let shift = ((bits >> 52) & 0x7ff) as usize - 1075;
    let mantissa = bits & ((1u64 << 52) - 1) | 1u64 << 52;
    let start = shift / 32;
    let wide = (mantissa as u128) << (shift % 32);
    let mut words = zeros(ctx, start + 3)?;
    for i in 0..3 {
        *words.at_mut(start + i)? = crate::numeric::low_u32(wide >> (i * 32));
    }
    finish(ctx, value < 0.0, words)
}

pub(crate) fn parse(ctx: &mut CallContext, text: &[u8], radix: u32) -> Result<Value> {
    let digits = text.len() - usize::from(matches!(text.first(), Some(b'-' | b'+')));
    if digits > 100_000 {
        return ctx.guard(
            ErrorKind::Argument,
            "integer conversion exceeds 100000 digits",
        );
    }
    parse_digits(ctx, text, radix)
}

pub(crate) fn parse_digits(ctx: &mut CallContext, text: &[u8], radix: u32) -> Result<Value> {
    if !(2..=36).contains(&radix) {
        return Err(Error::new(
            ErrorKind::Argument,
            "integer base must be between 2 and 36",
        ));
    }
    let negative = text.first() == Some(&b'-');
    let text = if matches!(text.first(), Some(b'-' | b'+')) {
        text.tail(1)?
    } else {
        text
    };
    if text.is_empty() {
        return Err(Error::new(ErrorKind::Argument, "invalid integer"));
    }
    let mut compact = Some(0u64);
    for &byte in text {
        ctx.charge(1)?;
        let digit = (byte as char)
            .to_digit(radix)
            .ok_or_else(|| Error::new(ErrorKind::Argument, "invalid integer digit"))?;
        compact = compact
            .and_then(|value| value.checked_mul(radix as u64))
            .and_then(|value| value.checked_add(digit as u64));
    }
    let Some(value) = compact else {
        let words = radix::parse(ctx, text, radix)?;
        return finish(ctx, negative, words);
    };
    if let Ok(n) = i64::try_from(value) {
        return Ok(Value::int(if negative { -n } else { n }));
    }
    if negative && value == 1u64 << 63 {
        return Ok(Value::int(i64::MIN));
    }
    let words = copy(ctx, Magnitude::Small(value))?;
    finish(ctx, negative, words)
}

pub(crate) fn format(ctx: &mut CallContext, value: &Value, radix: u32) -> Result<Buffer<u8>> {
    if !(2..=36).contains(&radix) {
        return Err(Error::new(
            ErrorKind::Argument,
            "integer base must be between 2 and 36",
        ));
    }
    let (negative, magnitude) = parts(value)?;
    let capacity = magnitude.bits() / radix.ilog2() as usize + 2;
    let mut out = Buffer::with_capacity(ctx, capacity)?;
    if radix.is_power_of_two() && magnitude.len() > radix::DIRECT {
        // Long magnitudes read their digits' bits directly.
        if negative {
            out.data.push(b'-');
        }
        let mut scratch = [0; 2];
        radix::format_bits(
            ctx,
            magnitude.slice(&mut scratch),
            radix.trailing_zeros(),
            &mut out,
        )?;
        return Ok(out);
    }
    if magnitude.len() > limbs::DIRECT {
        // Long magnitudes convert by halves in limbs of the radix.
        if negative {
            out.data.push(b'-');
        }
        let mut scratch = [0; 2];
        limbs::format(ctx, magnitude.slice(&mut scratch), radix, &mut out)?;
        return Ok(out);
    }
    let mut words = copy(ctx, magnitude)?;
    let mut power = radix;
    let mut width = 1;
    while let Some(next) = power.checked_mul(radix) {
        power = next;
        width += 1;
    }
    while !words.data.is_empty() {
        ctx.charge(1)?;
        let mut digits = divide_small(ctx, &mut words.data, power)?;
        for _ in 0..width {
            out.push(
                ctx,
                *b"0123456789abcdefghijklmnopqrstuvwxyz".at((digits % radix) as usize)?,
            )?;
            digits /= radix;
            if words.data.is_empty() && digits == 0 {
                break;
            }
        }
    }
    if out.data.is_empty() {
        out.push(ctx, b'0')?;
    }
    if negative {
        out.push(ctx, b'-')?;
    }
    let length = out.data.len() / 2;
    for i in 0..length {
        work(ctx, i, length)?;
        let end = out.data.len() - 1 - i;
        out.data.swap(i, end);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, numeric::float_to_u64};

    #[test]
    fn undersized_arithmetic_buffers_report_internal_errors() {
        let mut ctx = unlimited_context();
        let error = multiply_into(&mut ctx, &mut [], &[1], &[1]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        let error = add_into(&mut ctx, &mut [u32::MAX], &[1]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
    }

    #[test]
    fn long_schoolbook_rows_preserve_chunk_charges_and_stop_before_unpaid_work() {
        let a = vec![1; 2 * CHUNK + 7];
        let b = [1, 1, 1];
        let mut out = vec![0; a.len() + b.len()];
        let mut ctx = unlimited_context();
        multiply_into(&mut ctx, &mut out, &a, &b).unwrap();
        assert_eq!(trimmed(out), schoolbook(&a, &b));
        assert_eq!(ctx.stats().steps, 3 * (1 + (a.len() as u64).div_ceil(16)));

        let mut ctx = CallContext::new(crate::CallOptions {
            limits: crate::Limits {
                steps: Some(1 + CHUNK as u64 / 16),
                ..crate::Limits::default()
            },
            ..crate::CallOptions::default()
        });
        let mut out = vec![0; a.len() + b.len()];
        let error = multiply_into(&mut ctx, &mut out, &a, &b).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Steps);
        assert_eq!(ctx.stats().steps, 1 + 2 * CHUNK as u64 / 16);
        let (paid, unpaid) = out.split_at_checked(CHUNK).unwrap();
        assert!(paid.iter().all(|&word| word == 1));
        assert!(unpaid.iter().all(|&word| word == 0));
        assert_eq!(ctx.checkpoint().unwrap_err(), error);
    }

    #[test]
    fn long_additions_preserve_chunk_charges_and_stop_before_unpaid_work() {
        let value = vec![1; 2 * CHUNK + 7];
        let mut out = vec![1; value.len()];
        let mut ctx = unlimited_context();
        add_into(&mut ctx, &mut out, &value).unwrap();
        assert!(out.iter().all(|&word| word == 2));
        assert_eq!(ctx.stats().steps, 33);

        let mut ctx = CallContext::new(crate::CallOptions {
            limits: crate::Limits {
                steps: Some(16),
                ..crate::Limits::default()
            },
            ..crate::CallOptions::default()
        });
        let mut out = vec![1; value.len()];
        let error = add_into(&mut ctx, &mut out, &value).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Steps);
        assert_eq!(ctx.stats().steps, 32);
        let (paid, unpaid) = out.split_at_checked(CHUNK).unwrap();
        assert!(paid.iter().all(|&word| word == 2));
        assert!(unpaid.iter().all(|&word| word == 1));
        assert_eq!(ctx.checkpoint().unwrap_err(), error);
    }

    #[test]
    fn long_division_preserves_chunk_charges() {
        let divisor = vec![1; 2 * CHUNK + 7];
        let mut dividend = divisor.clone();
        dividend[0] += 1;
        let mut ctx = unlimited_context();
        let (quotient, remainder) = long_divide(&mut ctx, &dividend, &divisor).unwrap();
        assert_eq!(quotient.data, [1]);
        assert_eq!(remainder.data, [1]);
        assert_eq!(ctx.stats().steps, 266);
    }

    #[test]
    fn quotient_bounds_agree_with_long_division_across_word_and_exponent_boundaries() {
        let mut ctx = unlimited_context();
        let mut words = Words(0x1b72_d239_ef09_4375);
        for a_len in [1, 2, 3, 4, 32, 33, 34, 35, 64] {
            for b_len in [1, 2, 3, 4, 32, 33, 34, 35, 64] {
                for _ in 0..32 {
                    let (a, b) = (words.take(a_len), words.take(b_len));
                    let (am, bm) = (Magnitude::Words(&a), Magnitude::Words(&b));
                    let diff = to_i64(am.bits()) - to_i64(bm.bits());
                    if !(-1075..=1024).contains(&diff) {
                        continue;
                    }
                    let shift = diff.max(FLOAT_MIN_EXP) - FLOAT_DIGITS - 2;
                    if let Some(fast) = bounded_quotient(am, bm, diff, shift) {
                        assert_eq!(fast, exact_quotient(&mut ctx, am, bm, shift).unwrap());
                    }
                }
            }
        }
    }

    #[test]
    fn quotient_bounds_defer_halfway_and_ambiguous_low_bits_to_long_division() {
        let mut ctx = unlimited_context();
        let unit = power(&mut ctx, &Value::int(2), &Value::int(256)).unwrap();
        // Keep the midpoint and both immediate neighbours in the same prefix.
        let unit = binary(&mut ctx, "+", &unit, &Value::int(1)).unwrap();
        let denominator = binary(&mut ctx, "*", &Value::int(1 << 53), &unit).unwrap();
        let bm = parts(&denominator).unwrap().1;
        // The two midpoints surrounding the first odd significand above 1.
        for odd in [1, 3] {
            let midpoint = binary(&mut ctx, "*", &Value::int((1 << 53) + odd), &unit).unwrap();
            let visible = binary(&mut ctx, "//", &unit, &Value::int(64)).unwrap();
            for (delta, resolved) in [
                (Value::int(0), false),
                (Value::int(1), false),
                (visible, true),
            ] {
                for op in ["+", "-"] {
                    let numerator = binary(&mut ctx, op, &midpoint, &delta).unwrap();
                    let am = parts(&numerator).unwrap().1;
                    let exact = exact_quotient(&mut ctx, am, bm, -55).unwrap();
                    let fast = bounded_quotient(am, bm, 0, -55);
                    assert_eq!(fast, resolved.then_some(exact));
                    let result = true_divide(&mut ctx, &numerator, &denominator).unwrap();
                    assert_eq!(result.as_float(), Some(exact as f64 * power_of_two(-55)));
                }
            }
        }
    }

    #[test]
    fn exact_integer_ratios_need_no_division_scratch() {
        let mut ctx = unlimited_context();
        let denominator = big(vec![u32::MAX; 8192]);
        let numerator = binary(&mut ctx, "*", &denominator, &Value::int(-3)).unwrap();
        ctx.options.limits.memory_bytes = Some(ctx.memory_used());
        let ratio = true_divide(&mut ctx, &numerator, &denominator).unwrap();
        assert_eq!(ratio.as_float(), Some(-3.0));
    }

    #[test]
    fn imported_backing_has_independent_budget_lifetimes() {
        let host = Value::parse_integer(&"f".repeat(8192), 16).unwrap();
        let mut first = CallContext::new(CallOptions::default());
        let original = first.import(&host).unwrap();
        let mut second = CallContext::new(CallOptions::default());
        let imported = second.import(&original).unwrap();
        let (Kind::Big(a), Kind::Big(b)) = (&original.0, &imported.0) else {
            panic!()
        };
        assert!(Arc::ptr_eq(&a.words, &b.words));
        let retained = first.stats().retained_memory_bytes;
        assert!(retained >= 4096);
        assert_eq!(second.stats().retained_memory_bytes, retained);
        let alias = first.import(&original).unwrap();
        assert_eq!(first.stats().retained_memory_bytes, retained);
        drop(original);
        assert_eq!(first.stats().retained_memory_bytes, retained);
        drop(alias);
        assert_eq!(first.stats().retained_memory_bytes, 0);
        assert_eq!(second.stats().retained_memory_bytes, retained);
        drop(imported);
        assert_eq!(second.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn sign_changes_share_words_and_keep_their_charge_until_the_last_owner_drops() {
        let mut ctx = unlimited_context();
        let positive = parse(&mut ctx, &vec![b'f'; 8192], 16).unwrap();
        let retained = ctx.memory_used();
        let steps = ctx.stats().steps;
        ctx.options.limits.memory_bytes = Some(retained + Big::header_bytes());
        let same = negate(&mut ctx, &positive, true).unwrap();
        assert_eq!(ctx.memory_used(), retained);
        let negative = negate(&mut ctx, &positive, false).unwrap();
        let (Kind::Big(a), Kind::Big(b)) = (&positive.0, &negative.0) else {
            panic!()
        };
        assert!(Arc::ptr_eq(&a.words, &b.words));
        assert!(!a.negative && b.negative);
        assert_eq!(ctx.memory_used(), retained + Big::header_bytes());
        drop(positive);
        drop(same);
        assert_eq!(ctx.memory_used(), retained);
        let absolute = negate(&mut ctx, &negative, true).unwrap();
        assert!(matches!(&absolute.0, Kind::Big(n) if !n.negative));
        assert_eq!(ctx.stats().steps, steps);
        drop(negative);
        drop(absolute);
        assert_eq!(ctx.memory_used(), 0);
    }

    #[test]
    fn negating_two_to_the_63rd_returns_a_compact_integer_without_allocating() {
        let mut ctx = unlimited_context();
        let positive = negate(&mut ctx, &Value::int(i64::MIN), true).unwrap();
        ctx.options.limits.memory_bytes = Some(ctx.memory_used());
        assert_eq!(
            negate(&mut ctx, &positive, false).unwrap().as_int(),
            Some(i64::MIN)
        );
        assert!(matches!(
            negate(&mut ctx, &positive, true).unwrap().0,
            Kind::Big(_)
        ));
    }

    /// Deterministic xorshift words, so failures reproduce.
    struct Words(u64);

    impl Words {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            crate::numeric::low_u32(self.0 >> 16)
        }

        /// Returns `length` words shaped to reach carry, borrow and correction paths.
        fn take(&mut self, length: usize) -> Vec<u32> {
            let shape = self.next() % 4;
            let mut words: Vec<u32> = (0..length)
                .map(|_| match shape {
                    0 => u32::MAX,
                    1 => self.next() | 0x8000_0000,
                    2 => self.next() & 0x0000_ffff,
                    _ => self.next(),
                })
                .collect();
            if let Some(last) = words.last_mut() {
                *last |= 1;
            }
            words
        }
    }

    fn schoolbook(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = vec![0u32; a.len() + b.len()];
        for (i, &x) in a.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &y) in b.iter().enumerate() {
                carry += x as u64 * y as u64 + out[i + j] as u64;
                out[i + j] = crate::numeric::low_u32(carry);
                carry >>= 32;
            }
            out[i + b.len()] = crate::numeric::low_u32(carry);
        }
        while out.last() == Some(&0) {
            out.pop();
        }
        out
    }

    fn trimmed(mut words: Vec<u32>) -> Vec<u32> {
        while words.last() == Some(&0) {
            words.pop();
        }
        words
    }

    #[test]
    fn split_products_and_long_division_agree_with_schoolbook_arithmetic() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut words = Words(0x9e37_79b9_7f4a_7c15);
        let sizes = [1, 2, 3, 31, 63, 64, 65, 100, 127, 128, 129, 200, 257, 400];
        for &x in &sizes {
            for &y in &sizes {
                let (a, b) = (words.take(x), words.take(y));
                let product =
                    multiply(&mut ctx, Magnitude::Words(&a), Magnitude::Words(&b)).unwrap();
                let expected = schoolbook(&a, &b);
                assert_eq!(trimmed(product.data.clone()), expected, "{x} x {y}");
                // Dividing the product plus a smaller remainder recovers both.
                let remainder = trimmed(words.take(y.min(x)));
                let remainder = if compare_magnitude(
                    &mut ctx,
                    Magnitude::Words(&remainder),
                    Magnitude::Words(&b),
                )
                .unwrap()
                    == Ordering::Less
                {
                    remainder
                } else {
                    Vec::new()
                };
                let mut dividend = product.data.clone();
                add_into(&mut ctx, &mut dividend, &remainder).unwrap();
                let dividend = trimmed(dividend);
                let (quotient, rest) =
                    divide(&mut ctx, Magnitude::Words(&dividend), Magnitude::Words(&b)).unwrap();
                assert_eq!(trimmed(quotient.data), trimmed(a.clone()), "{x} / {y}");
                assert_eq!(rest.data, remainder, "{x} % {y}");
            }
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn transform_products_agree_with_schoolbook_arithmetic() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut words = Words(0x51a3_c0de_1234_9876);
        for (x, y) in [
            (1, 1),
            (2, 1),
            (5, 3),
            (64, 64),
            (100, 7),
            (256, 256),
            (257, 255),
            (1000, 300),
            (3000, 40),
            (4096, 9),
            (513, 513),
        ] {
            let (a, b) = (words.take(x), words.take(y));
            // Products add into whatever the output already holds.
            let base = words.take(x + y);
            let mut out = base.clone();
            out.push(0);
            ntt::multiply_into(&mut ctx, &mut out, &a, &b).unwrap();
            let mut expected = schoolbook(&a, &b);
            expected.resize(x + y + 1, 0);
            add_into(&mut ctx, &mut expected, &base).unwrap();
            assert_eq!(trimmed(out), trimmed(expected), "{x} x {y}");
            let mut out = vec![0; 2 * x];
            ntt::multiply_into(&mut ctx, &mut out, &a, &a).unwrap();
            assert_eq!(trimmed(out), schoolbook(&a, &a), "{x} squared");
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn reciprocal_division_agrees_with_schoolbook_division() {
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.steps = None;
        let mut words = Words(0x3c6e_f372_fe94_f82b);
        // Divisor and quotient lengths from a few words to beyond the
        // transform and division thresholds, with quotients shorter than,
        // as long as and longer than their divisors.
        let (small, long) = (division::THRESHOLD, division::LONG);
        for (y, q) in [
            (2, 1),
            (2, 5),
            (3, 2),
            (5, 5),
            (7, 20),
            (20, 7),
            (130, 129),
            (129, 400),
            (300, 299),
            (300, 301),
            (small, long),
            (long, small),
            (long + 1, small - 1),
            (small - 1, long + 1),
            (1100, 300),
            (2048, 2048),
            (600, 2500),
        ] {
            for shape in 0..4 {
                let mut b = words.take(y);
                match shape {
                    // The largest normalizing shift.
                    0 => b[y - 1] = 1,
                    1 => b.fill(u32::MAX),
                    // A power of 2^32.
                    2 => {
                        b.fill(0);
                        b[y - 1] = 1;
                    }
                    _ => {}
                }
                let quotient = words.take(q);
                let product =
                    multiply(&mut ctx, Magnitude::Words(&quotient), Magnitude::Words(&b)).unwrap();
                for remainder in [Vec::new(), trimmed(words.take(y - 1)), {
                    // The largest remainder, one below the divisor.
                    let mut largest = b.clone();
                    subtract(&mut ctx, &mut largest, Magnitude::Small(1)).unwrap();
                    trimmed(largest)
                }] {
                    let mut dividend = product.data.clone();
                    dividend.push(0);
                    add_into(&mut ctx, &mut dividend, &remainder).unwrap();
                    let dividend = trimmed(dividend);
                    let (fast, rest) = division::divide(&mut ctx, &dividend, &b).unwrap();
                    assert_eq!(trimmed(fast.data), quotient, "{y}, {q}, {shape}");
                    assert_eq!(rest.data, remainder, "{y}, {q}, {shape}");
                    let (dispatched, rest) =
                        divide(&mut ctx, Magnitude::Words(&dividend), Magnitude::Words(&b))
                            .unwrap();
                    assert_eq!(trimmed(dispatched.data), quotient, "{y}, {q}, {shape}");
                    assert_eq!(rest.data, remainder, "{y}, {q}, {shape}");
                }
            }
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn reciprocal_division_charges_its_work_and_releases_it_on_failure() {
        let mut words = Words(0x9b05_688c_2b3e_6c1f);
        let (a, b) = (words.take(6000), words.take(2500));
        let mut ctx = unlimited_context();
        ctx.options.limits.memory_bytes = Some(1 << 30);
        let (quotient, remainder) =
            divide(&mut ctx, Magnitude::Words(&a), Magnitude::Words(&b)).unwrap();
        let (steps, peak) = (ctx.stats().steps, ctx.stats().peak_memory_bytes);
        let (expected, rest) = long_divide(&mut unlimited_context(), &a, &b).unwrap();
        assert_eq!(trimmed(quotient.data), trimmed(expected.data));
        assert_eq!(remainder.data, rest.data);
        for kind in [ErrorKind::Steps, ErrorKind::Memory, ErrorKind::Cancelled] {
            let mut ctx = CallContext::new(CallOptions::default());
            match kind {
                ErrorKind::Steps => ctx.options.limits.steps = Some(steps / 4),
                ErrorKind::Memory => ctx.options.limits.memory_bytes = Some(peak / 4),
                _ => ctx.cancellation().cancel(),
            }
            let error = divide(&mut ctx, Magnitude::Words(&a), Magnitude::Words(&b)).unwrap_err();
            assert_eq!(error.kind, kind);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.checkpoint().unwrap_err(), error);
        }
    }

    #[test]
    fn digit_conversions_round_trip_in_every_radix() {
        let mut ctx = CallContext::new(CallOptions {
            limits: crate::Limits {
                steps: None,
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        let mut words = Words(0x2545_f491_4f6c_dd1d);
        for radix in 2..=36 {
            // Long strings in a few radixes reach the transformed powers.
            let lengths: &[usize] = if matches!(radix, 3 | 10 | 36) {
                &[3, 33, 70, 150, 700, 2100]
            } else {
                &[3, 33, 70, 150]
            };
            for &length in lengths {
                let digits = (0..length * 12)
                    .map(|i| {
                        let digit = if i == 0 {
                            1 + words.next() % (radix - 1)
                        } else {
                            words.next() % radix
                        };
                        char::from_digit(digit, radix).unwrap() as u8
                    })
                    .collect::<Vec<_>>();
                let value = parse(&mut ctx, &digits, radix).unwrap();
                let text = format(&mut ctx, &value, radix).unwrap();
                assert_eq!(text.data, digits, "radix {radix}");
                // The reference path: one digit at a time.
                let mut expected = Vec::<u32>::new();
                for &byte in &digits {
                    let mut carry = (byte as char).to_digit(radix).unwrap() as u64;
                    for word in &mut expected {
                        carry += *word as u64 * radix as u64;
                        *word = crate::numeric::low_u32(carry);
                        carry >>= 32;
                    }
                    if carry != 0 {
                        expected.push(crate::numeric::low_u32(carry));
                    }
                }
                let (_, magnitude) = parts(&value).unwrap();
                let actual = (0..magnitude.len())
                    .map(|i| magnitude.word(i))
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "radix {radix}");
                let negative = negate(&mut ctx, &value, false).unwrap();
                let text = format(&mut ctx, &negative, radix).unwrap();
                assert_eq!(text.data[0], b'-');
                assert_eq!(&text.data[1..], digits);
            }
        }
        // Zero chunks inside and at the ends convert without losing padding.
        for text in [
            "1".to_owned() + &"0".repeat(5000),
            "9".repeat(3000) + &"0".repeat(3000) + "7",
        ] {
            let value = parse(&mut ctx, text.as_bytes(), 10).unwrap();
            assert_eq!(format(&mut ctx, &value, 10).unwrap().data, text.as_bytes());
        }
    }

    #[test]
    fn powers_of_two_raise_to_a_single_bit() {
        let mut ctx = CallContext::new(CallOptions::default());
        for (base, exponent) in [
            (2, 64),
            (-2, 65),
            (-2, 64),
            (8, 100),
            (1 << 40, 3),
            (i64::MIN, 3),
        ] {
            let fast = binary(&mut ctx, "**", &Value::int(base), &Value::int(exponent)).unwrap();
            let mut slow = Value::int(1);
            for _ in 0..exponent {
                slow = binary(&mut ctx, "*", &slow, &Value::int(base)).unwrap();
            }
            assert_eq!(
                compare(&mut ctx, &fast, &slow).unwrap(),
                Ordering::Equal,
                "{base}**{exponent}"
            );
        }
    }

    /// The quadratic conversion: one short division per chunk of digits.
    fn reference_digits(words: &[u32], radix: u32) -> Vec<u8> {
        let (mut power, mut width) = (radix, 1);
        while let Some(next) = power.checked_mul(radix) {
            power = next;
            width += 1;
        }
        let mut words = trimmed(words.to_vec());
        let mut digits = Vec::new();
        while !words.is_empty() {
            let mut remainder = 0u64;
            for word in words.iter_mut().rev() {
                let value = remainder << 32 | *word as u64;
                *word = crate::numeric::low_u32(value / power as u64);
                remainder = value % power as u64;
            }
            words = trimmed(words);
            for _ in 0..width {
                digits.push(
                    char::from_digit(crate::numeric::low_u32(remainder) % radix, radix).unwrap()
                        as u8,
                );
                remainder /= radix as u64;
                if words.is_empty() && remainder == 0 {
                    break;
                }
            }
        }
        if digits.is_empty() {
            digits.push(b'0');
        }
        digits.reverse();
        digits
    }

    fn big(words: Vec<u32>) -> Value {
        let mut ctx = unlimited_context();
        finish(&mut ctx, false, Buffer::untracked(words)).unwrap()
    }

    fn words_of(value: &Value) -> Vec<u32> {
        parts(value).unwrap().1.slice(&mut [0; 2]).to_vec()
    }

    #[test]
    fn divided_conversions_agree_with_short_division_in_every_radix() {
        let mut ctx = unlimited_context();
        let mut words = Words(0x0bad_5eed_c0ff_ee00);
        // Word lengths around the direct cutoff, leaf multiples of 13, 19,
        // 20 and 23 words, and powers of two.
        let lengths = [
            33, 34, 38, 39, 40, 46, 47, 60, 64, 65, 76, 77, 92, 93, 128, 129, 184, 185, 304, 305,
            368, 369, 511, 512, 513, 736, 737,
        ];
        for radix in (3..=36).filter(|radix: &u32| !radix.is_power_of_two()) {
            let lengths: &[usize] = if radix == 10 {
                &lengths
            } else {
                &lengths[..lengths.len() - 8]
            };
            for &length in lengths {
                let mut shapes = vec![words.take(length), vec![u32::MAX; length], {
                    let mut single = vec![0; length];
                    single[length - 1] = 1;
                    single
                }];
                // Powers of the radix and their neighbours carry through
                // every limb.
                let digits = (length * 32) as f64 / (radix as f64).log2();
                let power = [
                    b"1".as_slice(),
                    &vec![b'0'; to_usize(float_to_u64(digits)) - 1],
                ]
                .concat();
                let power = parse(&mut ctx, &power, radix).unwrap();
                for delta in [-1, 0, 1] {
                    let value = binary(&mut ctx, "+", &power, &Value::int(delta)).unwrap();
                    shapes.push(words_of(&value));
                }
                for shape in shapes {
                    let expected = reference_digits(&shape, radix);
                    let value = big(shape);
                    let text = format(&mut ctx, &value, radix).unwrap();
                    assert_eq!(text.data, expected, "radix {radix}, {length} words");
                    let negative = negate(&mut ctx, &value, false).unwrap();
                    let text = format(&mut ctx, &negative, radix).unwrap();
                    assert_eq!(text.data[0], b'-');
                    assert_eq!(&text.data[1..], expected, "radix {radix}, {length} words");
                }
            }
        }
    }

    #[test]
    fn divided_conversions_charge_their_work_and_release_it_on_failure() {
        let mut words = Words(0x1357_9bdf_2468_ace0);
        let value = big(words.take(4096));
        let expected = reference_digits(&words_of(&value), 10);
        let mut ctx = unlimited_context();
        ctx.options.limits.memory_bytes = Some(1 << 30);
        let text = format(&mut ctx, &value, 10).unwrap();
        assert_eq!(text.data, expected);
        let (steps, peak) = (ctx.stats().steps, ctx.stats().peak_memory_bytes);
        drop(text);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        // Scratch stays within a small multiple of the digits.
        assert!(peak < 8 * expected.len(), "{peak} bytes");
        for kind in [ErrorKind::Steps, ErrorKind::Memory, ErrorKind::Cancelled] {
            let mut ctx = CallContext::new(CallOptions::default());
            match kind {
                ErrorKind::Steps => ctx.options.limits.steps = Some(steps / 2),
                ErrorKind::Memory => ctx.options.limits.memory_bytes = Some(peak / 2),
                _ => ctx.cancellation().cancel(),
            }
            let error = format(&mut ctx, &value, 10).unwrap_err();
            assert_eq!(error.kind, kind);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.checkpoint().unwrap_err(), error);
        }
    }

    #[test]
    fn long_conversions_stay_subquadratic_and_observe_limits() {
        let cost = |digits: usize| {
            let mut ctx = CallContext::new(CallOptions::default());
            ctx.options.limits.steps = None;
            let text = "7".repeat(digits);
            parse(&mut ctx, text.as_bytes(), 10).unwrap();
            ctx.stats().steps
        };
        let (small, large) = (cost(20_000), cost(40_000));
        // Quadrupling would be the schoolbook conversion; Karatsuba gives about three.
        assert!(large < small * 7 / 2, "{small} then {large}");
        // A 20,000-digit literal parses within the default quota.
        assert!(small < 250_000);
        let text = "7".repeat(20_000);
        for kind in [ErrorKind::Steps, ErrorKind::Memory, ErrorKind::Cancelled] {
            let mut ctx = CallContext::new(CallOptions::default());
            match kind {
                ErrorKind::Steps => ctx.options.limits.steps = Some(50_000),
                ErrorKind::Memory => ctx.options.limits.memory_bytes = Some(16_384),
                _ => ctx.cancellation().cancel(),
            }
            let error = parse(&mut ctx, text.as_bytes(), 10).unwrap_err();
            assert_eq!(error.kind, kind);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.checkpoint().unwrap_err(), error);
        }
        let mut ctx = CallContext::new(CallOptions::default());
        let value = parse(&mut ctx, text.as_bytes(), 10).unwrap();
        let retained = ctx.stats().retained_memory_bytes;
        ctx.options.limits.memory_bytes = Some(retained + 30_000);
        assert_eq!(
            format(&mut ctx, &value, 10).unwrap_err().kind,
            ErrorKind::Memory
        );
        assert_eq!(ctx.stats().retained_memory_bytes, retained);
    }

    #[test]
    fn compact_parsing_uses_no_tracked_heap_storage() {
        let mut ctx = CallContext::new(CallOptions::default());
        for text in [
            "0",
            "-0",
            "1234",
            "-9223372036854775808",
            "9223372036854775807",
        ] {
            let value = parse(&mut ctx, text.as_bytes(), 10).unwrap();
            assert!(value.as_int().is_some());
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
        }
    }
}
