use super::MAX_TEXT;
use crate::{
    CallContext, ErrorKind, Result, Value, budget::Buffer, bytes, checked::Checked, value::Bytes,
};

/// Growth can temporarily charge both the old buffer and its replacement.
/// Keep exact sizing for calls without room for two full outputs.
pub(super) fn can_grow(ctx: &CallContext) -> bool {
    !ctx.accounting()
        || ctx
            .options
            .limits
            .memory_bytes
            .is_none_or(|limit| limit.saturating_sub(ctx.memory_used()) >= 2 * MAX_TEXT)
}

pub(super) struct Output<'a> {
    method: &'static str,
    limit: ErrorKind,
    original: &'a [u8],
    initial: usize,
    length: usize,
    unchanged: bool,
    buffer: Option<Buffer<u8>>,
}

/// Streams non-overlapping replacements. Measure first under a tight quota or
/// when one template expansion could exceed the output guard by itself.
pub(super) fn replace(
    ctx: &mut CallContext,
    subject: &Value,
    method: &'static str,
    limit: ErrorKind,
    template_len: usize,
    literal_len: Option<usize>,
    mut pass: impl FnMut(&mut CallContext, &mut Output<'_>) -> Result<bool>,
) -> Result<Value> {
    let original = subject.require_bytes()?;
    let fixed = literal_len == Some(template_len);
    if fixed && original.len() > MAX_TEXT {
        return ctx.guard(
            limit,
            &format!("{method} output exceeds limit {MAX_TEXT} bytes"),
        );
    }
    let expansion = literal_len.is_none() && original.len().saturating_mul(template_len) > MAX_TEXT;
    let mut out = Output {
        method,
        limit,
        original,
        initial: if fixed { original.len() } else { 0 },
        length: 0,
        unchanged: true,
        buffer: (fixed || (can_grow(ctx) && !expansion)).then(Buffer::empty),
    };
    if !pass(ctx, &mut out)? || (out.unchanged && out.length == original.len()) {
        return Ok(subject.clone());
    }
    if out.unchanged {
        return ctx.bytes(original.span(0, out.length)?);
    }
    if out.buffer.is_none() {
        out.buffer = Some(Buffer::with_capacity(ctx, out.length)?);
        out.length = 0;
        pass(ctx, &mut out)?;
    }
    let buffer = out
        .buffer
        .ok_or(crate::checked::violation("replacement must have storage"))?;
    if buffer.data.len() < buffer.data.capacity() {
        ctx.mark_grown_string();
    }
    Value::from_bytes(ctx, buffer)
}

impl Output<'_> {
    /// Checks the fixed guard before writing and borrows the unchanged prefix
    /// until a replacement differs, so identity substitutions need no copy.
    pub fn push(&mut self, ctx: &mut CallContext, piece: &[u8]) -> Result<()> {
        if piece.len() > MAX_TEXT - self.length {
            return ctx.guard(
                self.limit,
                &format!("{} output exceeds limit {MAX_TEXT} bytes", self.method),
            );
        }
        let start = self.length;
        self.length += piece.len();
        if self.unchanged {
            if self.length <= self.original.len()
                && bytes::bytes_equal(ctx, self.original.span(start, self.length)?, piece)?
            {
                return Ok(());
            }
            self.unchanged = false;
            if let Some(buffer) = &mut self.buffer {
                buffer.ensure(ctx, self.initial.max(self.length))?;
                buffer.extend(ctx, self.original.span(0, start)?)?;
            }
        }
        let Some(buffer) = &mut self.buffer else {
            ctx.work_bytes(piece.len())?;
            return ctx.check_memory(Bytes::buffered_bytes(self.length));
        };
        if self.length > buffer.data.capacity() {
            let capacity = self.length.max(2 * buffer.data.capacity()).min(MAX_TEXT);
            buffer.ensure(ctx, capacity)?;
        }
        buffer.extend(ctx, piece)
    }
}
