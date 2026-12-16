//! Content hashes for collisions between incomplete samples.

use super::{Payload, hash_leaf};
use crate::{
    CallContext, ErrorKind, Result, Value,
    budget::{Buffer, CHUNK, MAX_VALUE_DEPTH},
    checked::Checked,
    pairs::Pairs,
    value::Kind,
};
use std::{collections::hash_map::DefaultHasher, hash::Hasher, mem::size_of_val, sync::Arc};

struct Full;

impl Payload for Full {
    fn hash_bytes(
        &mut self,
        ctx: &mut CallContext,
        hasher: &mut DefaultHasher,
        bytes: &[u8],
    ) -> Result<()> {
        hasher.write_usize(bytes.len());
        for chunk in bytes.chunks(CHUNK) {
            ctx.work_bytes(chunk.len())?;
            hasher.write(chunk);
        }
        Ok(())
    }

    fn hash_words(
        &mut self,
        ctx: &mut CallContext,
        hasher: &mut DefaultHasher,
        words: &[u32],
    ) -> Result<()> {
        for chunk in words.chunks(CHUNK / size_of::<u32>()) {
            ctx.work_bytes(size_of_val(chunk))?;
            for &word in chunk {
                hasher.write_u32(word);
            }
        }
        Ok(())
    }
}

enum Children<'a> {
    Array(&'a [Value]),
    Hash {
        entries: &'a [(Value, Value)],
        sum: u64,
    },
}

struct Frame<'a> {
    children: Children<'a>,
    hasher: DefaultHasher,
    shared: Option<usize>,
}

impl<'a> Frame<'a> {
    fn start(value: &'a Value) -> Option<Self> {
        let mut hasher = DefaultHasher::new();
        let (children, shared) = match &value.0 {
            Kind::Array(array) => {
                hasher.write_u8(14);
                hasher.write_usize(array.buffer.data.len());
                (
                    Children::Array(array.buffer.data.as_slice()),
                    shared_address(array),
                )
            }
            Kind::Hash(hash) => {
                hasher.write_u8(15);
                hasher.write_u8(u8::from(hash.object));
                hasher.write_usize(hash.buffer.data.len());
                (
                    Children::Hash {
                        entries: &hash.buffer.data,
                        sum: 0,
                    },
                    shared_address(hash),
                )
            }
            _ => return None,
        };
        Some(Self {
            children,
            hasher,
            shared,
        })
    }

    fn child(&self) -> Option<&'a Value> {
        match self.children {
            Children::Array(values) => values.first(),
            Children::Hash { entries, .. } => entries.first().map(|(_, value)| value),
        }
    }

    fn accept(&mut self, ctx: &mut CallContext, digest: u64) -> Result<()> {
        match &mut self.children {
            Children::Array(values) => {
                self.hasher.write_u64(digest);
                *values = values.tail(1)?;
            }
            Children::Hash { entries, sum } => {
                let mut entry = DefaultHasher::new();
                Full.hash_bytes(ctx, &mut entry, entries.at(0)?.0.require_bytes()?)?;
                entry.write_u64(digest);
                *sum = sum.wrapping_add(entry.finish());
                *entries = entries.tail(1)?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> u64 {
        if let Children::Hash { sum, .. } = self.children {
            self.hasher.write_u64(sum);
        }
        self.hasher.finish()
    }
}

fn shared_address<T>(value: &Arc<T>) -> Option<usize> {
    (Arc::strong_count(value) > 1).then_some(Arc::as_ptr(value) as usize)
}

/// Hashes each shared container once. The memo belongs to this walk so that
/// every address stays borrowed, even for transient block keys. Only content
/// digests reach the index.
pub(super) fn hash(ctx: &mut CallContext, mut value: &Value) -> Result<u32> {
    // Keep the immediate parent inline. Flat records and arrays need
    // neither a stack allocation nor a memo entry for the root.
    let mut parent = None;
    let mut ancestors = Buffer::empty();
    let mut memo = Pairs::new();
    if value.depth() > MAX_VALUE_DEPTH {
        return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
    }
    loop {
        ctx.charge(1)?;
        let mut digest = if let Some(mut frame) = Frame::start(value) {
            if parent.is_none() {
                frame.shared = None;
            }
            if let Some(cached) = frame.shared.and_then(|id| memo.get(id, id)) {
                cached
            } else if let Some(child) = frame.child() {
                if let Some(previous) = parent.replace(frame) {
                    ancestors.push(ctx, previous)?;
                }
                value = child;
                continue;
            } else {
                frame.finish()
            }
        } else {
            let mut hasher = DefaultHasher::new();
            hash_leaf(ctx, &mut hasher, value, &mut Full)?;
            hasher.finish()
        };
        loop {
            let Some(mut frame) = parent.take() else {
                return Ok(crate::numeric::low_u32(digest));
            };
            frame.accept(ctx, digest)?;
            if let Some(child) = frame.child() {
                parent = Some(frame);
                value = child;
                break;
            }
            parent = ancestors.data.pop();
            let shared = frame.shared;
            digest = frame.finish();
            if let Some(id) = shared {
                memo.insert(ctx, id, id, digest)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::testing::{context, nested, nested_hash, on_small_stack, shared};

    #[test]
    fn deep_containers_use_a_metered_stack() {
        on_small_stack(|| {
            let mut ctx = context(None, None);
            let value = nested(
                MAX_VALUE_DEPTH / 2,
                nested_hash(MAX_VALUE_DEPTH / 2, Value::nil()),
            );
            hash(&mut ctx, &value).unwrap();
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            let deeper = Value::array(vec![value]);
            assert_eq!(
                hash(&mut ctx, &deeper).unwrap_err().kind,
                ErrorKind::Recursion
            );
        });
    }

    #[test]
    fn shared_subtrees_cost_linear_work_and_release_scratch_on_exhaustion() {
        let build = || {
            let mut value = shared(40, Value::int(1));
            for _ in 0..40 {
                value = Value::hash(vec![(b"a".to_vec(), value.clone()), (b"b".to_vec(), value)]);
            }
            value
        };
        let value = build();
        let mut ctx = context(None, None);
        let digest = hash(&mut ctx, &value).unwrap();
        let stats = ctx.stats();
        assert!(stats.steps < 2000);
        assert_eq!(stats.retained_memory_bytes, 0);
        let mut exact = context(Some(stats.steps), Some(stats.peak_memory_bytes));
        assert_eq!(hash(&mut exact, &build()).unwrap(), digest);
        assert_eq!(exact.stats().steps, stats.steps);
        for (mut limited, kind) in [
            (context(Some(stats.steps - 1), None), ErrorKind::Steps),
            (
                context(None, Some(stats.peak_memory_bytes - 1)),
                ErrorKind::Memory,
            ),
        ] {
            assert_eq!(hash(&mut limited, &value).unwrap_err().kind, kind);
            assert_eq!(limited.stats().retained_memory_bytes, 0);
            assert_eq!(limited.checkpoint().unwrap_err().kind, kind);
        }
    }
}
