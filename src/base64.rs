//! Base64 conversions on byte strings, with one metered output buffer.

use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::{Buffer, CHUNK},
    checked::{self, Checked},
    value::Bytes,
};
use base64::{
    DecodeError, DecodeSliceError, Engine, encoded_len,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};

// Each full block maps whole triples to whole quartets. Its combined byte
// count is a multiple of BYTES_PER_STEP, so only the final charge rounds up.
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

    /// Reserves the entire result before converting interruptible blocks.
    pub(crate) fn call(self, ctx: &mut CallContext, input: &[u8]) -> Result<Value> {
        let (input_chunk, output_chunk, length) = match self {
            Self::Encode | Self::UrlsafeEncode => {
                let Some(length) = encoded_len(input.len(), self == Self::Encode) else {
                    return ctx.fail(ErrorKind::Memory, "Base64 output size overflow");
                };
                (RAW_CHUNK, CHUNK, length)
            }
            Self::Decode | Self::UrlsafeDecode => (CHUNK, RAW_CHUNK, decoded_len(input)),
        };
        ctx.check_memory(Bytes::buffered_bytes(length))?;
        let mut output = Buffer::with_capacity(ctx, length)?;
        for (index, chunk) in input.chunks(input_chunk).enumerate() {
            let start = output.data.len();
            let end = length.min(start + output_chunk);
            ctx.work_bytes(chunk.len() + (end - start))?;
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
                Self::Decode | Self::UrlsafeDecode => {
                    let offset = index * input_chunk;
                    self.decode(chunk, dest, offset, offset + chunk.len() == input.len())?
                }
            };
            if written != dest.len() {
                return Err(checked::internal("unexpected Base64 output length"));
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
                | DecodeError::InvalidLastSymbol(i, _)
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
    use crate::budget::BYTES_PER_STEP;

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
                let encoded = encode.call(&mut ctx, &bytes).unwrap();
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
                let decoded = decode.call(&mut reader, text).unwrap();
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
    fn checks_memory_before_work_and_releases_storage_on_step_exhaustion() {
        for (method, input, length) in [
            (Method::Encode, vec![0; RAW_CHUNK + 1], CHUNK + 4),
            (Method::Decode, vec![b'A'; CHUNK + 4], RAW_CHUNK + 3),
        ] {
            let mut ctx = CallContext::new(Default::default());
            ctx.options.limits.memory_bytes = Some(Bytes::buffered_bytes(length) - 1);
            assert_eq!(
                method.call(&mut ctx, &input).unwrap_err().kind,
                ErrorKind::Memory
            );
            assert_eq!(ctx.stats().steps, 0);
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
            assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);

            let mut ctx = CallContext::new(Default::default());
            ctx.options.limits.memory_bytes = Some(Bytes::buffered_bytes(length));
            ctx.options.limits.steps = Some(((CHUNK + RAW_CHUNK) / BYTES_PER_STEP) as u64);
            assert_eq!(
                method.call(&mut ctx, &input).unwrap_err().kind,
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
                let error = method.call(&mut ctx, &text).unwrap_err();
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
}
