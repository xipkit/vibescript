use crate::{
    CallContext, Result,
    checked::violation,
    memo::{Key, Memo},
};
use std::num::NonZeroUsize;

type Pair = (NonZeroUsize, usize);

impl Key for Pair {
    fn hash(self) -> usize {
        let mut hash = (self.0.get() as u64).wrapping_mul(0x9e3779b97f4a7c15)
            ^ (self.1 as u64).rotate_left(27);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xff51afd7ed558ccd);
        crate::numeric::hash_word(hash ^ (hash >> 33))
    }
}

/// Container pairs that one structural comparison has finished. Values stay
/// borrowed for the comparison, keeping both addresses valid until clear.
pub(crate) struct Pairs<T>(Memo<Pair, T>);

impl<T: Copy> Pairs<T> {
    /// Starts a comparison without allocating storage.
    pub fn new() -> Self {
        Self(Memo::new())
    }

    /// Returns the result recorded for a pair of nonzero addresses.
    pub fn get(&self, left: usize, right: usize) -> Option<T> {
        self.0.get((NonZeroUsize::new(left)?, right)).copied()
    }

    /// Records the result for a pair of nonzero addresses not yet recorded.
    pub fn insert(
        &mut self,
        ctx: &mut CallContext,
        left: usize,
        right: usize,
        value: T,
    ) -> Result<()> {
        let left = NonZeroUsize::new(left).ok_or(violation("missing container address"))?;
        self.0.insert(ctx, (left, right), value)?;
        Ok(())
    }

    /// Forgets every pair before the compared values may be released.
    pub fn clear(&mut self, ctx: &mut CallContext) -> Result<()> {
        self.0.clear(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, ErrorKind};

    #[test]
    fn growth_and_clearing_are_charged_by_entry_count_alone() {
        let mut counters = Vec::new();
        // Colliding and spread addresses cost the same work and storage.
        for step in [1usize << 20, 8] {
            let mut ctx = CallContext::new(CallOptions::default());
            let mut pairs = Pairs::new();
            for i in 1..=1000 {
                pairs.insert(&mut ctx, i * step, 7, i).unwrap();
            }
            for i in 1..=1000 {
                assert_eq!(pairs.get(i * step, 7), Some(i));
                assert_eq!(pairs.get(i * step, 8), None);
            }
            assert!(ctx.stats().retained_memory_bytes >= 2048 * size_of::<(usize, usize, usize)>());
            pairs.clear(&mut ctx).unwrap();
            assert_eq!(pairs.get(step, 7), None);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            pairs.insert(&mut ctx, step, 7, 1).unwrap();
            pairs.clear(&mut ctx).unwrap();
            assert_eq!(pairs.get(step, 7), None);
            drop(pairs);
            let stats = ctx.stats();
            assert_eq!(stats.retained_memory_bytes, 0);
            counters.push((stats.steps, stats.peak_memory_bytes));
        }
        assert_eq!(counters[0], counters[1]);
    }

    #[test]
    fn insertion_observes_quotas() {
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.memory_bytes = Some(8 * size_of::<(usize, usize, ())>());
        let mut pairs = Pairs::new();
        for i in 1..=4 {
            pairs.insert(&mut ctx, i, 1, ()).unwrap();
        }
        // A fifth pair needs sixteen slots.
        assert_eq!(
            pairs.insert(&mut ctx, 5, 1, ()).unwrap_err().kind,
            ErrorKind::Memory
        );
        drop(pairs);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.steps = Some(10);
        let mut pairs = Pairs::new();
        let error = (1..=100)
            .map(|i| pairs.insert(&mut ctx, i, 1, ()))
            .find_map(Result::err)
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Steps);
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
    }
}
