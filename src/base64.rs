//! Base64 conversions on byte strings, with one metered output buffer.

use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::{BYTES_PER_STEP, Buffer, CHUNK},
    checked::{self, Checked},
    numeric, ops,
    value::{Bytes, Kind},
};
use base64::{
    DecodeError, DecodeSliceError, Engine, encoded_len,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use std::num::NonZeroUsize;

// Each full block maps whole triples to whole quartets.
const RAW_CHUNK: usize = CHUNK / 4 * 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Decode,
    Encode,
    UrlsafeDecode,
    UrlsafeEncode,
}

impl Method {
    pub(crate) const ALL: [Self; 4] = [
        Self::Decode,
        Self::Encode,
        Self::UrlsafeDecode,
        Self::UrlsafeEncode,
    ];

    /// Returns the qualified name used by the builtin catalog and errors.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Decode => "Base64.decode",
            Self::Encode => "Base64.encode",
            Self::UrlsafeDecode => "Base64.urlsafe_decode",
            Self::UrlsafeEncode => "Base64.urlsafe_encode",
        }
    }

    /// Checks the arguments and converts a string with the selected codec.
    pub(crate) fn call(
        self,
        ctx: &mut CallContext,
        args: &[Value],
        keywords: &[(Value, Value)],
        block: bool,
    ) -> Result<Value> {
        if block {
            return Err(Error::argument(format!(
                "{} does not accept blocks",
                self.name()
            )));
        }
        let width = match keywords {
            [] => None,
            [(key, value)] if self == Self::Encode && key.as_bytes() == Some(b"line_width") => {
                line_width(value)?
            }
            _ => {
                return Err(Error::argument(format!(
                    "{}: unexpected keyword argument",
                    self.name()
                )));
            }
        };
        ops::arity(args, 1)?;
        let Kind::Bytes(bytes) = &args.at(0)?.0 else {
            return Err(Error::new(
                ErrorKind::Type,
                format!("{} expects a string", self.name()),
            ));
        };
        self.convert(ctx, bytes.data(), width)
    }

    fn convert(
        self,
        ctx: &mut CallContext,
        input: &[u8],
        width: Option<NonZeroUsize>,
    ) -> Result<Value> {
        let (input_chunk, output_chunk, length) = match self {
            Self::Encode | Self::UrlsafeEncode => {
                let Some(length) = encoded_len(input.len(), self == Self::Encode) else {
                    return ctx.fail(ErrorKind::Memory, "Base64 output size overflow");
                };
                (RAW_CHUNK, CHUNK, length)
            }
            Self::Decode | Self::UrlsafeDecode => (CHUNK, RAW_CHUNK, decoded_len(input)),
        };
        let capacity = wrapped_len(ctx, length, width)?;
        ctx.check_memory(Bytes::buffered_bytes(capacity))?;
        let mut output = Buffer::with_capacity(ctx, capacity)?;
        let mut prepaid = 0;
        for (index, chunk) in input.chunks(input_chunk).enumerate() {
            let offset = index * input_chunk;
            let last = offset + chunk.len() == input.len();
            let plain_start = index * output_chunk;
            let plain_end = length.min(plain_start + output_chunk);
            let start = output.data.len();
            let end = wrapped_len(ctx, plain_end, width)?;
            // CRLF can leave part of the last charged step for the next block.
            let work = (chunk.len() + (end - start)).saturating_sub(prepaid);
            ctx.work_bytes(work)?;
            prepaid = work.next_multiple_of(BYTES_PER_STEP) - work;
            output.data.resize(end, 0);
            let dest = output.data.span_mut(start, end)?;
            let written = match self {
                Self::Encode | Self::UrlsafeEncode => {
                    let engine = if self == Self::Encode {
                        &STANDARD
                    } else {
                        &URL_SAFE_NO_PAD
                    };
                    engine
                        .encode_slice(chunk, dest)
                        .map_err(checked::internal)?
                }
                Self::Decode | Self::UrlsafeDecode => self.decode(chunk, dest, offset, last)?,
            };
            if written != plain_end - plain_start {
                return Err(checked::internal("unexpected Base64 output length"));
            }
            if let Some(width) = width {
                wrap_lines(dest, written, plain_end, width)?;
            }
        }
        Value::from_bytes(ctx, output)
    }

    fn decode(self, chunk: &[u8], dest: &mut [u8], offset: usize, last: bool) -> Result<usize> {
        let invalid = |position: usize| {
            Error::argument(format!(
                "{}: invalid base64 at byte {}",
                self.name(),
                offset + position
            ))
        };
        // A lone final symbol is always invalid. Decode the complete quads
        // first so an earlier error takes precedence over that last byte.
        let lone = chunk.len() % 4 == 1;
        let body = chunk.span(0, chunk.len() - usize::from(lone))?;
        let padded = last && !lone && (self == Self::Decode || chunk.ends_with(b"="));
        let engine = match (self == Self::Decode, padded) {
            (true, true) => &STANDARD,
            (true, false) => &STANDARD_NO_PAD,
            (false, true) => &URL_SAFE,
            (false, false) => &URL_SAFE_NO_PAD,
        };
        let written = engine.decode_slice(body, dest).map_err(|error| {
            let DecodeSliceError::DecodeError(error) = error else {
                return checked::internal(error);
            };
            match error {
                DecodeError::InvalidByte(i, _)
                | DecodeError::InvalidLastSymbol { offset: i, .. }
                | DecodeError::InvalidLength(i) => invalid(i),
                DecodeError::InvalidPadding => invalid(body.len() - padding(body)),
            }
        })?;
        if lone {
            return Err(invalid(body.len()));
        }
        Ok(written)
    }
}

