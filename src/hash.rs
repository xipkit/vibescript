use crate::checked::Checked;
use crate::{
    CallContext, ErrorKind, Result, Value,
    budget::{Buffer, CHUNK, Charge, ContainerBuffer, MAX_VALUE_DEPTH},
    bytes::bytes_equal,
    value::{Bytes, Summary, can_decrement_depth_count, grow_depth_count, pack_depth_count},
};
use std::{collections::hash_map::DefaultHasher, hash::Hasher, mem::size_of, sync::Arc};

pub(crate) const INDEX_THRESHOLD: usize = 16;
const EMPTY: usize = usize::MAX;

#[derive(Debug)]
struct Index {
    buckets: Buffer<usize>,
    _header: Option<Charge>,
}

impl Index {
    fn new(ctx: &mut CallContext, size: usize) -> Result<Arc<Self>> {
        let header = ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
        let mut buckets = Buffer::with_capacity(ctx, size)?;
        while buckets.data.len() < size {
            let end = size.min(buckets.data.len() + CHUNK / size_of::<usize>());
            ctx.work_bytes((end - buckets.data.len()) * size_of::<usize>())?;
            buckets.data.resize(end, EMPTY);
        }
        Ok(Arc::new(Self {
            buckets,
            _header: header,
        }))
    }

    fn make_mut<'a>(ctx: &mut CallContext, index: &'a mut Arc<Self>) -> Result<&'a mut Self> {
        if Arc::get_mut(index).is_none() {
            let header = ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
            let mut buckets = Buffer::with_capacity(ctx, index.buckets.data.len())?;
            buckets.extend(ctx, &index.buckets.data)?;
            *index = Arc::new(Self {
                buckets,
                _header: header,
            });
        }
        Ok(Arc::get_mut(index).ok_or(crate::checked::violation(
            "hash index must be uniquely owned",
        ))?)
    }

    /// Validates and charges an index update after removing `removed` from
    /// `entries`, without mutating buckets until the whole deletion succeeds.
    fn prepare_remove(
        &self,
        ctx: &mut CallContext,
        removed: usize,
        entries: &[(Value, Value)],
    ) -> Result<()> {
        let buckets = &self.buckets.data;
        let mask = buckets.len() - 1;
        let mut hole = None;
        let width = CHUNK / size_of::<usize>();
        for (block, chunk) in buckets.chunks(width).enumerate() {
            ctx.work_bytes(std::mem::size_of_val(chunk))?;
            for (i, entry) in chunk.iter().enumerate() {
                if *entry == removed {
                    hole = Some(block * width + i);
                }
            }
        }
        let mut hole = hole.ok_or(crate::checked::violation("deleted key must be indexed"))?;
        let mut next = (hole + 1) & mask;
        loop {
            ctx.charge(1)?;
            let raw = *buckets.at(next)?;
            if raw == EMPTY {
                return Ok(());
            }
            let home = hash_key(ctx, entries.at(raw)?.0.require_bytes()?)? & mask;
            // Compare distances modulo the capacity so clusters can wrap.
            if (hole.wrapping_sub(home) & mask) < (next.wrapping_sub(home) & mask) {
                hole = next;
            }
            next = (next + 1) & mask;
        }
    }

    /// Commits a removal whose charges and keys were already verified by
    /// [`Self::prepare_remove`]. `entries` is the buffer after popping `removed`.
    fn commit_remove(&mut self, removed: usize, entries: &[(Value, Value)]) -> Result<()> {
        let buckets = &mut self.buckets.data;
        let mask = buckets.len() - 1;
        let mut hole = None;
        for (i, entry) in buckets.iter_mut().enumerate() {
            if *entry == removed {
                *entry = EMPTY;
                hole = Some(i);
            } else if *entry != EMPTY && *entry > removed {
                *entry -= 1;
            }
        }
        let mut hole = hole.ok_or(crate::checked::violation("deleted key must be indexed"))?;
        let mut next = (hole + 1) & mask;
        loop {
            let entry = *buckets.at(next)?;
            if entry == EMPTY {
                return Ok(());
            }
            let key = entries
                .at(entry)?
                .0
                .as_bytes()
                .ok_or(crate::checked::violation("indexed hash key must be bytes"))?;
            let home = hash_bytes_unchecked(key) & mask;
            if (hole.wrapping_sub(home) & mask) < (next.wrapping_sub(home) & mask) {
                buckets.swap(hole, next);
                hole = next;
            }
            next = (next + 1) & mask;
        }
    }

    fn vacant(&self, ctx: &mut CallContext, hash: usize) -> Result<usize> {
        let mask = self.buckets.data.len() - 1;
        let mut slot = hash & mask;
        loop {
            ctx.charge(1)?;
            if *self.buckets.at(slot)? == EMPTY {
                return Ok(slot);
            }
            slot = (slot + 1) & mask;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tag {
    #[default]
    None,
    Match,
    Error,
}
impl Tag {
    pub fn protected(self) -> bool {
        self != Self::None
    }
    /// Rejects `operation` on a protected record, naming the operation first.
    pub fn mutation_error(self, operation: &str) -> crate::Error {
        crate::Error::new(
            ErrorKind::Argument,
            if self == Self::Error {
                format!("{operation} cannot modify a rescued error")
            } else {
                format!("{operation} cannot modify match data")
            },
        )
    }
}

/// A key to store: a string value, or a name to copy into one only when
/// the entry is new.
enum Key<'a> {
    Value(Value),
    Name(&'a [u8]),
}

impl Key<'_> {
    fn bytes(&self) -> Result<&[u8]> {
        match self {
            Self::Value(key) => key.require_bytes(),
            Self::Name(name) => Ok(name),
        }
    }
}

/// Result of inserting a key-value pair into a hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InsertOutcome {
    Inserted,
    ReplacedScalar,
    ReplacedContainer,
}

#[derive(Debug)]
pub(crate) struct Hash {
    pub buffer: ContainerBuffer<(Value, Value)>,
    index: Option<Arc<Index>>,
    pub depth: u16,
    /// How many values sit at `depth - 1`, so overwriting one of them with
    /// a shallower value only rescans for a new maximum when the last one
    /// leaves.
    pub(crate) at_max: u32,
    summary: Summary,
    pub tag: Tag,
    pub(crate) drop_parent: Option<Value>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Hash>() == 72);

impl Drop for Hash {
    fn drop(&mut self) {
        // Tall hashes hand their entries to iterative destruction so that a
        // chain of nested containers never unwinds through depth-proportional glue.
        if usize::from(self.depth) > crate::value::destroy::SHALLOW && !self.buffer.data.is_empty()
        {
            crate::value::destroy::pairs(std::mem::replace(
                &mut self.buffer,
                ContainerBuffer::empty(),
            ));
        }
    }
}

impl Hash {
    pub(crate) fn summary(&self) -> Summary {
        self.summary
    }

    pub(crate) fn is_object(&self) -> bool {
        self.summary.is_object()
    }

    /// Changes member lookup without inheriting another hash's contents.
    pub(crate) fn set_object(&mut self, object: bool) {
        self.summary.set_object(object);
    }

    /// Replaces an entry while the caller manages depth on a detached path.
    pub(crate) fn replace_child(
        &mut self,
        slot: usize,
        value: Value,
    ) -> crate::checked::Access<()> {
        let summary = self.summary.including(&value);
        self.buffer.at_mut(slot)?.1 = value;
        self.summary = summary;
        Ok(())
    }

