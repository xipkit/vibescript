//! Byte helpers shared across the builtins.

use crate::{
    CallContext, Result,
    budget::{Buffer, CHUNK},
    checked::{Access, Checked, violation},
};
use std::fmt::{self, Write};

/// Appends `len` bytes of a repeating pattern to a preallocated buffer.
/// The last repetition may end partway through the pattern.
pub(crate) fn repeat_into(
    ctx: &mut CallContext,
    out: &mut Buffer<u8>,
    pattern: &[u8],
    len: usize,
) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    let base = out.data.len();
    if pattern.is_empty() || len > out.data.capacity() - base {
        return Err(violation("repetition requires a pattern and reserved space").into());
    }
    let mut filled = len.min(pattern.len());
    out.extend(ctx, pattern.span(0, filled)?)?;
    while filled < len {
        ctx.charge(1)?;
        let count = filled.min(len - filled);
        for start in (0..count).step_by(CHUNK) {
            let end = count.min(start + CHUNK);
            ctx.work_bytes(end - start)?;
            out.data.extend_from_within(base + start..base + end);
        }
        filled += count;
    }
    Ok(())
}

pub(crate) fn bytes_equal(ctx: &mut CallContext, a: &[u8], b: &[u8]) -> Result<bool> {
    if a.len() != b.len() {
        return Ok(false);
    }
    if std::ptr::eq(a.as_ptr(), b.as_ptr()) {
        if !a.is_empty() {
            ctx.work_bytes(a.len())?;
        }
        return Ok(true);
    }
    for (a, b) in a.chunks(CHUNK).zip(b.chunks(CHUNK)) {
        ctx.work_bytes(a.len())?;
        if a != b {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) struct Number {
    buf: [u8; 512],
    len: usize,
}
impl Number {
    pub fn new() -> Self {
        Self {
            buf: [0; 512],
            len: 0,
        }
    }
    /// Appends text, reporting an internal error if the fixed buffer is full.
    pub fn append(&mut self, text: &str) -> Access<()> {
        self.write_str(text)
            .map_err(|_| violation("numeric text exceeds fixed buffer"))
    }

    /// Formats text, reporting an internal error if the fixed buffer is full.
    pub fn format(&mut self, args: fmt::Arguments<'_>) -> Access<()> {
        self.write_fmt(args)
            .map_err(|_| violation("numeric text exceeds fixed buffer"))
    }

    /// Returns the initialized text, reporting an invalid buffer length.
    pub fn bytes(&self) -> Access<&[u8]> {
        self.buf.span(0, self.len)
    }
}
impl Write for Number {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        let slots = self.buf.get_mut(self.len..end).ok_or(fmt::Error)?;
        for (slot, &byte) in slots.iter_mut().zip(s.as_bytes()) {
            *slot = byte;
        }
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_text_rejects_overflow_without_losing_the_prefix() {
        let mut number = Number::new();
        number.append(&"1".repeat(512)).unwrap();
        assert!(number.append("2").is_err());
        assert_eq!(number.bytes().unwrap(), "1".repeat(512).as_bytes());
        number.len = 513;
        assert!(number.bytes().is_err());
    }

    #[test]
    fn identical_slices_preserve_work_charges_and_limits() {
        let mut ctx = CallContext::new(Default::default());
        for len in [0, 1, 15, 64, 65, CHUNK, CHUNK + 1, CHUNK * 2 + 17] {
            let data = vec![b'k'; len];
            let copy = data.clone();
            let before_alias = ctx.stats().steps;
            assert!(bytes_equal(&mut ctx, &data, &data).unwrap());
            let alias_steps = ctx.stats().steps - before_alias;
            let before_copy = ctx.stats().steps;
            assert!(bytes_equal(&mut ctx, &data, &copy).unwrap());
            let copy_steps = ctx.stats().steps - before_copy;
            assert_eq!(alias_steps, copy_steps, "len={len}");
            assert_eq!(alias_steps, (len as u64).div_ceil(64), "len={len}");
        }

        let large = vec![b'x'; CHUNK * 4];
        let mut limited = CallContext::new(Default::default());
        limited.options.limits.steps = Some(10);
        assert_eq!(
            bytes_equal(&mut limited, &large, &large).unwrap_err().kind,
            crate::ErrorKind::Steps
        );

        let mut cancelled = CallContext::new(Default::default());
        cancelled.cancellation().cancel();
        assert_eq!(
            bytes_equal(&mut cancelled, &large, &large)
                .unwrap_err()
                .kind,
            crate::ErrorKind::Cancelled
        );
    }
}