fn line_width(value: &Value) -> Result<Option<NonZeroUsize>> {
    match &value.0 {
        Kind::Nil => Ok(None),
        Kind::Int(n) if *n > 0 => Ok(NonZeroUsize::new(numeric::to_usize(*n))),
        Kind::Big(n) if !n.negative => Ok(None),
        Kind::Int(_) | Kind::Big(_) => {
            Err(Error::argument("Base64.encode line_width must be positive"))
        }
        _ => Err(Error::new(
            ErrorKind::Type,
            "Base64.encode line_width must be an integer or nil",
        )),
    }
}

fn wrapped_len(ctx: &mut CallContext, len: usize, width: Option<NonZeroUsize>) -> Result<usize> {
    let Some(width) = width else { return Ok(len) };
    // A break belongs to the first character of the next line.
    let breaks = len.saturating_sub(1) / width;
    match breaks
        .checked_mul(2)
        .and_then(|extra| len.checked_add(extra))
    {
        Some(total) => Ok(total),
        None => ctx.fail(ErrorKind::Memory, "Base64 output size overflow"),
    }
}

fn wrap_lines(
    dest: &mut [u8],
    mut written: usize,
    plain_end: usize,
    width: NonZeroUsize,
) -> Result<()> {
    // Expand this block backwards in place. The last line can be partial,
    // and its length depends on all preceding blocks.
    let mut gap = dest.len() - written;
    let mut count = (plain_end - 1) % width + 1;
    while gap > 0 {
        let start = written
            .checked_sub(count)
            .ok_or(checked::violation("invalid Base64 line length"))?;
        dest.copy_within(start..written, start + gap);
        gap -= 2;
        *dest.at_mut(start + gap)? = b'\r';
        *dest.at_mut(start + gap + 1)? = b'\n';
        written = start;
        count = width.get();
    }
    Ok(())
}

fn padding(input: &[u8]) -> usize {
    if input.ends_with(b"==") {
        2
    } else {
        usize::from(input.ends_with(b"="))
    }
}

