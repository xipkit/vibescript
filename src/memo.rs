//! Metered, open-addressed tables for graph traversal. Keep the load at or
//! below half. Charge insertions, storage and rehashing by entry count, since
//! the probe sequences depend on addresses and process-wide instance IDs.

use crate::{
    CallContext, ErrorKind, Result,
    budget::{Buffer, CHUNK},
    checked::{Access, Checked},
};
use std::num::{NonZeroU64, NonZeroUsize};

pub(crate) trait Key: Copy + Eq {
    /// Mixes the key before masking it to a power-of-two table size.
    fn hash(self) -> usize;
}

impl Key for NonZeroU64 {
    fn hash(self) -> usize {
        mix(self.get(), 0)
    }
}

impl Key for NonZeroUsize {
    fn hash(self) -> usize {
        mix(self.get() as u64, 0)
    }
}

/// Disperses sequential IDs and aligned storage addresses across the low bits.
pub(crate) fn mix(left: u64, right: u64) -> usize {
    let mut hash = left.wrapping_mul(0x9e3779b97f4a7c15) ^ right.rotate_left(27);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51afd7ed558ccd);
    crate::numeric::hash_word(hash ^ (hash >> 33))
}

type Slot<K, V> = Option<(K, V)>;

pub(crate) struct Memo<K, V> {
    slots: Buffer<Slot<K, V>>,
    len: usize,
}

impl<K: Key, V: Clone> Memo<K, V> {
    /// Starts with no allocated storage.
    pub fn new() -> Self {
        Self {
            slots: Buffer::empty(),
            len: 0,
        }
    }

    /// Finds the key or the first vacant slot in its probe sequence.
    fn slot(&self, key: K) -> Access<usize> {
        let mask = self.slots.data.len() - 1;
        let mut slot = key.hash() & mask;
        while let Some((stored, _)) = self.slots.at(slot)? {
            if *stored == key {
                break;
            }
            slot = (slot + 1) & mask;
        }
        Ok(slot)
    }

    /// Returns the value recorded for this key, if any.
    pub fn get(&self, key: K) -> Option<&V> {
        if self.len == 0 {
            return None;
        }
        let (_, value) = self.slots.data.get(self.slot(key).ok()?)?.as_ref()?;
        Some(value)
    }

    /// Records the first value for a key and reports whether it was new.
    pub fn insert(&mut self, ctx: &mut CallContext, key: K, value: V) -> Result<bool> {
        if self.get(key).is_some() {
            return Ok(false);
        }
        ctx.charge(1)?;
        if self.len == self.slots.data.len() / 2 {
            self.grow(ctx)?;
        }
        let slot = self.slot(key)?;
        *self.slots.at_mut(slot)? = Some((key, value));
        self.len += 1;
        Ok(true)
    }

    fn grow(&mut self, ctx: &mut CallContext) -> Result<()> {
        let Some(size) = self.slots.data.len().checked_mul(2).map(|n| n.max(8)) else {
            return ctx.fail(ErrorKind::Memory, "memo size overflow");
        };
        let mut slots = Buffer::with_capacity(ctx, size)?;
        let bytes = size_of::<Slot<K, V>>();
        while slots.data.len() < size {
            let end = size.min(slots.data.len() + (CHUNK / bytes).max(1));
            ctx.work_bytes((end - slots.data.len()) * bytes)?;
            slots.data.resize(end, None);
        }
        let mut next = Self {
            slots,
            len: self.len,
        };
        for (key, value) in self.slots.data.iter().flatten() {
            ctx.charge(1)?;
            let slot = next.slot(*key)?;
            *next.slots.at_mut(slot)? = Some((*key, value.clone()));
        }
        *self = next;
        Ok(())
    }

    /// Removes an entry if present during sweeping, without allocating. The sweep
    /// charges the removal along with the object, independently of probe order.
    pub fn remove(&mut self, key: K) -> Access<()> {
        if self.len == 0 {
            return Ok(());
        }
        let mut hole = self.slot(key)?;
        if self.slots.at_mut(hole)?.take().is_none() {
            return Ok(());
        }
        self.len -= 1;
        let mask = self.slots.data.len() - 1;
        let mut next = (hole + 1) & mask;
        while let Some((key, _)) = self.slots.at(next)? {
            // Move only entries whose probe sequence crossed the hole, even
            // when the cluster wraps around the end of the table.
            let home = key.hash() & mask;
            if (hole.wrapping_sub(home) & mask) < (next.wrapping_sub(home) & mask) {
                self.slots.data.swap(hole, next);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        Ok(())
    }

    /// Forgets all entries, retaining only small tables between walks.
    pub fn clear(&mut self, ctx: &mut CallContext) -> Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        if self.slots.data.len() > 64 {
            self.slots = Buffer::empty();
        } else {
            ctx.work_bytes(std::mem::size_of_val(self.slots.data.as_slice()))?;
            self.slots.data.fill(None);
        }
        self.len = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn removing_entries_repairs_wrapped_probe_sequences() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        struct Bucket(usize);
        impl Key for Bucket {
            fn hash(self) -> usize {
                self.0
            }
        }

        let mut ctx = CallContext::new(CallOptions::default());
        let mut memo = Memo::new();
        for key in [7, 15, 1, 23] {
            assert!(memo.insert(&mut ctx, Bucket(key), key).unwrap());
        }
        memo.remove(Bucket(7)).unwrap();
        for key in [15, 1, 23] {
            assert_eq!(memo.get(Bucket(key)), Some(&key));
        }
        assert_eq!(memo.get(Bucket(7)), None);
        assert!(!memo.insert(&mut ctx, Bucket(23), 0).unwrap());
        assert_eq!(memo.get(Bucket(23)), Some(&23));
        assert!(memo.insert(&mut ctx, Bucket(7), 7).unwrap());
    }
}