    /// Starts a record after the parser has reserved space and checked depth.
    pub(crate) fn push_first(&mut self, key: Value, value: Value) {
        debug_assert!(self.buffer.data.is_empty());
        let depth = value.depth() + 1;
        self.summary = self.summary.including(&value);
        self.buffer.data.push((key, value));
        self.set_depth_count(depth, usize::from(depth > 1));
    }

    pub fn empty() -> Self {
        Self {
            buffer: ContainerBuffer::empty(),
            index: None,
            depth: 1,
            at_max: 0,
            summary: Summary::PLAIN,
            tag: Tag::None,
            drop_parent: None,
        }
    }

    pub fn untracked(data: Vec<(Value, Value)>, depth: usize) -> Self {
        let mut hash = Self::empty();
        let mut at_max = 0;
        for (_, value) in &data {
            hash.summary = hash.summary.including(value);
            at_max += usize::from(depth > 1 && value.depth() + 1 == depth);
        }
        hash.buffer = ContainerBuffer::untracked(data);
        hash.set_depth_count(depth, at_max);
        hash
    }

    pub(crate) fn into_buffer(mut self) -> Buffer<(Value, Value)> {
        std::mem::replace(&mut self.buffer, ContainerBuffer::empty()).into_storage()
    }

    pub fn from_entries(ctx: &mut CallContext, buffer: Buffer<(Value, Value)>) -> Result<Self> {
        let mut hash = Self::empty();
        hash.buffer = buffer.into_container();
        let (depth, at_max, summary) = values_depth(ctx, &hash.buffer.data, None, true)?;
        hash.summary = summary;
        hash.set_depth_count(depth, at_max);
        Self::check_depth(ctx, depth)?;
        hash.ensure_index(ctx, hash.buffer.data.len())?;
        Ok(hash)
    }

    /// Builds a hash from entries whose keys are already statically distinct
    /// and whose nesting maximum and count were tracked while collecting them.
    pub(crate) fn from_distinct(
        ctx: &mut CallContext,
        buffer: Buffer<(Value, Value)>,
        depth: usize,
        at_max: usize,
        summary: Summary,
    ) -> Result<Self> {
        let mut hash = Self::empty();
        hash.summary = summary;
        hash.buffer = buffer.into_container();
        hash.set_depth_count(depth, at_max);
        Self::check_depth(ctx, depth)?;
        if hash.buffer.data.len() >= INDEX_THRESHOLD {
            hash.ensure_index(ctx, hash.buffer.data.len())?;
        }
        Ok(hash)
    }