fn decoded_len(input: &[u8]) -> usize {
    let len = input.len();
    // Only a complete final quartet can have padding. The decoder checks
    // its spelling and the trailing bits in the same pass as the payload.
    if len.is_multiple_of(4) {
        len / 4 * 3 - padding(input)
    } else {
        len - len.div_ceil(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_for_both_sides_of_each_conversion_and_only_one_result() {
        for (encode, decode) in [
            (Method::Encode, Method::Decode),
            (Method::UrlsafeEncode, Method::UrlsafeDecode),
        ] {
            for n in [
                0,
                1,
                14,
                22,
                23,
                RAW_CHUNK - 1,
                RAW_CHUNK,
                RAW_CHUNK + 1,
                2 * RAW_CHUNK + 2,
            ] {
                let bytes = vec![0xff; n];
                let mut ctx = CallContext::new(Default::default());
                let encoded = encode.convert(&mut ctx, &bytes, None).unwrap();
                let text = encoded.as_bytes().unwrap();
                let steps = (n + text.len()).div_ceil(BYTES_PER_STEP) as u64;
                assert_eq!(ctx.stats().steps, steps);
                assert_eq!(
                    ctx.stats().peak_memory_bytes,
                    Bytes::buffered_bytes(text.len())
                );
                assert_eq!(
                    ctx.stats().retained_memory_bytes,
                    Bytes::storage_bytes(text.len())
                );

                let mut reader = CallContext::new(Default::default());
                let decoded = decode.convert(&mut reader, text, None).unwrap();
                assert_eq!(decoded.as_bytes().unwrap(), bytes);
                assert_eq!(reader.stats().steps, steps);
                assert_eq!(reader.stats().peak_memory_bytes, Bytes::buffered_bytes(n));
                assert_eq!(
                    reader.stats().retained_memory_bytes,
                    Bytes::storage_bytes(n)
                );
                drop((encoded, decoded));
                assert_eq!(ctx.stats().retained_memory_bytes, 0);
                assert_eq!(reader.stats().retained_memory_bytes, 0);
            }
        }
    }

    #[test]
    fn wrapping_across_blocks_charges_the_exact_result_once() {
        let input: Vec<u8> = (0..=255).cycle().take(2 * RAW_CHUNK + 1).collect();
        let mut plain = vec![0; 2 * CHUNK + 4];
        STANDARD.encode_slice(&input, &mut plain).unwrap();
        for width in [1, 3, 76, CHUNK - 1, CHUNK, CHUNK + 1, plain.len()] {
            let expected = plain
                .chunks(width)
                .collect::<Vec<_>>()
                .join(b"\r\n".as_slice());
            let steps = (input.len() + expected.len()).div_ceil(BYTES_PER_STEP) as u64;
            let peak = Bytes::buffered_bytes(expected.len());
            let mut ctx = CallContext::new(Default::default());
            ctx.options.limits.memory_bytes = Some(peak);
            ctx.options.limits.steps = Some(steps);
            let result = Method::Encode
                .convert(&mut ctx, &input, NonZeroUsize::new(width))
                .unwrap();
            assert_eq!(result.as_bytes().unwrap(), expected, "width {width}");
            assert_eq!(ctx.stats().steps, steps);
            assert_eq!(ctx.stats().peak_memory_bytes, peak);
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                Bytes::storage_bytes(expected.len())
            );
            drop(result);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn line_break_size_overflow_fails_before_allocation() {
        for length in [usize::MAX / 2 + 1, usize::MAX] {
            let mut ctx = CallContext::new(Default::default());
            let error = wrapped_len(&mut ctx, length, NonZeroUsize::new(1)).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Memory);
            assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);
        }
    }

    #[test]
    fn checks_memory_before_work_and_releases_storage_on_step_exhaustion() {
        for (method, input, width, length) in [
            (Method::Encode, vec![0; RAW_CHUNK + 1], None, CHUNK + 4),
            (
                Method::Encode,
                vec![0; RAW_CHUNK + 57],
                NonZeroUsize::new(76),
                CHUNK + 76 + 2 * CHUNK.div_ceil(76),
            ),
            (Method::Decode, vec![b'A'; CHUNK + 4], None, RAW_CHUNK + 3),
        ] {
            let mut ctx = CallContext::new(Default::default());
            ctx.options.limits.memory_bytes = Some(Bytes::buffered_bytes(length) - 1);
            assert_eq!(
                method.convert(&mut ctx, &input, width).unwrap_err().kind,
                ErrorKind::Memory
            );
            assert_eq!(ctx.stats().steps, 0);
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
            assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);

            let mut ctx = CallContext::new(Default::default());
            ctx.options.limits.memory_bytes = Some(Bytes::buffered_bytes(length));
            ctx.options.limits.steps =
                Some((input.len() + length).div_ceil(BYTES_PER_STEP) as u64 - 1);
            assert_eq!(
                method.convert(&mut ctx, &input, width).unwrap_err().kind,
                ErrorKind::Steps
            );
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Steps);
        }
    }

    #[test]
    fn decode_stops_and_releases_the_result_at_the_first_bad_chunk() {
        for method in [Method::Decode, Method::UrlsafeDecode] {
            for position in [0, CHUNK - 2, CHUNK - 1, CHUNK, CHUNK + 5] {
                let mut text = vec![b'A'; 3 * CHUNK];
                text[position] = b'=';
                let mut ctx = CallContext::new(Default::default());
                let error = method.convert(&mut ctx, &text, None).unwrap_err();
                assert_eq!(error.kind, ErrorKind::Argument);
                assert!(error.message.ends_with(&format!("at byte {position}")));
                let chunks = position / CHUNK + 1;
                assert_eq!(
                    ctx.stats().steps,
                    (chunks * (CHUNK + RAW_CHUNK) / BYTES_PER_STEP) as u64
                );
                assert_eq!(ctx.stats().retained_memory_bytes, 0);
                ctx.charge(1).unwrap();
            }
        }
    }

    #[test]
    fn decode_reports_bad_last_symbol_position_across_chunks() {
        for (method, engine, suffix, offset_in_suffix) in [
            (Method::Decode, &STANDARD, b"AB==".as_slice(), 1),
            (Method::Decode, &STANDARD, b"ABC=", 2),
            (Method::UrlsafeDecode, &URL_SAFE, b"AB==", 1),
            (Method::UrlsafeDecode, &URL_SAFE, b"ABC=", 2),
            (Method::UrlsafeDecode, &URL_SAFE_NO_PAD, b"AB", 1),
            (Method::UrlsafeDecode, &URL_SAFE_NO_PAD, b"ABC", 2),
        ] {
            let mut scratch = [0; 3];
            assert!(matches!(
                engine.decode_slice(suffix, &mut scratch),
                Err(DecodeSliceError::DecodeError(
                    DecodeError::InvalidLastSymbol { offset, .. }
                )) if offset == offset_in_suffix
            ));
            for prefix_len in [0, CHUNK] {
                let mut text = vec![b'A'; prefix_len];
                text.extend_from_slice(suffix);
                let mut ctx = CallContext::new(Default::default());
                let error = method.convert(&mut ctx, &text, None).unwrap_err();
                assert_eq!(error.kind, ErrorKind::Argument);
                assert_eq!(
                    error.message,
                    format!(
                        "{}: invalid base64 at byte {}",
                        method.name(),
                        prefix_len + offset_in_suffix
                    )
                );
                assert_eq!(ctx.stats().retained_memory_bytes, 0);
            }
        }
    }
}