    /// Returns the bytes charged for a heap hash, including its Arc counters.
    pub(crate) fn header_bytes() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }

    pub fn into_arc(mut self, ctx: &mut CallContext) -> Result<Arc<Self>> {
        Self::check_depth(ctx, usize::from(self.depth))?;
        self.buffer.reserve_header(ctx, Self::header_bytes())?;
        Ok(Arc::new(self))
    }

    pub fn make_mut<'a>(ctx: &mut CallContext, hash: &'a mut Arc<Self>) -> Result<&'a mut Self> {
        if hash.tag.protected() {
            return Err(hash.tag.mutation_error("assignment"));
        }
        if Arc::get_mut(hash).is_none() {
            let mut buffer = Buffer::with_capacity(ctx, hash.buffer.data.len())?;
            buffer.extend(ctx, &hash.buffer.data)?;
            *hash = Self {
                buffer: buffer.into_container(),
                index: hash.index.clone(),
                depth: hash.depth,
                at_max: hash.at_max,
                summary: hash.summary,
                tag: hash.tag,
                drop_parent: None,
            }
            .into_arc(ctx)?;
        }
        Ok(Arc::get_mut(hash).ok_or(crate::checked::violation("hash must be uniquely owned"))?)
    }

    /// Records a container's nesting depth and the count of entries at that
    /// maximum, as a builder that tracks them itself stores them.
    pub(crate) fn set_depth_count(&mut self, depth: usize, at_max: usize) {
        (self.depth, self.at_max) = pack_depth_count(depth, at_max);
    }

    pub fn find(&self, ctx: &mut CallContext, key: &[u8]) -> Result<Option<usize>> {
        let hash = if self.index.is_some() {
            hash_key(ctx, key)?
        } else {
            0
        };
        self.find_hashed(ctx, key, hash)
    }

    pub(crate) fn find_bytes(&self, ctx: &mut CallContext, key: &Bytes) -> Result<Option<usize>> {
        let hash = if self.index.is_some() {
            hash_key(ctx, key.data())?
        } else {
            0
        };
        self.find_matching(ctx, hash, |ctx, value| {
            value.require_byte_storage()?.equal(ctx, key)
        })
    }

    #[inline(never)]
    pub(crate) fn find_key_bytes(
        &self,
        ctx: &mut CallContext,
        key: &Bytes,
    ) -> Result<Option<usize>> {
        if self.index.is_none() {
            return self.find_linear_bytes(ctx, key);
        }
        let hash = hash_key(ctx, key.data())?;
        self.find_matching(ctx, hash, |ctx, value| {
            value.require_byte_storage()?.equal_inline(ctx, key)
        })
    }

    #[inline(never)]
    fn find_linear_bytes(&self, ctx: &mut CallContext, key: &Bytes) -> Result<Option<usize>> {
        for (i, (candidate, _)) in self.buffer.data.iter().enumerate() {
            ctx.charge(1)?;
            if candidate.require_byte_storage()?.equal_inline(ctx, key)? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    fn find_hashed(&self, ctx: &mut CallContext, key: &[u8], hash: usize) -> Result<Option<usize>> {
        self.find_matching(ctx, hash, |ctx, value| {
            bytes_equal(ctx, value.require_bytes()?, key)
        })
    }

    fn find_matching(
        &self,
        ctx: &mut CallContext,
        hash: usize,
        equal: impl Fn(&mut CallContext, &Value) -> Result<bool>,
    ) -> Result<Option<usize>> {
        if let Some(index) = &self.index {
            let mask = index.buckets.data.len() - 1;
            let mut slot = hash & mask;
            loop {
                ctx.charge(1)?;
                let entry = *index.buckets.at(slot)?;
                if entry == EMPTY {
                    return Ok(None);
                }
                if equal(ctx, &self.buffer.at(entry)?.0)? {
                    return Ok(Some(entry));
                }
                slot = (slot + 1) & mask;
            }
        }
        for (i, (candidate, _)) in self.buffer.data.iter().enumerate() {
            ctx.charge(1)?;
            if equal(ctx, candidate)? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    pub fn insert(&mut self, ctx: &mut CallContext, key: Value, value: Value) -> Result<()> {
        self.write(ctx, key, value, None)
    }

    /// Stores a value and reports whether it inserted a new key, overwrote a
    /// scalar or empty container, or overwrote a non-empty container.
    pub(crate) fn insert_replacing(
        &mut self,
        ctx: &mut CallContext,
        key: Value,
        value: Value,
    ) -> Result<InsertOutcome> {
        self.insert_with_limit(ctx, Key::Value(key), value, MAX_VALUE_DEPTH, None)
    }

    /// Stores a value, accounting for the original depth of a detached child.
    pub(crate) fn write(
        &mut self,
        ctx: &mut CallContext,
        key: Value,
        value: Value,
        detached_depth: Option<usize>,
    ) -> Result<()> {
        let limit = ctx.depth_limit();
        let _ = self.insert_with_limit(ctx, Key::Value(key), value, limit, detached_depth)?;
        Ok(())
    }

    fn mutate_preserving<T>(
        ctx: &mut CallContext,
        hash: &mut Arc<Self>,
        action: impl FnOnce(&mut CallContext, &mut Self) -> Result<T>,
    ) -> Result<(T, Option<Arc<Self>>)> {
        if !ctx.preserve_on_depth_drop() {
            let writable = Self::make_mut(ctx, hash)?;
            let result = action(ctx, writable)?;
            return Ok((result, None));
        }
        let backup = hash.clone();
        let result = match Self::make_mut(ctx, hash).and_then(|writable| action(ctx, writable)) {
            Ok(result) => result,
            Err(error) => {
                *hash = backup;
                return Err(error);
            }
        };
        let dropped = usize::from(hash.depth) < usize::from(backup.depth);
        Ok((result, dropped.then_some(backup)))
    }

    pub(crate) fn write_preserving(
        ctx: &mut CallContext,
        hash: &mut Arc<Self>,
        key: Value,
        value: Value,
        detached_depth: Option<usize>,
    ) -> Result<Option<Arc<Self>>> {
        if hash.tag.protected() {
            return Err(hash.tag.mutation_error("assignment"));
        }
        if !ctx.preserve_on_depth_drop() || Arc::get_mut(hash).is_none() {
            return Self::mutate_preserving(ctx, hash, |ctx, writable| {
                writable.write(ctx, key, value, detached_depth)
            })
            .map(|((), backup)| backup);
        }
        let limit = ctx.depth_limit();
        let (existing, hash_val, depth, at_max) =
            hash.prepare_insert(ctx, &Key::Value(key.clone()), &value, limit, detached_depth)?;
        if let Some(i) = existing
            && depth < usize::from(hash.depth)
        {
            let mut buffer = Buffer::with_capacity(ctx, hash.buffer.data.len())?;
            buffer.extend(ctx, &hash.buffer.data)?;
            let summary = hash.summary.including(&value);
            buffer.at_mut(i)?.1 = value;
            let (packed_depth, packed_at_max) = pack_depth_count(depth, at_max);
            let replacement = Self {
                buffer: buffer.into_container(),
                index: hash.index.clone(),
                depth: packed_depth,
                at_max: packed_at_max,
                summary,
                tag: hash.tag,
                drop_parent: None,
            }
            .into_arc(ctx)?;
            return Ok(Some(std::mem::replace(hash, replacement)));
        }
        let writable =
            Arc::get_mut(hash).ok_or(crate::checked::violation("hash must be uniquely owned"))?;
        writable.commit_insert(
            ctx,
            Key::Value(key),
            value,
            existing,
            hash_val,
            depth,
            at_max,
        )?;
        Ok(None)
    }

    /// Charges the same key-lookup work as an existing-key update in
    /// [`Self::write`], so a detached parent hop cannot exhaust steps after an
    /// in-place child update.
    pub(crate) fn charge_lookup_for_update(
        &self,
        ctx: &mut CallContext,
        key: &Bytes,
    ) -> Result<()> {
        ctx.charge(1)?;
        let hash = if self.index.is_some() || self.buffer.data.len() >= INDEX_THRESHOLD - 1 {
            hash_key(ctx, key.data())?
        } else {
            0
        };
        if self.index.is_some() {
            let _ = self.find_matching(ctx, hash, |ctx, value| {
                value.require_byte_storage()?.equal_inline(ctx, key)
            })?;
        } else {
            let _ = self.find_linear_bytes(ctx, key)?;
        }
        Ok(())
    }

    pub(crate) fn may_need_depth_rescan(&self, child_depth: usize) -> bool {
        let current = usize::from(self.depth);
        child_depth + 1 == current && !can_decrement_depth_count(self.at_max as usize)
    }

    pub(crate) fn needs_depth_rescan(
        &self,
        old_child_depth: usize,
        new_child_depth: usize,
    ) -> bool {
        let old = old_child_depth + 1;
        let new = new_child_depth + 1;
        let current = usize::from(self.depth);
        old == current
            && current > 1
            && new < current
            && !can_decrement_depth_count(self.at_max as usize)
    }

    pub(crate) fn rescan_depth_without(
        &self,
        ctx: &mut CallContext,
        skip: usize,
    ) -> Result<(usize, usize)> {
        values_depth(ctx, &self.buffer.data, Some(skip), true)
            .map(|(depth, count, _)| (depth, count))
    }

    pub(crate) fn write_detached(
        &mut self,
        slot: usize,
        value: Value,
        old_child_depth: usize,
        rescanned: Option<(usize, usize)>,
    ) -> crate::checked::Access<()> {
        let (depth, at_max) = if let Some((walked, count)) = rescanned {
            let new_depth = value.depth() + 1;
            let depth = walked.max(new_depth);
            let at_max = if depth == walked {
                count + usize::from(new_depth == walked && walked > 1)
            } else {
                1
            };
            (depth, at_max)
        } else {
            let old = old_child_depth + 1;
            let new = value.depth() + 1;
            let current = usize::from(self.depth);
            let depth = current.max(new);
            let mut at_max = self.at_max as usize;
            if new > current {
                at_max = 1;
            } else if old == current && current > 1 && new < current {
                at_max -= 1;
            } else if new == depth && depth > 1 && old != depth {
                at_max += 1;
            }
            (depth, at_max)
        };
        self.replace_child(slot, value)?;
        self.set_depth_count(depth, at_max);
        Ok(())
    }

    /// Stores a field without counting the internal field table as a value container.
    pub fn insert_field(&mut self, ctx: &mut CallContext, key: Value, value: Value) -> Result<()> {
        let _ = self.insert_with_limit(ctx, Key::Value(key), value, MAX_VALUE_DEPTH + 1, None)?;
        Ok(())
    }

    /// Stores a field by `name`, as [`Self::insert_field`] does, copying the
    /// name into a key only when the field is new.
    pub fn insert_named_field(
        &mut self,
        ctx: &mut CallContext,
        name: &[u8],
        value: Value,
    ) -> Result<()> {
        let _ = self.insert_with_limit(ctx, Key::Name(name), value, MAX_VALUE_DEPTH + 1, None)?;
        Ok(())
    }

    /// Updates an existing `Value`-keyed entry in place when `left` still
    /// matches the stored slot, checking container depth against `ctx.depth_limit()`.
    pub(crate) fn try_add_value(
        &mut self,
        ctx: &mut CallContext,
        key: &Value,
        left: Value,
        right: &Value,
    ) -> Result<std::result::Result<Value, Value>> {
        let Ok(key_bytes) = key.hash_key_storage(None::<&str>) else {
            return Ok(Err(left));
        };
        let Some(existing) = self.find_key_bytes(ctx, key_bytes)? else {
            return Ok(Err(left));
        };
        let limit = ctx.depth_limit();
        self.try_add_slot(ctx, existing, left, right, limit)
    }

    /// Updates an existing named field entry in place when `left` still
    /// matches the stored slot, returning its slot index alongside the result.
    pub(crate) fn try_add_named_field(
        &mut self,
        ctx: &mut CallContext,
        name: &[u8],
        left: Value,
        right: &Value,
    ) -> Result<std::result::Result<(usize, Value), Value>> {
        let Some(existing) = self.find(ctx, name)? else {
            return Ok(Err(left));
        };
        let limit = ctx.depth_limit().saturating_add(1);
        self.try_add_slot(ctx, existing, left, right, limit)
            .map(|res| res.map(|updated| (existing, updated)))
    }

    /// Updates `self.buffer[index].1` in place when `left` still matches the
    /// stored slot, keeping container depth within `limit`.
    pub(crate) fn try_add_slot(
        &mut self,
        ctx: &mut CallContext,
        index: usize,
        left: Value,
        right: &Value,
        limit: usize,
    ) -> Result<std::result::Result<Value, Value>> {
        let slot = &mut self.buffer.at_mut(index)?.1;
        let (old_depth, new_depth) =
            match crate::ops::add_slot(ctx, slot, left, right, Some(limit))? {
                Ok(depths) => depths,
                Err(left) => return Ok(Err(left)),
            };
        let updated = slot.clone();
        self.summary = self.summary.including(&updated);
        if new_depth > old_depth {
            let (depth, at_max) = grow_depth_count(
                usize::from(self.depth),
                self.at_max as usize,
                old_depth,
                new_depth,
            );
            self.set_depth_count(depth, at_max);
        }
        Ok(Ok(updated))
    }

    fn insert_with_limit(
        &mut self,
        ctx: &mut CallContext,
        key: Key<'_>,
        value: Value,
        limit: usize,
        detached_depth: Option<usize>,
    ) -> Result<InsertOutcome> {
        let (existing, hash, depth, at_max) =
            self.prepare_insert(ctx, &key, &value, limit, detached_depth)?;
        self.commit_insert(ctx, key, value, existing, hash, depth, at_max)
    }

    fn prepare_insert(
        &self,
        ctx: &mut CallContext,
        key: &Key<'_>,
        value: &Value,
        limit: usize,
        detached_depth: Option<usize>,
    ) -> Result<(Option<usize>, usize, usize, usize)> {
        ctx.charge(1)?;
        let hash = if self.index.is_some() || self.buffer.data.len() >= INDEX_THRESHOLD - 1 {
            hash_key(ctx, key.bytes()?)?
        } else {
            0
        };
        let existing = match key {
            Key::Value(key) => {
                let key = key.require_byte_storage()?;
                if self.index.is_some() {
                    self.find_matching(ctx, hash, |ctx, value| {
                        value.require_byte_storage()?.equal_inline(ctx, key)
                    })?
                } else {
                    self.find_linear_bytes(ctx, key)?
                }
            }
            Key::Name(name) => self.find_hashed(ctx, name, hash)?,
        };
        let old_depth = existing
            .and_then(|i| self.buffer.data.get(i))
            .map(|entry| detached_depth.unwrap_or_else(|| entry.1.depth()) + 1)
            .unwrap_or(0);
        let new_depth = value.depth() + 1;
        let current_depth = usize::from(self.depth);
        let mut depth = current_depth.max(new_depth);
        let mut at_max = self.at_max as usize;
        if new_depth > current_depth {
            // The new value is deeper than any current maximum, so it is the
            // only one at the new maximum.
            at_max = 1;
        } else if existing.is_some()
            && old_depth == current_depth
            && current_depth > 1
            && new_depth < current_depth
        {
            // The overwritten value sat at the maximum and the new one is
            // shallower. Only walk for a new maximum when it was the last
            // one; otherwise the count alone says the maximum stands.
            if can_decrement_depth_count(at_max) {
                at_max -= 1;
            } else {
                let (walked, count, _) = values_depth(ctx, &self.buffer.data, existing, true)?;
                depth = walked.max(new_depth);
                at_max = if depth == walked {
                    count + usize::from(new_depth == walked && walked > 1)
                } else {
                    1
                };
            }
        } else if new_depth == depth && depth > 1 && old_depth != depth {
            // The new value joins the current maximum without replacing one
            // there.
            at_max += 1;
        }
        if depth > limit {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        Ok((existing, hash, depth, at_max))
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_insert(
        &mut self,
        ctx: &mut CallContext,
        key: Key<'_>,
        value: Value,
        existing: Option<usize>,
        hash: usize,
        depth: usize,
        at_max: usize,
    ) -> Result<InsertOutcome> {
        let summary = self.summary.including(&value);
        let outcome = if let Some(i) = existing {
            let slot = &mut self.buffer.at_mut(i)?.1;
            let outcome = if matches!(
                &slot.0,
                crate::value::Kind::Array(array) if !array.is_empty()
            ) || matches!(
                &slot.0,
                crate::value::Kind::Hash(hash) if !hash.buffer.data.is_empty()
            ) {
                InsertOutcome::ReplacedContainer
            } else {
                InsertOutcome::ReplacedScalar
            };
            *slot = value;
            outcome
        } else {
            let Some(len) = self.buffer.data.len().checked_add(1) else {
                return ctx.fail(ErrorKind::Memory, "hash size overflow");
            };
            let key = match key {
                Key::Value(key) => key,
                Key::Name(name) => ctx.bytes(name)?,
            };
            self.ensure_index(ctx, len)?;
            let slot = self
                .index
                .as_ref()
                .map(|index| index.vacant(ctx, hash))
                .transpose()?;
            self.buffer.push(ctx, (key, value))?;
            if let Some(slot) = slot {
                // ensure_index made the table unique before entries were changed.
                let index = Arc::get_mut(
                    self.index
                        .as_mut()
                        .ok_or(crate::checked::violation("hash index expected"))?,
                )
                .ok_or(crate::checked::violation(
                    "hash index must be uniquely owned",
                ))?;
                *index.buckets.at_mut(slot)? = len - 1;
            }
            InsertOutcome::Inserted
        };
        self.summary = summary;
        self.set_depth_count(depth, at_max);
        Ok(outcome)
    }

    /// Removes the entries at the distinct positions in `indices` in one
    /// linear pass, charging one step per entry the compaction visits and
    /// for marking the deletion bitmap, then shrinking, recomputing depth
    /// and rebuilding the index once. A batch costs the same finds and
    /// per-entry work as repeated [`Self::remove`] calls without shifting
    /// the buffer and rebuilding the whole index after every key, which
    /// makes a bulk `delete_if` quadratic in the hash size. Positions need
    /// no ordering: a bitmap marks them, so the pass stays linear whatever
    /// order the block's mutations leave them in. The position buffer is
    /// consumed, so its reservation is released with the bitmap before the
    /// replacement allocations begin.
    pub(crate) fn remove_keys_preserving(
        ctx: &mut CallContext,
        hash: &mut Arc<Self>,
        indices: Buffer<usize>,
    ) -> Result<Option<Arc<Self>>> {
        if !ctx.preserve_on_depth_drop() || Arc::get_mut(hash).is_none() {
            return Self::mutate_preserving(ctx, hash, |ctx, writable| {
                writable.remove_keys(ctx, indices)
            })
            .map(|((), backup)| backup);
        }
        let mut plan = hash.prepare_remove_keys(ctx, indices, true)?;
        if plan.deepest_removed && plan.depth < usize::from(hash.depth) {
            let (packed_depth, packed_at_max) = pack_depth_count(plan.depth, plan.at_max);
            let buffer = plan.shrink_buffer.take().unwrap_or_else(Buffer::empty);
            let replacement = Self {
                buffer: buffer.into_container(),
                index: plan.new_index.take(),
                depth: packed_depth,
                at_max: packed_at_max,
                summary: hash.summary,
                tag: hash.tag,
                drop_parent: None,
            }
            .into_arc(ctx)?;
            return Ok(Some(std::mem::replace(hash, replacement)));
        }
        let writable =
            Arc::get_mut(hash).ok_or(crate::checked::violation("hash must be uniquely owned"))?;
        writable.commit_remove_keys(ctx, plan)?;
        Ok(None)
    }

    pub fn remove_keys(&mut self, ctx: &mut CallContext, indices: Buffer<usize>) -> Result<()> {
        let plan = self.prepare_remove_keys(ctx, indices, false)?;
        self.commit_remove_keys(ctx, plan)
    }

    fn prepare_remove_keys(
        &self,
        ctx: &mut CallContext,
        indices: Buffer<usize>,
        preserve_on_drop: bool,
    ) -> Result<RemoveKeysPlan> {
        let len = self.buffer.data.len();
        let mut marked = Buffer::with_capacity(ctx, len)?;
        while marked.data.len() < len {
            let end = len.min(marked.data.len() + CHUNK);
            ctx.work_bytes(end - marked.data.len())?;
            marked.data.resize(end, 0);
        }
        for slots in indices.data.chunks(CHUNK) {
            for slot in slots {
                if *slot < len {
                    *marked.at_mut(*slot)? = 1;
                }
            }
            ctx.checkpoint()?;
        }
        drop(indices);
        let mut kept = 0;
        let mut depth = 1;
        let mut at_max = 0;
        let mut deepest_removed = false;
        for read in 0..len {
            ctx.charge(1)?;
            if *marked.at(read)? != 0 {
                if self.buffer.at(read)?.1.depth() + 1 == usize::from(self.depth) {
                    deepest_removed = true;
                }
                continue;
            }
            let child = self.buffer.at(read)?.1.depth() + 1;
            if child > depth {
                depth = child;
                at_max = 1;
            } else if child == depth && depth > 1 {
                at_max += 1;
            }
            kept += 1;
        }
        let mut removed = len - kept;
        while removed > 0 {
            let step = removed.min(CHUNK);
            ctx.work_bytes(step)?;
            ctx.checkpoint()?;
            removed -= step;
        }
        let must_copy = (preserve_on_drop && deepest_removed && depth < usize::from(self.depth))
            || kept < self.buffer.data.capacity() / 4;
        let shrink_buffer = if kept > 0 && must_copy {
            let buf =
                copy_filtered_entries(ctx, &self.buffer.data, kept, |i| Ok(*marked.at(i)? == 0))?;
            drop(marked);
            marked = Buffer::empty();
            Some(buf)
        } else {
            if kept == 0 {
                drop(marked);
                marked = Buffer::empty();
            }
            None
        };
        let new_index = if let Some(buf) = &shrink_buffer {
            build_index_filtered(ctx, &buf.data, kept, |_| Ok(true))?
        } else {
            build_index_filtered(ctx, &self.buffer.data, kept, |i| Ok(*marked.at(i)? == 0))?
        };
        Ok(RemoveKeysPlan {
            kept,
            depth,
            at_max,
            deepest_removed,
            marked,
            shrink_buffer,
            new_index,
        })
    }

    fn commit_remove_keys(&mut self, ctx: &mut CallContext, plan: RemoveKeysPlan) -> Result<()> {
        let RemoveKeysPlan {
            kept,
            depth,
            at_max,
            deepest_removed,
            marked,
            shrink_buffer,
            new_index,
        } = plan;
        if kept == 0 {
            self.buffer.replace_storage(ctx, Buffer::empty())?;
        } else if let Some(buf) = shrink_buffer {
            self.buffer.replace_storage(ctx, buf)?;
        } else {
            let len = self.buffer.data.len();
            let mut write = 0;
            for read in 0..len {
                if *marked.at(read)? != 0 {
                    continue;
                }
                if write != read {
                    self.buffer.data.swap(write, read);
                }
                write += 1;
            }
            self.buffer.data.truncate(kept);
        }
        if deepest_removed {
            self.set_depth_count(depth, at_max);
        }
        self.index = new_index;
        Ok(())
    }

    pub(crate) fn remove_preserving(
        ctx: &mut CallContext,
        hash: &mut Arc<Self>,
        index: usize,
    ) -> Result<(Value, Option<Arc<Self>>)> {
        if !ctx.preserve_on_depth_drop() || Arc::get_mut(hash).is_none() {
            return Self::mutate_preserving(ctx, hash, |ctx, writable| writable.remove(ctx, index));
        }
        let mut plan = hash.prepare_remove(ctx, index, true)?;
        if let Some((depth, at_max)) = plan.new_depth
            && depth < usize::from(hash.depth)
        {
            let removed = hash.buffer.at(index)?.1.clone();
            let (packed_depth, packed_at_max) = pack_depth_count(depth, at_max);
            let buffer = plan.shrink_buffer.take().unwrap_or_else(Buffer::empty);
            let replacement = Self {
                buffer: buffer.into_container(),
                index: plan.replacement_index.take(),
                depth: packed_depth,
                at_max: packed_at_max,
                summary: hash.summary,
                tag: hash.tag,
                drop_parent: None,
            }
            .into_arc(ctx)?;
            return Ok((removed, Some(std::mem::replace(hash, replacement))));
        }
        let writable =
            Arc::get_mut(hash).ok_or(crate::checked::violation("hash must be uniquely owned"))?;
        let removed = writable.commit_remove_plan(ctx, index, plan)?;
        Ok((removed, None))
    }

    pub fn remove(&mut self, ctx: &mut CallContext, index: usize) -> Result<Value> {
        let plan = self.prepare_remove(ctx, index, false)?;
        self.commit_remove_plan(ctx, index, plan)
    }

    fn prepare_remove(
        &self,
        ctx: &mut CallContext,
        index: usize,
        preserve_on_drop: bool,
    ) -> Result<RemovePlan> {
        let orig_len = self.buffer.data.len();
        self.buffer.at(index)?;
        let len = orig_len - 1;
        let mut start = index;
        while start < len {
            let count = (len - start).min(CHUNK / size_of::<(Value, Value)>());
            ctx.charge_each(count as u64)?;
            start += count;
        }
        let removed_depth = self.buffer.at(index)?.1.depth();
        let new_depth = if self.depth > 1 && removed_depth + 1 == usize::from(self.depth) {
            if can_decrement_depth_count(self.at_max as usize) {
                Some((usize::from(self.depth), self.at_max as usize - 1))
            } else {
                let (depth, count, _) = values_depth(ctx, &self.buffer.data, Some(index), false)?;
                Some((depth, count))
            }
        } else {
            None
        };
        let copy_for_preserve =
            preserve_on_drop && new_depth.is_some_and(|(depth, _)| depth < usize::from(self.depth));
        let shrink_buffer =
            if len > 0 && (copy_for_preserve || len < self.buffer.data.capacity() / 4) {
                Some(copy_filtered_entries(ctx, &self.buffer.data, len, |i| {
                    Ok(i != index)
                })?)
            } else {
                None
            };
        let can_reuse = !copy_for_preserve
            && len >= INDEX_THRESHOLD
            && len >= self.buffer.data.capacity() / 4
            && self.index.as_ref().is_some_and(|table| {
                index_size(len) == Some(table.buckets.data.len()) && Arc::strong_count(table) == 1
            });
        let replacement_index = if can_reuse {
            let table = self
                .index
                .as_ref()
                .ok_or(crate::checked::violation("reusable hash index expected"))?;
            table.prepare_remove(ctx, index, &self.buffer.data)?;
            None
        } else if let Some(buf) = &shrink_buffer {
            build_index_filtered(ctx, &buf.data, len, |_| Ok(true))?
        } else {
            build_index_filtered(ctx, &self.buffer.data, len, |i| Ok(i != index))?
        };
        Ok(RemovePlan {
            len,
            new_depth,
            shrink_buffer,
            can_reuse,
            replacement_index,
        })
    }

    fn commit_remove_plan(
        &mut self,
        ctx: &mut CallContext,
        index: usize,
        plan: RemovePlan,
    ) -> Result<Value> {
        let RemovePlan {
            len,
            new_depth,
            shrink_buffer,
            can_reuse,
            replacement_index,
        } = plan;
        let removed = if len == 0 {
            let (_, removed) = self
                .buffer
                .data
                .pop()
                .ok_or(crate::checked::violation("removed hash entry expected"))?;
            self.buffer.replace_storage(ctx, Buffer::empty())?;
            removed
        } else if let Some(buffer) = shrink_buffer {
            let removed = self.buffer.at(index)?.1.clone();
            self.buffer.replace_storage(ctx, buffer)?;
            removed
        } else {
            let orig_len = self.buffer.data.len();
            self.buffer.data.span_mut(index, orig_len)?.rotate_left(1);
            self.buffer
                .data
                .pop()
                .ok_or(crate::checked::violation("removed hash entry expected"))?
                .1
        };
        if let Some((depth, at_max)) = new_depth {
            self.set_depth_count(depth, at_max);
        }
        if can_reuse {
            let table =
                self.index
                    .as_mut()
                    .and_then(Arc::get_mut)
                    .ok_or(crate::checked::violation(
                        "reusable hash index must be uniquely owned",
                    ))?;
            table.commit_remove(index, &self.buffer.data)?;
        } else {
            self.index = replacement_index;
        }
        Ok(removed)
    }

    fn check_depth(ctx: &mut CallContext, depth: usize) -> Result<()> {
        if depth > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        Ok(())
    }

    fn ensure_index(&mut self, ctx: &mut CallContext, len: usize) -> Result<()> {
        if len < INDEX_THRESHOLD {
            return Ok(());
        }
        if let Some(index) = &mut self.index
            && len <= index.buckets.data.len() / 4 * 3
        {
            Index::make_mut(ctx, index)?;
            return Ok(());
        }
        let Some(size) = index_size(len) else {
            return ctx.fail(ErrorKind::Memory, "hash index size overflow");
        };
        let mut index = Index::new(ctx, size)?;
        let writable = Arc::get_mut(&mut index).ok_or(crate::checked::violation(
            "new hash index must be uniquely owned",
        ))?;
        for (i, (key, _)) in self.buffer.data.iter().enumerate() {
            let hash = hash_key(ctx, key.require_bytes()?)?;
            let slot = writable.vacant(ctx, hash)?;
            *writable.buckets.at_mut(slot)? = i;
        }
        self.index = Some(index);
        Ok(())
    }
}

struct RemoveKeysPlan {
    kept: usize,
    depth: usize,
    at_max: usize,
    deepest_removed: bool,
    marked: Buffer<u8>,
    shrink_buffer: Option<Buffer<(Value, Value)>>,
    new_index: Option<Arc<Index>>,
}

struct RemovePlan {
    len: usize,
    new_depth: Option<(usize, usize)>,
    shrink_buffer: Option<Buffer<(Value, Value)>>,
    can_reuse: bool,
    replacement_index: Option<Arc<Index>>,
}

fn copy_filtered_entries(
    ctx: &mut CallContext,
    entries: &[(Value, Value)],
    kept: usize,
    keep: impl Fn(usize) -> Result<bool>,
) -> Result<Buffer<(Value, Value)>> {
    let mut out = Buffer::with_capacity(ctx, kept)?;
    let step = CHUNK / size_of::<(Value, Value)>().max(1);
    let mut pending = 0usize;
    for (i, pair) in entries.iter().enumerate() {
        if !keep(i)? {
            continue;
        }
        pending += 1;
        if pending == step {
            ctx.work_bytes(pending * size_of::<(Value, Value)>())?;
            pending = 0;
        }
        out.data.push(pair.clone());
    }
    if pending > 0 {
        ctx.work_bytes(pending * size_of::<(Value, Value)>())?;
    }
    Ok(out)
}

fn build_index_filtered(
    ctx: &mut CallContext,
    entries: &[(Value, Value)],
    kept: usize,
    keep: impl Fn(usize) -> Result<bool>,
) -> Result<Option<Arc<Index>>> {
    if kept < INDEX_THRESHOLD {
        return Ok(None);
    }
    let Some(size) = index_size(kept) else {
        return ctx.fail(ErrorKind::Memory, "hash index size overflow");
    };
    let mut index = Index::new(ctx, size)?;
    let writable = Arc::get_mut(&mut index).ok_or(crate::checked::violation(
        "new hash index must be uniquely owned",
    ))?;
    let mut pos = 0;
    for (i, (key, _)) in entries.iter().enumerate() {
        if !keep(i)? {
            continue;
        }
        let hash = hash_key(ctx, key.require_bytes()?)?;
        let slot = writable.vacant(ctx, hash)?;
        *writable.buckets.at_mut(slot)? = pos;
        pos += 1;
    }
    Ok(Some(index))
}

fn hash_bytes_unchecked(key: &[u8]) -> usize {
    let mut hasher = DefaultHasher::new();
    hasher.write(key);
    crate::numeric::hash_word(hasher.finish())
}

fn index_size(len: usize) -> Option<usize> {
    len.checked_mul(2)
        .and_then(usize::checked_next_power_of_two)
}

fn hash_key(ctx: &mut CallContext, key: &[u8]) -> Result<usize> {
    // Deterministic hashing keeps work counters reproducible. Every collision probe and
    // byte comparison is charged, so colliding keys cannot bypass execution limits.
    let mut hasher = DefaultHasher::new();
    for chunk in key.chunks(CHUNK) {
        ctx.work_bytes(chunk.len())?;
        hasher.write(chunk);
    }
    Ok(crate::numeric::hash_word(hasher.finish()))
}

/// Returns a hash's value nesting depth and how many values sit at that
/// maximum, charging one step per entry (optionally including `except`), as
/// the walks it replaces did. `except` excludes an entry being replaced or
/// removed, whose old value must not count toward the maximum.
fn values_depth(
    ctx: &mut CallContext,
    entries: &[(Value, Value)],
    except: Option<usize>,
    charge_except: bool,
) -> Result<(usize, usize, Summary)> {
    let mut summary = Summary::PLAIN;
    let mut depth = 1;
    let mut at_max = 0;
    for (i, (_, value)) in entries.iter().enumerate() {
        let skipped = Some(i) == except;
        if !skipped || charge_except {
            ctx.charge(1)?;
        }
        if skipped {
            continue;
        }
        summary = summary.including(value);
        let child = value.depth() + 1;
        if child > depth {
            depth = child;
            at_max = 1;
        } else if child == depth && depth > 1 {
            at_max += 1;
        }
    }
    Ok((depth, at_max, summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, numeric::to_i64};

    #[test]
    fn collisions_preserve_keys_and_consume_work() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut keys = Vec::new();
        for n in 0..100_000 {
            let key = format!("collision-{n}");
            let mut hasher = DefaultHasher::new();
            hasher.write(key.as_bytes());
            if hasher.finish() & 511 == 0 {
                keys.push(key);
                if keys.len() == 101 {
                    break;
                }
            }
        }
        assert_eq!(keys.len(), 101);
        let mut hash = Hash::empty();
        for (i, key) in keys[..100].iter().enumerate() {
            let key = ctx.bytes(key.as_bytes()).unwrap();
            hash.insert(&mut ctx, key, Value::int(to_i64(i))).unwrap();
        }
        for (i, key) in keys[..100].iter().enumerate() {
            assert_eq!(hash.find(&mut ctx, key.as_bytes()).unwrap(), Some(i));
        }
        assert_eq!(hash.find(&mut ctx, keys[100].as_bytes()).unwrap(), None);

        for i in (0..100).step_by(2) {
            let index = hash.find(&mut ctx, keys[i].as_bytes()).unwrap().unwrap();
            assert_eq!(
                hash.remove(&mut ctx, index).unwrap().as_int(),
                Some(to_i64(i))
            );
        }
        for (i, key) in keys[..100].iter().enumerate() {
            let expected = (i % 2 == 1).then_some(i / 2);
            assert_eq!(hash.find(&mut ctx, key.as_bytes()).unwrap(), expected);
        }

        let used = ctx.stats().steps;
        ctx.options.limits.steps = Some(used + 32);
        assert_eq!(
            hash.find(&mut ctx, keys[100].as_bytes()).unwrap_err().kind,
            ErrorKind::Steps
        );
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
        drop(hash);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn deletion_repairs_wrapped_clusters_and_preserves_order() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut hash = Hash::empty();
        // Mixed home buckets in one cluster across the end of the table.
        let mut keys = std::collections::VecDeque::new();
        let mut candidates = (0..).map(|i| format!("key-{i}"));
        for home in [62, 63, 62, 0, 63, 1].into_iter().cycle().take(30) {
            let key = candidates
                .find(|key| hash_key(&mut ctx, key.as_bytes()).unwrap() & 63 == home)
                .unwrap();
            let name = ctx.bytes(key.as_bytes()).unwrap();
            hash.insert(&mut ctx, name, Value::int(to_i64(keys.len())))
                .unwrap();
            keys.push_back(key);
        }
        let table = Arc::as_ptr(hash.index.as_ref().unwrap());
        for i in [0, 3, 6, 2, 4, 5, 0, 1, 9, 5, 0, 4] {
            let removed = keys.remove(i).unwrap();
            hash.remove(&mut ctx, i).unwrap();
            assert_eq!(Arc::as_ptr(hash.index.as_ref().unwrap()), table);
            assert_eq!(hash.find(&mut ctx, removed.as_bytes()).unwrap(), None);
            for (index, key) in keys.iter().enumerate() {
                assert_eq!(hash.find(&mut ctx, key.as_bytes()).unwrap(), Some(index));
            }
        }
        for i in 0..50 {
            let key = format!("new-{i}");
            let name = ctx.bytes(key.as_bytes()).unwrap();
            hash.insert(&mut ctx, name, Value::int(i)).unwrap();
            keys.push_back(key);
        }
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(hash.find(&mut ctx, key.as_bytes()).unwrap(), Some(index));
        }
    }

    #[test]
    fn deletion_rescans_depth_only_when_the_last_deepest_value_leaves() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut hash = Hash::empty();
        let nested = ctx.array(&[Value::int(3)]).unwrap();
        for (key, value) in [("a", nested.clone()), ("b", Value::int(1)), ("c", nested)] {
            let name = ctx.bytes(key.as_bytes()).unwrap();
            hash.insert(&mut ctx, name, value).unwrap();
        }
        assert_eq!((hash.depth, hash.at_max), (2, 2));
        hash.remove(&mut ctx, 0).unwrap();
        assert_eq!((hash.depth, hash.at_max), (2, 1));
        hash.remove(&mut ctx, 1).unwrap();
        assert_eq!((hash.depth, hash.at_max), (1, 0));
    }

    #[test]
    fn batched_removal_compacts_once_and_rebuilds_the_index_once() {
        let batched = |keys: &[&str]| -> (u64, Hash) {
            let mut ctx = CallContext::new(CallOptions::default());
            let mut hash = Hash::empty();
            for (i, key) in keys.iter().enumerate() {
                let key = ctx.bytes(key.as_bytes()).unwrap();
                hash.insert(&mut ctx, key, Value::int(to_i64(i))).unwrap();
            }
            let indices: Vec<usize> = keys
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 0)
                .map(|(i, _)| i)
                .collect();
            let before = ctx.stats().steps;
            hash.remove_keys(&mut ctx, Buffer::untracked(indices))
                .unwrap();
            (ctx.stats().steps - before, hash)
        };
        let singles = |keys: &[&str]| -> (u64, Hash) {
            let mut ctx = CallContext::new(CallOptions::default());
            let mut hash = Hash::empty();
            for (i, key) in keys.iter().enumerate() {
                let key = ctx.bytes(key.as_bytes()).unwrap();
                hash.insert(&mut ctx, key, Value::int(to_i64(i))).unwrap();
            }
            let before = ctx.stats().steps;
            for (i, key) in keys.iter().enumerate().filter(|(i, _)| i % 2 == 0) {
                let index = hash.find(&mut ctx, key.as_bytes()).unwrap().unwrap();
                let removed = hash.remove(&mut ctx, index).unwrap();
                assert_eq!(removed.as_int(), Some(to_i64(i)));
            }
            (ctx.stats().steps - before, hash)
        };
        let keys: Vec<String> = (0..40).map(|i| format!("k{i}")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let (batched_steps, batched_hash) = batched(&keys);
        let (single_steps, single_hash) = singles(&keys);
        // The batch must charge strictly less than one-at-a-time removal,
        // which shifts the buffer and updates the index per key.
        assert!(
            batched_steps < single_steps,
            "{batched_steps} !< {single_steps}"
        );
        let mut ctx = CallContext::new(CallOptions::default());
        // Both orders keep exactly the odd keys, in order, with a working index.
        assert_eq!(batched_hash.buffer.data.len(), 20);
        assert_eq!(single_hash.buffer.data.len(), 20);
        for (i, key) in keys.iter().enumerate() {
            let expected = if i % 2 == 1 { Some(i / 2) } else { None };
            assert_eq!(
                batched_hash.find(&mut ctx, key.as_bytes()).unwrap(),
                expected
            );
        }
        for (i, key) in keys.iter().enumerate() {
            let expected = if i % 2 == 1 { Some(i / 2) } else { None };
            assert_eq!(
                single_hash.find(&mut ctx, key.as_bytes()).unwrap(),
                expected
            );
        }
        // The rebuilt index stays correct for new inserts.
        let key = ctx.bytes(b"new").unwrap();
        let mut hash = batched_hash;
        hash.insert(&mut ctx, key, Value::int(40)).unwrap();
        assert_eq!(hash.find(&mut ctx, b"new").unwrap(), Some(20));
        assert_eq!(hash.buffer.data.len(), 21);
    }

    #[test]
    fn batched_removal_recovers_depth_when_the_deepest_entries_leave() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut hash = Hash::empty();
        for i in 0..20 {
            let key = ctx.bytes(format!("k{i}").as_bytes()).unwrap();
            hash.insert(&mut ctx, key, Value::int(i)).unwrap();
        }
        let mut nested = Value::int(0);
        for _ in 0..64 {
            nested = Value::array(vec![nested]);
        }
        let key = ctx.bytes(b"deep").unwrap();
        hash.insert(&mut ctx, key, nested).unwrap();
        assert!(hash.depth > 64);
        // Removing every scalar entry keeps the deep one, so the depth stays.
        let scalars: Vec<usize> = (0..20).collect();
        hash.remove_keys(&mut ctx, Buffer::untracked(scalars))
            .unwrap();
        assert!(hash.depth > 64);
        // Removing the deep entry recovers a depth of one for the empty hash.
        let deep = hash.find(&mut ctx, b"deep").unwrap().unwrap();
        hash.remove_keys(&mut ctx, Buffer::untracked(vec![deep]))
            .unwrap();
        assert_eq!(hash.depth, 1);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn index_capacity_is_reserved_before_allocation() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut hash = Hash::empty();
        for i in 0..15 {
            let key = ctx.bytes(format!("k{i}").as_bytes()).unwrap();
            hash.insert(&mut ctx, key, Value::int(i)).unwrap();
        }
        let key = ctx.bytes(b"new").unwrap();
        let used = ctx.stats().retained_memory_bytes;
        let index_bytes = size_of::<Index>() + 2 * size_of::<usize>() + 32 * size_of::<usize>();
        ctx.options.limits.memory_bytes = Some(used + index_bytes - 1);
        assert_eq!(
            hash.insert(&mut ctx, key.clone(), Value::nil())
                .unwrap_err()
                .kind,
            ErrorKind::Memory
        );
        assert_eq!(hash.buffer.data.len(), 15);
        assert!(hash.index.is_none());
        assert_eq!(ctx.stats().retained_memory_bytes, used);
        drop(key);
        drop(hash);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn long_keys_observe_work_limits_and_cancellation() {
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.steps = Some(128);
        assert_eq!(
            hash_key(&mut ctx, &[b'x'; CHUNK * 8]).unwrap_err().kind,
            ErrorKind::Steps
        );
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.cancellation().cancel();
        assert_eq!(
            hash_key(&mut ctx, &[b'x'; CHUNK * 8]).unwrap_err().kind,
            ErrorKind::Cancelled
        );
    }

    #[test]
    fn imported_indexes_have_independent_lifetimes() {
        let input = Value::hash(
            (0..128)
                .map(|i| (format!("k{i}").into_bytes(), Value::int(i)))
                .collect(),
        );
        let mut first = CallContext::new(CallOptions::default());
        let mut second = CallContext::new(CallOptions::default());
        let a = first.import(&input).unwrap();
        let b = second.import(&a).unwrap();
        let used = second.stats().retained_memory_bytes;
        let alias = second.import(&b).unwrap();
        assert_eq!(second.stats().retained_memory_bytes, used);
        drop(a);
        assert_eq!(first.stats().retained_memory_bytes, 0);
        assert_eq!(second.stats().retained_memory_bytes, used);
        drop(b);
        assert_eq!(second.stats().retained_memory_bytes, used);
        drop(alias);
        assert_eq!(second.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn from_distinct_preserves_order_depth_and_indexing() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut small_buf = Buffer::with_capacity(&mut ctx, 3).unwrap();
        for (k, v) in [
            ("id", Value::int(1)),
            ("nested", Value::array(vec![Value::int(2)])),
            ("label", ctx.bytes(b"ok").unwrap()),
        ] {
            let key = ctx.bytes(k.as_bytes()).unwrap();
            small_buf.data.push((key, v));
        }
        let small = Hash::from_distinct(&mut ctx, small_buf, 3, 1, Summary::PLAIN).unwrap();
        assert!(small.index.is_none());
        assert_eq!(small.depth, 3);
        assert_eq!(small.at_max, 1);
        assert_eq!(small.find(&mut ctx, b"nested").unwrap(), Some(1));
        drop(small);

        let mut large_buf = Buffer::with_capacity(&mut ctx, INDEX_THRESHOLD + 4).unwrap();
        for i in 0..(INDEX_THRESHOLD + 4) {
            let key = ctx
                .bytes(format!("long_shared_key_{i:02}").as_bytes())
                .unwrap();
            large_buf.data.push((key, Value::int(to_i64(i))));
        }
        let large = Hash::from_distinct(&mut ctx, large_buf, 1, 0, Summary::PLAIN).unwrap();
        assert!(large.index.is_some());
        for i in 0..(INDEX_THRESHOLD + 4) {
            let key = format!("long_shared_key_{i:02}");
            assert_eq!(large.find(&mut ctx, key.as_bytes()).unwrap(), Some(i));
        }
        drop(large);

        let mut deep_buf = Buffer::with_capacity(&mut ctx, 1).unwrap();
        let key = ctx.bytes(b"deep").unwrap();
        deep_buf.data.push((key, Value::nil()));
        assert_eq!(
            Hash::from_distinct(&mut ctx, deep_buf, MAX_VALUE_DEPTH + 1, 1, Summary::PLAIN)
                .unwrap_err()
                .kind,
            ErrorKind::Recursion
        );
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn shrink_hysteresis_avoids_thrashing_on_alternating_insert_and_delete() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut hash = Hash::empty();
        let mut keys: Vec<String> = Vec::new();
        for i in 0..64 {
            let name = format!("k{i}");
            let key = ctx.bytes(name.as_bytes()).unwrap();
            hash.insert(&mut ctx, key, Value::int(i)).unwrap();
            keys.push(name);
        }
        // One more insert doubles buffer capacity from 64 to 128.
        let extra = ctx.bytes(b"k64").unwrap();
        hash.insert(&mut ctx, extra, Value::int(64)).unwrap();
        keys.push("k64".to_owned());
        assert_eq!(hash.buffer.data.capacity(), 128);
        let ptr_after_grow = hash.buffer.data.as_ptr();

        // Alternating insert + delete + delete drains from 65 down to 32 with no buffer realloc.
        let mut next_id = 65i64;
        while hash.buffer.data.len() > 32 {
            let name = format!("k{next_id}");
            let key = ctx.bytes(name.as_bytes()).unwrap();
            hash.insert(&mut ctx, key, Value::int(next_id)).unwrap();
            keys.push(name);
            next_id += 1;
            for _ in 0..2 {
                let last = hash.buffer.data.len() - 1;
                hash.remove(&mut ctx, last).unwrap();
                keys.pop();
            }
            assert_eq!(hash.buffer.data.as_ptr(), ptr_after_grow);
        }
        assert_eq!(hash.buffer.data.len(), 32);
        assert_eq!(hash.buffer.data.capacity(), 128);

        // Dropping to 31 crosses len < cap / 4 (31 < 32) and shrinks storage.
        hash.remove(&mut ctx, 31).unwrap();
        keys.pop();
        assert_eq!(hash.buffer.data.len(), 31);
        assert_eq!(hash.buffer.data.capacity(), 31);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(hash.find(&mut ctx, key.as_bytes()).unwrap(), Some(i));
        }
        drop(hash);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
