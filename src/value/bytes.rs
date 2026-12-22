use crate::{
    CallContext, ErrorKind, Result,
    budget::{Buffer, CHUNK, Charge, Memory},
};
use std::{
    ops::Deref,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
};

/// A byte-aligned payload leaves one byte for Kind's discriminant. The full
/// inline variant uses its own tag so all fourteen bytes can hold arbitrary data.
#[derive(Clone)]
pub(crate) struct Bytes(Repr);

#[derive(Clone)]
enum Repr {
    Short { len: u8, data: [u8; 13] },
    Full([u8; 14]),
    Compact(PackedArc<Compact>, Origin),
    Owned(PackedArc<Owned>, Bounds),
    Shared(PackedArc<Shared>, Bounds),
}

/// The six bytes beside the handle hold two absolute byte offsets. A view
/// keeps the original allocation alive directly, even for a slice of a slice.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Bounds {
    start: [u8; 3],
    end: [u8; 3],
}

impl Bounds {
    const FULL: Self = Self {
        start: [0; 3],
        end: [0; 3],
    };

    fn new(start: usize, end: usize) -> Option<Self> {
        fn pack(offset: usize) -> Option<[u8; 3]> {
            let [a, b, c, 0] = u32::try_from(offset).ok()?.to_le_bytes() else {
                return None;
            };
            Some([a, b, c])
        }
        Some(Self {
            start: pack(start)?,
            end: pack(end)?,
        })
    }

    fn unpack([a, b, c]: [u8; 3]) -> usize {
        u32::from_le_bytes([a, b, c, 0]) as usize
    }

    #[inline]
    fn data(self, bytes: &[u8]) -> &[u8] {
        if self.end == [0; 3] {
            return bytes;
        }
        self.part(bytes)
    }

    #[cold]
    #[inline(never)]
    fn part(self, bytes: &[u8]) -> &[u8] {
        bytes
            .get(Self::unpack(self.start)..Self::unpack(self.end))
            .unwrap_or_default()
    }
}

/// One Arc ownership pointer. Only the slot is unaligned. Copy the pointer
/// out by value before accessing the naturally aligned allocation.
#[repr(C, packed)]
struct PackedArc<T>(*const T);

impl<T> PackedArc<T> {
    fn new(value: T) -> Self {
        Self(Arc::into_raw(Arc::new(value)))
    }

    fn from_arc(arc: Arc<T>) -> Self {
        Self(Arc::into_raw(arc))
    }

    fn into_arc(mut self) -> Arc<T> {
        let raw = self.0;
        self.0 = std::ptr::null();
        // SAFETY: `self` owned one strong reference created by `Arc::into_raw`,
        // and nulling `self.0` tells `Drop` that ownership was transferred out.
        unsafe { Arc::from_raw(raw) }
    }

    fn strong_count(&self) -> usize {
        // SAFETY: self owns one strong reference. Reading the count cannot
        // unwind, and into_raw returns that same reference to this handle.
        let arc = unsafe { Arc::from_raw(self.0) };
        let count = Arc::strong_count(&arc);
        let returned = Arc::into_raw(arc);
        debug_assert!(std::ptr::eq(returned, self.0));
        count
    }
}

impl<T> Deref for PackedArc<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: self keeps the Arc allocation alive throughout this borrow.
        unsafe { &*self.0 }
    }
}

impl<T> Clone for PackedArc<T> {
    fn clone(&self) -> Self {
        // SAFETY: self owns a live Arc reference, the copy owns the increment.
        unsafe { Arc::increment_strong_count(self.0) };
        Self(self.0)
    }
}

impl<T> Drop for PackedArc<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: consume the single strong reference this slot owns.
            drop(unsafe { Arc::from_raw(self.0) });
        }
    }
}

// SAFETY: accesses have the same ownership and synchronization as Arc<T>.
unsafe impl<T: Send + Sync> Send for PackedArc<T> {}
// SAFETY: shared handles expose only shared borrows and atomic Arc operations.
unsafe impl<T: Send + Sync> Sync for PackedArc<T> {}

/// Fits in a 48-byte Arc allocation on 64-bit hosts. Copies across budgets
/// are bounded, so this needs neither a vector nor promotion headroom.
struct Compact {
    owner: Option<Arc<Memory>>,
    runes: AtomicU8,
    len: u8,
    data: [u8; Compact::CAPACITY],
}

/// Keep imported operands on the copying append path, with its prefix work charge.
#[derive(Clone, Copy)]
enum Origin {
    Local,
    Imported,
}

impl Compact {
    const CAPACITY: usize = 22;
    const STORAGE: usize = size_of::<Self>() + 2 * size_of::<usize>();
    const INVALID: u8 = 1 << 7;

    fn new(input: &[u8], charge: Option<Charge>) -> Self {
        debug_assert!((Bytes::INLINE_CAPACITY + 1..=Self::CAPACITY).contains(&input.len()));
        let mut data = [0; Self::CAPACITY];
        let mut len = 0;
        for (slot, &byte) in data.iter_mut().zip(input) {
            *slot = byte;
            len += 1;
        }
        Self {
            owner: charge.map(|c| c.into_owner(Self::STORAGE)),
            runes: AtomicU8::new(0),
            len,
            data,
        }
    }

    fn data(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or_default()
    }

    fn runes(&self, ctx: &mut CallContext) -> Result<(usize, bool)> {
        let state = self.runes.load(Ordering::Relaxed);
        if state != 0 {
            return Ok((
                usize::from(state & !Self::INVALID),
                state & Self::INVALID == 0,
            ));
        }
        let (count, valid) = crate::ops::runes(ctx, self.data())?;
        if let Ok(n) = u8::try_from(count) {
            let state = n | if valid { 0 } else { Self::INVALID };
            self.runes.store(state, Ordering::Relaxed);
        }
        Ok((count, valid))
    }
}

impl Drop for Compact {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.release(Self::STORAGE);
        }
    }
}

#[derive(Debug)]
struct Owned {
    data: Data,
    owner: Option<Arc<Memory>>,
    runes: AtomicUsize,
}

/// The allocation behind bytes that have crossed budgets.
#[allow(
    clippy::rc_buffer,
    reason = "Data::shared moves the existing Vec in where Arc<[u8]> would copy it, and budgets charge its capacity"
)]
type SharedBuffer = Arc<Vec<u8>>;

#[derive(Debug)]
struct Shared {
    data: SharedBuffer,
    owner: Option<Arc<Memory>>,
    runes: AtomicUsize,
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.release(self.data.capacity() + Bytes::header_bytes());
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.release(self.data.capacity() + Bytes::shared_header_bytes());
        }
    }
}

impl Bytes {
    const INVALID: usize = 1 << (usize::BITS - 1);

    fn cache(&self) -> Option<(&AtomicUsize, usize)> {
        match &self.0 {
            Repr::Owned(bytes, _) => Some((&bytes.runes, bytes.data.len())),
            Repr::Shared(bytes, _) => Some((&bytes.runes, bytes.data.len())),
            _ => None,
        }
    }

    pub(crate) fn known_ascii(&self) -> bool {
        if let Repr::Compact(bytes, _) = &self.0 {
            return bytes.runes.load(Ordering::Relaxed) == bytes.len;
        }
        self.cache()
            .is_some_and(|(cache, len)| cache.load(Ordering::Relaxed) == len)
    }

    pub(crate) fn rune_offset(&self, ctx: &mut CallContext, count: usize) -> Result<usize> {
        let text = self.data();
        if self.known_ascii()
            || (count >= crate::budget::BYTES_PER_STEP && self.runes(ctx)? == (text.len(), true))
        {
            return Ok(count.min(text.len()));
        }
        crate::sequence::rune_offset(ctx, text, count)
    }

    pub(crate) fn runes(&self, ctx: &mut CallContext) -> Result<(usize, bool)> {
        if let Repr::Compact(bytes, _) = &self.0 {
            return bytes.runes(ctx);
        }
        let data = self.data();
        let Some((cache, len)) = self.cache() else {
            return crate::ops::runes(ctx, data);
        };
        let state = cache.load(Ordering::Relaxed);
        if state == len {
            return Ok((data.len(), true));
        }
        if data.len() != len {
            return crate::ops::runes(ctx, data);
        }
        if state != 0 {
            return Ok((state & !Self::INVALID, state & Self::INVALID == 0));
        }
        let (count, valid) = crate::ops::runes(ctx, data)?;
        cache.store(
            if valid { count } else { count | Self::INVALID },
            Ordering::Relaxed,
        );
        Ok((count, valid))
    }

    pub(crate) const INLINE_CAPACITY: usize = 14;

    #[inline]
    pub(crate) fn inline(bytes: &[u8]) -> Option<Self> {
        let repr = match bytes.len() {
            0..=13 => {
                let mut data = [0; 13];
                for (slot, &byte) in data.iter_mut().zip(bytes) {
                    *slot = byte;
                }
                Repr::Short {
                    len: u8::try_from(bytes.len()).ok()?,
                    data,
                }
            }
            14 => Repr::Full(bytes.try_into().ok()?),
            _ => return None,
        };
        Some(Self(repr))
    }

    pub(crate) fn is_inline(&self) -> bool {
        matches!(self.0, Repr::Short { .. } | Repr::Full(_))
    }

    #[inline]
    pub(crate) fn same_storage(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Compact(a, _), Repr::Compact(b, _)) => a.0 == b.0,
            (Repr::Owned(a, x), Repr::Owned(b, y)) => a.0 == b.0 && x == y,
            (Repr::Shared(a, x), Repr::Shared(b, y)) => a.0 == b.0 && x == y,
            _ => self.is_inline() && other.is_inline() && self.data() == other.data(),
        }
    }

    /// Short values have zero-filled tails, so equal-length keys can compare
    /// their complete slots without scanning dynamically sized slices.
    #[inline]
    pub(crate) fn equal(&self, ctx: &mut CallContext, other: &Self) -> Result<bool> {
        match (&self.0, &other.0) {
            (
                Repr::Short { len: a, data: left },
                Repr::Short {
                    len: b,
                    data: right,
                },
            ) => {
                if a != b {
                    return Ok(false);
                }
                if *a != 0 {
                    ctx.work_bytes(usize::from(*a))?;
                }
                Ok(left == right)
            }
            (Repr::Full(left), Repr::Full(right)) => {
                ctx.work_bytes(Self::INLINE_CAPACITY)?;
                Ok(left == right)
            }
            _ if self.is_inline() || other.is_inline() => Ok(false),
            _ => crate::bytes::bytes_equal(ctx, self.data(), other.data()),
        }
    }

    /// Inline short-key comparison for linear hash scans where the loop
    /// benefits from keeping `charge` and `checkpoint` inline without hoisting
    /// heap-comparison state.
    #[inline(always)]
    pub(crate) fn equal_inline(&self, ctx: &mut CallContext, other: &Self) -> Result<bool> {
        match (&self.0, &other.0) {
            (
                Repr::Short { len: a, data: left },
                Repr::Short {
                    len: b,
                    data: right,
                },
            ) => {
                if a != b {
                    return Ok(false);
                }
                if *a != 0 {
                    ctx.charge(1)?;
                    ctx.checkpoint()?;
                }
                Ok(left == right)
            }
            (Repr::Full(left), Repr::Full(right)) => {
                ctx.work_bytes(Self::INLINE_CAPACITY)?;
                Ok(left == right)
            }
            _ if self.is_inline() || other.is_inline() => Ok(false),
            _ => self.equal_heap(ctx, other),
        }
    }

    #[inline(never)]
    fn equal_heap(&self, ctx: &mut CallContext, other: &Self) -> Result<bool> {
        crate::bytes::bytes_equal(ctx, self.data(), other.data())
    }

    pub(crate) fn strong_count(&self) -> Option<usize> {
        match &self.0 {
            Repr::Compact(bytes, _) => Some(bytes.strong_count()),
            Repr::Owned(bytes, _) => Some(bytes.strong_count()),
            Repr::Shared(bytes, _) => Some(bytes.strong_count()),
            _ => None,
        }
    }

    pub(crate) fn storage_bytes(length: usize) -> usize {
        if length <= Self::INLINE_CAPACITY {
            0
        } else if length <= Compact::CAPACITY {
            Compact::STORAGE
        } else {
            length.saturating_add(Self::header_bytes())
        }
    }

    /// Peak storage for a result assembled in an exact-capacity scratch buffer.
    pub(crate) fn buffered_bytes(length: usize) -> usize {
        if length <= Compact::CAPACITY {
            Self::storage_bytes(length) + length
        } else {
            Self::storage_bytes(length)
        }
    }

    pub(crate) fn header_bytes() -> usize {
        // Reserve promotion up front: a host can share a result after its
        // creating call has ended, without access to that call's limits.
        size_of::<Owned>() + size_of::<Vec<u8>>() + 4 * size_of::<usize>()
    }

    pub(crate) fn shared_header_bytes() -> usize {
        size_of::<Shared>() + size_of::<Vec<u8>>() + 4 * size_of::<usize>()
    }

    fn compact(data: &[u8], charge: Option<Charge>, origin: Origin) -> Self {
        Self(Repr::Compact(
            PackedArc::new(Compact::new(data, charge)),
            origin,
        ))
    }

    /// Finishes an already metered scratch slice without allocating a vector.
    #[inline(always)]
    pub(crate) fn small(ctx: &mut CallContext, data: &[u8]) -> Result<Option<Self>> {
        Self::small_value(ctx, data, false)
    }

    /// Copies a short token directly from its source, charging the copy once.
    #[inline(always)]
    pub(crate) fn copy_small(ctx: &mut CallContext, data: &[u8]) -> Result<Option<Self>> {
        Self::small_value(ctx, data, true)
    }

    // Finish the charge in each arm so inline tokens never need the drop
    // path for a partially constructed heap value on quota failure.
    #[inline(always)]
    fn small_value(ctx: &mut CallContext, data: &[u8], charge_copy: bool) -> Result<Option<Self>> {
        if let Some(inline) = Self::inline(data) {
            ctx.checkpoint()?;
            if charge_copy {
                ctx.work_bytes(data.len())?;
            }
            return Ok(Some(inline));
        }
        if data.len() <= Compact::CAPACITY {
            let charge = ctx.reserve(Compact::STORAGE)?;
            if charge_copy {
                ctx.work_bytes(data.len())?;
            }
            return Ok(Some(Self::compact(data, charge, Origin::Local)));
        }
        Ok(None)
    }

    pub(super) fn new(ctx: &mut CallContext, buffer: Buffer<u8>) -> Result<Self> {
        if let Some(value) = Self::small(ctx, &buffer.data)? {
            return Ok(value);
        }
        let header = ctx.reserve(Self::header_bytes())?;
        let (data, storage) = buffer.into_parts();
        Ok(Self::from_parts(data, storage, header))
    }

    #[inline]
    pub(crate) fn from_parts(
        data: Vec<u8>,
        mut storage: Option<Charge>,
        header: Option<Charge>,
    ) -> Self {
        debug_assert!(data.len() > Self::INLINE_CAPACITY);
        Charge::merge(&mut storage, header);
        Self(Repr::Owned(
            PackedArc::new(Owned {
                owner: storage
                    .map(|charge| charge.into_owner(data.capacity() + Self::header_bytes())),
                runes: AtomicUsize::new(0),
                data: Data::new(data),
            }),
            Bounds::FULL,
        ))
    }

    pub(crate) fn shared_from_parts(
        data: Vec<u8>,
        mut storage: Option<Charge>,
        header: Option<Charge>,
    ) -> Self {
        debug_assert!(data.len() > Self::INLINE_CAPACITY);
        Charge::merge(&mut storage, header);
        Self(Repr::Shared(
            PackedArc::new(Shared {
                owner: storage
                    .map(|charge| charge.into_owner(data.capacity() + Self::shared_header_bytes())),
                runes: AtomicUsize::new(0),
                data: Arc::new(data),
            }),
            Bounds::FULL,
        ))
    }

    pub(super) fn from_slice(data: &[u8]) -> Self {
        Self::inline(data).unwrap_or_else(|| {
            if data.len() <= Compact::CAPACITY {
                Self::compact(data, None, Origin::Imported)
            } else {
                Self::shared_from_parts(data.to_vec(), None, None)
            }
        })
    }

    pub(super) fn untracked(data: Vec<u8>) -> Self {
        if data.len() <= Compact::CAPACITY {
            Self::from_slice(&data)
        } else {
            Self::shared_from_parts(data, None, None)
        }
    }

    #[inline(always)]
    pub(crate) fn data(&self) -> &[u8] {
        match &self.0 {
            Repr::Short { len, data } => data.get(..usize::from(*len)).unwrap_or_default(),
            Repr::Full(data) => data,
            _ => self.heap_data(),
        }
    }

    #[inline(never)]
    fn heap_data(&self) -> &[u8] {
        match &self.0 {
            Repr::Compact(bytes, _) => bytes.data(),
            Repr::Owned(bytes, bounds) => bounds.data(&bytes.data),
            Repr::Shared(bytes, bounds) => bounds.data(&bytes.data),
            _ => &[],
        }
    }

    /// Shares large windows within one execution. Charge the backing allocation
    /// once and bound retention by its actual capacity, including spare space.
    pub(crate) fn view(&self, ctx: &CallContext, start: usize, end: usize) -> Option<Self> {
        let len = end.checked_sub(start)?;
        if len < CHUNK || end > self.data().len() || !self.owned_by(ctx) {
            return None;
        }
        let base = match &self.0 {
            Repr::Owned(_, bounds) | Repr::Shared(_, bounds) => Bounds::unpack(bounds.start),
            _ => 0,
        };
        let bounds = Bounds::new(base.checked_add(start)?, base.checked_add(end)?)?;
        // Allow a short inline delimiter between two halves of a string.
        let limit = len.saturating_mul(2).saturating_add(Self::INLINE_CAPACITY);
        match &self.0 {
            Repr::Owned(bytes, _) if bytes.data.capacity() <= limit => {
                Some(Self(Repr::Owned(bytes.clone(), bounds)))
            }
            Repr::Shared(bytes, _) if bytes.data.capacity() <= limit => {
                Some(Self(Repr::Shared(bytes.clone(), bounds)))
            }
            _ => None,
        }
    }

    pub(super) fn compiler_constant(&self) -> Self {
        if self.owner().is_none() {
            return self.clone();
        }
        self.share(None)
    }

    pub(super) fn owned_by(&self, ctx: &CallContext) -> bool {
        self.owner().is_some_and(|owner| ctx.owns_memory(owner))
    }

    pub(super) fn owner(&self) -> Option<&Arc<Memory>> {
        match &self.0 {
            Repr::Compact(bytes, _) => bytes.owner.as_ref(),
            Repr::Owned(bytes, _) => bytes.owner.as_ref(),
            Repr::Shared(bytes, _) => bytes.owner.as_ref(),
            _ => None,
        }
    }

    fn share(&self, charge: Option<Charge>) -> Self {
        let (data, bounds) = match &self.0 {
            Repr::Compact(bytes, _) => {
                return Self::compact(bytes.data(), charge, Origin::Imported);
            }
            Repr::Owned(bytes, bounds) => (bytes.data.shared(), *bounds),
            Repr::Shared(bytes, bounds) => (bytes.data.clone(), *bounds),
            _ => return self.clone(),
        };
        Self(Repr::Shared(
            PackedArc::new(Shared {
                owner: charge
                    .map(|charge| charge.into_owner(data.capacity() + Self::shared_header_bytes())),
                runes: AtomicUsize::new(0),
                data,
            }),
            bounds,
        ))
    }

    /// Imports into an independent budget. Copy compact payloads and share large buffers.
    #[inline]
    pub(crate) fn import(ctx: &mut CallContext, bytes: &Self) -> Result<Self> {
        if bytes.is_inline() || bytes.owned_by(ctx) {
            return Ok(bytes.clone());
        }
        let capacity = match &bytes.0 {
            Repr::Compact(..) => return Ok(bytes.share(ctx.reserve(Compact::STORAGE)?)),
            Repr::Shared(data, Bounds::FULL) if data.data.len() <= Compact::CAPACITY => {
                return Ok(Self::compact(
                    &data.data,
                    ctx.reserve(Compact::STORAGE)?,
                    Origin::Imported,
                ));
            }
            Repr::Owned(bytes, Bounds::FULL) => bytes.data.capacity(),
            Repr::Shared(bytes, Bounds::FULL) => bytes.data.capacity(),
            Repr::Owned(..) | Repr::Shared(..) => {
                // A new budget owns just the visible bytes, never a charge or
                // an otherwise unreachable prefix from the original execution.
                let data = bytes.data();
                let mut buffer = Buffer::with_capacity(ctx, data.len())?;
                buffer.extend(ctx, data)?;
                return Self::new(ctx, buffer);
            }
            _ => return Ok(bytes.clone()),
        };
        let mut storage = ctx.reserve(capacity)?;
        let header = ctx.reserve(Self::shared_header_bytes())?;
        Charge::merge(&mut storage, header);
        Ok(bytes.share(storage))
    }

    /// Appends `suffix` in place when this handle is the sole, unshared owner
    /// charged to `ctx`. Returns `Ok(false)` when copying is required and
    /// preserves the original bytes on error.
    pub(crate) fn try_append_in_place(
        &mut self,
        ctx: &mut CallContext,
        suffix: &[u8],
    ) -> Result<bool> {
        self.try_append_all_in_place(ctx, &[suffix])
    }

    /// Appends every suffix in `suffixes` onto this owned full buffer when
    /// uniquely held by `ctx`, avoiding reallocation and rolling back the
    /// length if step/cancellation checks fail mid-copy.
    pub(crate) fn try_append_all_in_place(
        &mut self,
        ctx: &mut CallContext,
        suffixes: &[&[u8]],
    ) -> Result<bool> {
        let repr = std::mem::replace(
            &mut self.0,
            Repr::Short {
                len: 0,
                data: [0; 13],
            },
        );
        if let Repr::Compact(packed, Origin::Local) = repr {
            let mut arc = packed.into_arc();
            let result = match Arc::get_mut(&mut arc) {
                Some(bytes)
                    if bytes
                        .owner
                        .as_ref()
                        .is_some_and(|owner| ctx.owns_memory(owner)) =>
                {
                    Self::append_compact(bytes, ctx, suffixes)
                }
                _ => {
                    self.0 = Repr::Compact(PackedArc::from_arc(arc), Origin::Local);
                    return Ok(false);
                }
            };
            self.0 = Repr::Compact(PackedArc::from_arc(arc), Origin::Local);
            if let Some(grown) = result? {
                *self = grown;
            }
            return Ok(true);
        }
        let Repr::Owned(packed, Bounds::FULL) = repr else {
            self.0 = repr;
            return Ok(false);
        };
        let mut arc = packed.into_arc();
        let result = match Arc::get_mut(&mut arc) {
            Some(owned)
                if owned.data.shared.get().is_none()
                    && owned
                        .owner
                        .as_ref()
                        .is_some_and(|owner| ctx.owns_memory(owner)) =>
            {
                Self::append_slices(owned, ctx, suffixes).map(|()| true)
            }
            _ => Ok(false),
        };
        self.0 = Repr::Owned(PackedArc::from_arc(arc), Bounds::FULL);
        result
    }

    fn appended_len(
        ctx: &mut CallContext,
        mut new_len: usize,
        suffixes: &[&[u8]],
    ) -> Result<usize> {
        for suffix in suffixes {
            let Some(sum) = new_len.checked_add(suffix.len()) else {
                return ctx.fail(ErrorKind::Memory, "concatenation size overflow");
            };
            new_len = sum;
        }
        Ok(new_len)
    }

    fn append_compact(
        bytes: &mut Compact,
        ctx: &mut CallContext,
        suffixes: &[&[u8]],
    ) -> Result<Option<Self>> {
        use crate::checked::Checked;

        let mut pos = usize::from(bytes.len);
        let len = Self::appended_len(ctx, pos, suffixes)?;
        if len > Compact::CAPACITY {
            // Start doubling from a power of two. Starting at the exact spill
            // length (often 24) can cost an extra resize on long append loops.
            let initial = Compact::CAPACITY.next_power_of_two();
            let capacity = if len < initial
                && ctx.options.limits.memory_bytes.is_none_or(|limit| {
                    limit.saturating_sub(ctx.memory_used()) >= initial + Self::header_bytes()
                }) {
                initial
            } else {
                len
            };
            let mut buffer = Buffer::with_capacity(ctx, capacity)?;
            // As with growing a Vec, only the suffix is new logical work.
            buffer.data.extend_from_slice(bytes.data());
            for suffix in suffixes {
                buffer.extend(ctx, suffix)?;
            }
            let grown = Self::new(ctx, buffer)?;
            if capacity > len {
                ctx.mark_grown_string();
            }
            return Ok(Some(grown));
        }
        if pos == len {
            ctx.checkpoint()?;
            return Ok(None);
        }
        // Publish the length and invalidate the cache only after all checks pass.
        for suffix in suffixes {
            if !suffix.is_empty() {
                ctx.work_bytes(suffix.len())?;
                let end = pos + suffix.len();
                for (slot, &byte) in bytes.data.span_mut(pos, end)?.iter_mut().zip(*suffix) {
                    *slot = byte;
                }
                pos = end;
            }
        }
        bytes.len = u8::try_from(len)
            .map_err(|_| crate::checked::violation("compact length must fit in a byte"))?;
        *bytes.runes.get_mut() = 0;
        Ok(None)
    }

    fn append_slices(owned: &mut Owned, ctx: &mut CallContext, suffixes: &[&[u8]]) -> Result<()> {
        let old_len = owned.data.original.len();
        let new_len = Self::appended_len(ctx, old_len, suffixes)?;
        if new_len == old_len {
            return ctx.checkpoint();
        }
        let mut old_cap = owned.data.original.capacity();
        if new_len > old_cap {
            if let Some(limit) = ctx.options.limits.memory_bytes {
                let headroom = limit.saturating_sub(ctx.memory_used());
                if new_len > headroom && old_cap > old_len {
                    Self::shrink_owned_to_exact(owned, ctx);
                    old_cap = owned.data.original.capacity();
                }
            }
            let mut target = new_len.max(old_cap.saturating_mul(2));
            if let Some(limit) = ctx.options.limits.memory_bytes {
                let headroom = limit.saturating_sub(ctx.memory_used());
                if target > headroom {
                    target = new_len + headroom.saturating_sub(new_len) / 2;
                }
            }
            let storage = ctx.reserve(target)?;
            if owned
                .data
                .original
                .try_reserve_exact(target - old_len)
                .is_err()
            {
                return ctx.fail(ErrorKind::Memory, "allocation failed");
            }
            let actual_cap = owned.data.original.capacity();
            if let Some(charge) = storage {
                charge.replace_capacity(old_cap, actual_cap);
            }
            if actual_cap > target {
                ctx.check_memory(0)?;
            }
        }
        for suffix in suffixes {
            for chunk in suffix.chunks(CHUNK) {
                if let Err(error) = ctx.work_bytes(chunk.len()) {
                    owned.data.original.truncate(old_len);
                    return Err(error);
                }
                owned.data.original.extend_from_slice(chunk);
            }
        }
        *owned.runes.get_mut() = 0;
        if owned.data.original.capacity() > owned.data.original.len() {
            ctx.mark_grown_string();
        }
        Ok(())
    }

    /// Shrinks a uniquely-owned buffer with spare capacity back to its exact
    /// byte length and releases its slack from the call's charge.
    pub(crate) fn shrink_to_exact(&mut self, ctx: &CallContext) {
        let Repr::Owned(bytes, Bounds::FULL) = &self.0 else {
            return;
        };
        if bytes.data.capacity() == bytes.data.len() {
            return;
        }
        let repr = std::mem::replace(
            &mut self.0,
            Repr::Short {
                len: 0,
                data: [0; 13],
            },
        );
        let Repr::Owned(packed, Bounds::FULL) = repr else {
            return;
        };
        let mut arc = packed.into_arc();
        if let Some(owned) = Arc::get_mut(&mut arc)
            && owned.data.shared.get().is_none()
            && owned
                .owner
                .as_ref()
                .is_some_and(|owner| ctx.owns_memory(owner))
        {
            Self::shrink_owned_to_exact(owned, ctx);
        }
        self.0 = Repr::Owned(PackedArc::from_arc(arc), Bounds::FULL);
    }

    fn shrink_owned_to_exact(owned: &mut Owned, ctx: &CallContext) {
        let old_cap = owned.data.original.capacity();
        let len = owned.data.original.len();
        if old_cap > len
            && let Some(temporary) = ctx.reserve_cleanup(len)
        {
            owned.data.original.shrink_to_fit();
            let new_cap = owned.data.original.capacity();
            if let Some(owner) = &owned.owner
                && let Some(freed) = old_cap.checked_sub(new_cap)
                && freed > 0
            {
                owner.release(freed);
            }
            drop(temporary);
        }
    }
}

impl std::hash::Hash for Bytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.data().hash(state);
    }
}

impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool {
        self.data() == other.data()
    }
}

impl Eq for Bytes {}

impl std::borrow::Borrow<[u8]> for Bytes {
    fn borrow(&self) -> &[u8] {
        self.data()
    }
}

impl std::fmt::Debug for Bytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.data().fmt(formatter)
    }
}

/// Immutable bytes that acquire a separate shared owner only when they cross budgets.
#[derive(Debug)]
struct Data {
    /// Owns the buffer until `shared` is set. From then on it only aliases the
    /// shared vector for reads, and `Drop` discards it without freeing.
    original: Vec<u8>,
    shared: OnceLock<SharedBuffer>,
}

impl Data {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            original: bytes,
            shared: OnceLock::new(),
        }
    }

    fn shared(&self) -> SharedBuffer {
        self.shared
            .get_or_init(|| {
                let mut shared = Arc::new(Vec::new());
                let data = Arc::make_mut(&mut shared);
                // SAFETY: the vector is immutable. OnceLock transfers ownership
                // exactly once, and Drop frees original only if this never ran.
                // Allocate first, so nothing can unwind after taking ownership.
                *data = unsafe { std::ptr::read(&self.original) };
                shared
            })
            .clone()
    }
}

impl Deref for Data {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.original
    }
}

impl Drop for Data {
    #[inline]
    fn drop(&mut self) {
        if self.shared.get().is_some() {
            // SAFETY: shared moved the buffer into the shared vector, so
            // original is a moved-from alias that must not free it. Exclusive
            // access rules out concurrent promotion or reads. Overwriting the
            // alias without dropping it leaves an empty vector for the field's
            // own drop and the shared vector as the buffer's only owner.
            unsafe { std::ptr::write(&mut self.original, Vec::new()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rune_cache_is_shared_by_clones_but_not_partial_views() {
        let mut ctx = CallContext::new(Default::default());
        let mut data = vec![b'a'; 2 * CHUNK];
        data.extend_from_slice("é".as_bytes());
        let mut buffer = Buffer::with_capacity(&mut ctx, data.len()).unwrap();
        buffer.extend(&mut ctx, &data).unwrap();
        let owned = Bytes::new(&mut ctx, buffer).unwrap();
        let shared = Bytes::import(&mut ctx, &Bytes::from_slice(&data)).unwrap();
        for bytes in [owned, shared] {
            let view = bytes.view(&ctx, 0, 2 * CHUNK).unwrap();
            assert_eq!(view.runes(&mut ctx).unwrap(), (2 * CHUNK, true));
            assert_eq!(bytes.runes(&mut ctx).unwrap(), (2 * CHUNK + 1, true));
            let steps = ctx.stats().steps;
            assert_eq!(
                bytes.clone().runes(&mut ctx).unwrap(),
                (2 * CHUNK + 1, true)
            );
            assert_eq!(ctx.stats().steps, steps);
            assert_eq!(view.runes(&mut ctx).unwrap(), (2 * CHUNK, true));
        }
    }

    #[test]
    fn append_can_complete_an_invalid_cached_rune() {
        let mut ctx = CallContext::new(Default::default());
        let mut buffer = Buffer::with_capacity(&mut ctx, 16).unwrap();
        buffer.extend(&mut ctx, b"0123456789abcdef").unwrap();
        let mut bytes = Bytes::new(&mut ctx, buffer).unwrap();
        assert_eq!(bytes.runes(&mut ctx).unwrap(), (16, true));
        assert!(bytes.known_ascii());
        assert!(bytes.try_append_in_place(&mut ctx, &[0xc3]).unwrap());
        assert_eq!(bytes.runes(&mut ctx).unwrap(), (17, false));
        assert!(!bytes.known_ascii());
        assert!(bytes.try_append_in_place(&mut ctx, &[0xa9]).unwrap());
        assert_eq!(bytes.runes(&mut ctx).unwrap(), (17, true));
    }

    #[test]
    fn key_comparisons_preserve_byte_equality_and_work_charges() {
        let mut ctx = CallContext::new(Default::default());
        let mut check = |left: &[u8], right: &[u8]| {
            let before = ctx.stats().steps;
            let equal = Bytes::from_slice(left)
                .equal(&mut ctx, &Bytes::from_slice(right))
                .unwrap();
            assert_eq!(equal, left == right);
            let charged = u64::from(!left.is_empty() && left.len() == right.len());
            assert_eq!(ctx.stats().steps - before, charged);
        };
        for len in 0..=Bytes::INLINE_CAPACITY + 1 {
            let bytes = vec![0; len];
            for other in 0..=Bytes::INLINE_CAPACITY + 1 {
                check(&bytes, &vec![0; other]);
            }
            for position in 0..len {
                let mut changed = bytes.clone();
                changed[position] = 0xff;
                check(&bytes, &changed);
            }
        }

        // Shared heap keys (owned, shared, and cross-budget imports) take the
        // pointer fast path while charging identical work to distinct copies.
        for len in [Bytes::INLINE_CAPACITY + 1, 64, 65, 4200] {
            let raw = vec![b'a'; len];
            let owned = Bytes::from_parts(raw.clone(), None, None);
            let cloned_owned = owned.clone();
            let imported = Bytes::import(&mut ctx, &owned).unwrap();
            let cloned_shared = imported.clone();
            let copy = Bytes::from_slice(&raw);
            let mut mutated = raw.clone();
            mutated[len - 1] = b'b';
            let different = Bytes::from_slice(&mutated);
            let expected_steps = (len as u64).div_ceil(64);
            for (left, right, expected) in [
                (&owned, &cloned_owned, true),
                (&owned, &imported, true),
                (&imported, &cloned_shared, true),
                (&imported, &copy, true),
                (&imported, &different, false),
            ] {
                let before = ctx.stats().steps;
                assert_eq!(left.equal(&mut ctx, right).unwrap(), expected);
                assert_eq!(ctx.stats().steps - before, expected_steps);
                let before = ctx.stats().steps;
                assert_eq!(left.equal_inline(&mut ctx, right).unwrap(), expected);
                assert_eq!(ctx.stats().steps - before, expected_steps);
            }
        }
    }

    #[test]
    fn views_share_only_the_original_charge_and_import_only_visible_bytes() {
        let raw: Vec<_> = (0u8..251).cycle().take(CHUNK * 4).collect();
        for shared in [false, true] {
            let mut ctx = CallContext::new(Default::default());
            let mut origin = if shared {
                Bytes::import(&mut ctx, &Bytes::from_slice(&raw)).unwrap()
            } else {
                let mut buffer = Buffer::with_capacity(&mut ctx, raw.len()).unwrap();
                buffer.extend(&mut ctx, &raw).unwrap();
                Bytes::new(&mut ctx, buffer).unwrap()
            };
            let used = ctx.stats().retained_memory_bytes;
            let first = origin.view(&ctx, CHUNK, 4 * CHUNK).unwrap();
            let mut nested = first.view(&ctx, CHUNK, 3 * CHUNK).unwrap();
            let direct = origin.view(&ctx, 2 * CHUNK, 4 * CHUNK).unwrap();
            assert!(direct.same_storage(&nested));
            assert!(!direct.same_storage(&first));
            assert_eq!(nested.data().as_ptr(), origin.data()[2 * CHUNK..].as_ptr());
            assert_eq!(nested.data(), &raw[2 * CHUNK..]);
            assert!(nested.view(&ctx, 0, CHUNK).is_none());
            assert!(first.view(&ctx, 0, 3 * CHUNK + 1).is_none());
            assert!(!origin.try_append_in_place(&mut ctx, b"!").unwrap());
            drop((origin, first, direct));
            assert!(!nested.try_append_in_place(&mut ctx, b"!").unwrap());
            assert_eq!(ctx.stats().retained_memory_bytes, used);

            let mut other = CallContext::new(Default::default());
            assert!(nested.view(&other, 0, 2 * CHUNK).is_none());
            let imported = Bytes::import(&mut other, &nested).unwrap();
            assert_eq!(
                other.stats().retained_memory_bytes,
                Bytes::storage_bytes(2 * CHUNK)
            );
            assert_eq!(nested.compiler_constant().data(), imported.data());
            drop(nested);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(imported.data(), &raw[2 * CHUNK..]);
            drop(imported);
            assert_eq!(other.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn views_reject_overflow_and_excess_backing_capacity() {
        let mut ctx = CallContext::new(Default::default());
        let mut bytes = Vec::with_capacity(4 * CHUNK);
        bytes.resize(CHUNK + 10, 42);
        let heap = Bytes::import(&mut ctx, &Bytes::untracked(bytes)).unwrap();
        assert!(heap.view(&ctx, 0, CHUNK).is_none());
        assert!(heap.view(&ctx, CHUNK, 0).is_none());
        assert!(Bounds::new(0, 1 << 24).is_none());
        assert!(Bounds::new(1 << 24, 1 << 24).is_none());
        let largest = (1 << 24) - 1;
        assert_eq!(
            Bounds::unpack(Bounds::new(0, largest).unwrap().end),
            largest
        );
    }

    #[test]
    fn both_handle_layouts_preserve_identity_and_reference_counts() {
        for original in [
            Bytes::from_parts(vec![42; 1024], None, None),
            Bytes::untracked(vec![42; 1024]),
        ] {
            let address = original.data().as_ptr();
            assert_eq!(original.strong_count(), Some(1));
            let alias = original.clone();
            assert!(original.same_storage(&alias));
            assert_eq!(original.strong_count(), Some(2));
            let shared = original.share(None);
            assert_eq!(shared.data().as_ptr(), address);
            drop(original);
            assert_eq!(alias.strong_count(), Some(1));
            drop(alias);
            assert_eq!(shared.data(), &[42; 1024]);
        }
    }

    #[test]
    fn failed_import_releases_its_reservation_without_promoting_storage() {
        for length in [15, 64, 4096] {
            let original = Bytes::from_parts(vec![42; length], None, None);
            let mut options = crate::CallOptions::default();
            options.limits.memory_bytes = Some(length + Bytes::shared_header_bytes() - 1);
            let mut ctx = CallContext::new(options);
            assert_eq!(
                Bytes::import(&mut ctx, &original).unwrap_err().kind,
                crate::ErrorKind::Memory
            );
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            let Repr::Owned(bytes, Bounds::FULL) = &original.0 else {
                panic!("runtime storage");
            };
            assert!(bytes.data.shared.get().is_none());
            assert_eq!(original.data(), vec![42; length]);
        }
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn concurrent_imports_keep_each_budget_independent() {
        let original = Bytes::from_parts(vec![42; 8192], None, None);
        let address = original.data().as_ptr();
        let imports = crate::threads::parallel((0..8).map(|_| {
            || {
                let mut ctx = CallContext::new(Default::default());
                let memory = ctx.identity();
                let imported = Bytes::import(&mut ctx, &original).unwrap();
                let alias = Bytes::import(&mut ctx, &imported).unwrap();
                assert!(alias.same_storage(&imported));
                (alias, memory)
            }
        }));
        drop(original);
        for (imported, memory) in imports {
            assert!(Arc::strong_count(&memory) > 1);
            assert_eq!(imported.data().as_ptr(), address);
            assert_eq!(imported.data(), &[42; 8192]);
            drop(imported);
            assert_eq!(Arc::strong_count(&memory), 1);
        }
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn concurrent_sharing_preserves_storage_after_the_original_drops() {
        let data = Data::new(vec![42; 8192]);
        let address = data.as_ptr();
        let copies = crate::threads::parallel((0..8).map(|_| || data.shared()));
        drop(data);
        for copy in copies {
            assert_eq!(copy.as_ptr(), address);
            assert_eq!(copy.as_slice(), &[42; 8192]);
        }
    }

    #[test]
    fn sharing_empty_and_spare_capacity_buffers_keeps_the_original_alive() {
        for length in [0, 3, 8192] {
            let mut buffer = Vec::with_capacity(length + 64);
            buffer.resize(length, 42);
            let data = Data::new(buffer);
            let address = data.as_ptr();
            let shared = data.shared();
            let copy = data.shared();
            assert_eq!(copy.capacity(), length + 64);
            assert_eq!(copy.as_ptr(), address);
            drop(shared);
            drop(copy);
            assert_eq!(data.as_ptr(), address);
            assert_eq!(data.as_slice(), vec![42; length]);
        }
    }

    #[test]
    fn compact_storage_charges_one_allocation_per_budget() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(Compact::STORAGE + size_of::<crate::Value>(), 64);
        for len in 15..=22 {
            let mut raw = [0; 22];
            raw[0] = 0xff;
            let data = &raw[..len];
            let mut first = CallContext::new(Default::default());
            first.options.limits.memory_bytes = Some(Compact::STORAGE);
            let mut bytes = Bytes::copy_small(&mut first, data).unwrap().unwrap();
            assert_eq!(first.stats().peak_memory_bytes, Compact::STORAGE);
            let alias = Bytes::import(&mut first, &bytes).unwrap();
            assert!(alias.same_storage(&bytes));
            assert_eq!(alias.strong_count(), Some(2));
            assert!(!bytes.try_append_in_place(&mut first, b"x").unwrap());
            assert_eq!(alias.runes(&mut first).unwrap(), (len, false));
            let steps = first.stats().steps;
            assert_eq!(bytes.runes(&mut first).unwrap(), (len, false));
            assert_eq!(first.stats().steps, steps);
            drop(alias);

            let mut short = CallContext::new(Default::default());
            short.options.limits.memory_bytes = Some(Compact::STORAGE - 1);
            assert_eq!(
                Bytes::import(&mut short, &bytes).unwrap_err().kind,
                ErrorKind::Memory
            );
            assert_eq!(short.stats().retained_memory_bytes, 0);

            let mut second = CallContext::new(Default::default());
            assert!(!bytes.try_append_in_place(&mut second, b"x").unwrap());
            let mut imported = Bytes::import(&mut second, &bytes).unwrap();
            assert!(!imported.try_append_in_place(&mut second, b"x").unwrap());
            assert_eq!(second.stats().retained_memory_bytes, Compact::STORAGE);
            let constant = bytes.compiler_constant();
            drop(bytes);
            assert_eq!(first.stats().retained_memory_bytes, 0);
            assert_eq!(constant.data(), data);
            assert_eq!(imported.data(), data);
            drop(imported);
            assert_eq!(second.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn compact_append_preserves_contents_and_cache_on_failure() {
        let original = b"0123456789abcdefghij";
        for spill in [false, true] {
            let mut ctx = CallContext::new(Default::default());
            let mut bytes = Bytes::copy_small(&mut ctx, original).unwrap().unwrap();
            assert_eq!(bytes.runes(&mut ctx).unwrap(), (20, true));
            if spill {
                ctx.options.limits.memory_bytes =
                    Some(Compact::STORAGE + Bytes::storage_bytes(23) - 1);
                assert_eq!(
                    bytes
                        .try_append_in_place(&mut ctx, b"xyz")
                        .unwrap_err()
                        .kind,
                    ErrorKind::Memory
                );
            } else {
                ctx.options.limits.steps = Some(ctx.stats().steps + 1);
                assert_eq!(
                    bytes
                        .try_append_all_in_place(&mut ctx, &[b"x", b"y"])
                        .unwrap_err()
                        .kind,
                    ErrorKind::Steps
                );
            }
            assert_eq!(bytes.data(), original);
            assert!(bytes.known_ascii());
            assert_eq!(ctx.stats().retained_memory_bytes, Compact::STORAGE);
        }

        let mut ctx = CallContext::new(Default::default());
        let mut bytes = Bytes::copy_small(&mut ctx, original).unwrap().unwrap();
        let address = bytes.data().as_ptr();
        assert!(
            bytes
                .try_append_all_in_place(&mut ctx, &[b"k", b"l"])
                .unwrap()
        );
        assert_eq!(bytes.data().as_ptr(), address);
        let mut tight = CallContext::new(Default::default());
        let mut exact = Bytes::copy_small(&mut tight, bytes.data())
            .unwrap()
            .unwrap();
        tight.options.limits.memory_bytes = Some(Compact::STORAGE + Bytes::storage_bytes(23));
        assert!(exact.try_append_in_place(&mut tight, b"m").unwrap());
        assert!(!tight.has_grown_buffers());
        assert_eq!(
            tight.stats().retained_memory_bytes,
            Bytes::storage_bytes(23)
        );
        assert!(bytes.try_append_in_place(&mut ctx, b"m").unwrap());
        assert_eq!(bytes.data(), b"0123456789abcdefghijklm");
        assert!(ctx.has_grown_buffers());
        bytes.shrink_to_exact(&ctx);
        assert_eq!(ctx.stats().retained_memory_bytes, Bytes::storage_bytes(23));
        drop(bytes);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_reuses_unique_storage_and_shrinks_to_exact() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 24).unwrap();
        buf.extend(&mut ctx, b"abcdefgh0123456789abcdef").unwrap();
        let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
        assert!(!ctx.has_grown_buffers());

        assert!(bytes.try_append_in_place(&mut ctx, b"gh").unwrap());
        assert_eq!(bytes.data(), b"abcdefgh0123456789abcdefgh");
        assert!(ctx.has_grown_buffers());
        let ptr_after_grow = bytes.data().as_ptr();

        // Subsequent append fits in amortized capacity without reallocating.
        assert!(bytes.try_append_in_place(&mut ctx, b"ij").unwrap());
        assert_eq!(bytes.data(), b"abcdefgh0123456789abcdefghij");
        assert_eq!(bytes.data().as_ptr(), ptr_after_grow);
        assert!(ctx.has_grown_buffers());

        bytes.shrink_to_exact(&ctx);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            28 + Bytes::header_bytes()
        );
        assert_eq!(bytes.data(), b"abcdefgh0123456789abcdefghij");
        drop(bytes);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_declines_aliased_shared_and_foreign_handles() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 24).unwrap();
        buf.extend(&mut ctx, b"abcdefgh0123456789abcdef").unwrap();
        let mut bytes = Bytes::new(&mut ctx, buf).unwrap();

        // Aliased handle (strong_count == 2) must not mutate in place.
        let alias = bytes.clone();
        assert!(!bytes.try_append_in_place(&mut ctx, b"x").unwrap());
        assert_eq!(alias.data(), b"abcdefgh0123456789abcdef");
        drop(alias);

        // Promoted handle (shared OnceLock initialized) must not mutate in place
        // even when strong_count == 1 on the Owned handle.
        let shared = bytes.share(None);
        assert!(!bytes.try_append_in_place(&mut ctx, b"x").unwrap());
        assert_eq!(shared.data(), b"abcdefgh0123456789abcdef");
        drop(shared);
        drop(bytes);

        // Foreign budget handle must not mutate under another context.
        let mut other = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut other, 24).unwrap();
        buf.extend(&mut other, b"abcdefgh0123456789abcdef").unwrap();
        let mut foreign = Bytes::new(&mut other, buf).unwrap();
        assert!(!foreign.try_append_in_place(&mut ctx, b"x").unwrap());
        assert_eq!(foreign.data(), b"abcdefgh0123456789abcdef");
        drop(foreign);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(other.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_clamps_growth_against_remaining_headroom() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 32).unwrap();
        buf.extend(&mut ctx, &[b'a'; 32]).unwrap();
        let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
        // Currently used = 32 + header_bytes. Exact growth to 36 reserves 36 bytes
        // transiently (total 68 + header_bytes), while 2x growth would need 64.
        let exact_limit = 32 + Bytes::header_bytes() + 36;
        ctx.options.limits.memory_bytes = Some(exact_limit);

        assert!(bytes.try_append_in_place(&mut ctx, b"bbbb").unwrap());
        assert_eq!(bytes.data().len(), 36);
        assert!(!ctx.has_grown_buffers());
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            36 + Bytes::header_bytes()
        );

        // One byte below exact growth must fail with Memory and preserve accounting.
        ctx.options.limits.memory_bytes = Some(36 + Bytes::header_bytes() + 39);
        let err = bytes.try_append_in_place(&mut ctx, b"cccc").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Memory);
        assert_eq!(bytes.data().len(), 36);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            36 + Bytes::header_bytes()
        );
        drop(bytes);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_clamps_headroom_to_exact_quota_edge() {
        for budget in [250usize, 251] {
            let mut ctx = CallContext::new(Default::default());
            let mut buf = Buffer::with_capacity(&mut ctx, 100).unwrap();
            buf.extend(&mut ctx, &[b'a'; 100]).unwrap();
            let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
            let limit = Bytes::header_bytes() + budget;
            ctx.options.limits.memory_bytes = Some(limit);

            let max_exact_len = budget.div_ceil(2);
            let mut retained = ctx.stats().retained_memory_bytes;
            let mut resizes = 0usize;
            while bytes.data().len() < max_exact_len {
                assert!(bytes.try_append_in_place(&mut ctx, b"x").unwrap());
                let next_retained = ctx.stats().retained_memory_bytes;
                if next_retained != retained {
                    resizes += 1;
                    retained = next_retained;
                }
            }
            // Halfway clamp grows once straight to the exact-growth ceiling.
            assert_eq!(resizes, 1);
            assert_eq!(retained, Bytes::header_bytes() + max_exact_len);
            assert_eq!(bytes.data().len(), max_exact_len);
            assert!(ctx.stats().peak_memory_bytes <= limit);

            // One more byte exceeds the quota and must fail cleanly without losing data.
            let retained_before = ctx.stats().retained_memory_bytes;
            let err = bytes.try_append_in_place(&mut ctx, b"y").unwrap_err();
            assert_eq!(err.kind, ErrorKind::Memory);
            assert_eq!(bytes.data().len(), max_exact_len);
            assert_eq!(ctx.stats().retained_memory_bytes, retained_before);
            drop(bytes);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }

        // Stopping mid-way still leaves headroom for shrink_to_exact on completion.
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 100).unwrap();
        buf.extend(&mut ctx, &[b'a'; 100]).unwrap();
        let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
        ctx.options.limits.memory_bytes = Some(Bytes::header_bytes() + 260);
        assert!(bytes.try_append_in_place(&mut ctx, b"z").unwrap());
        assert!(ctx.has_grown_buffers());
        bytes.shrink_to_exact(&ctx);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            101 + Bytes::header_bytes()
        );
        drop(bytes);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_reclaims_speculative_slack_for_larger_appends() {
        // 100-byte string under budget 250: 1-byte append grows with slack to 125;
        // a follow-up 26-byte append (new_len = 127) and even an exact-edge 48-byte
        // append (101 + 149 = 250) must succeed by reclaiming slack first, while
        // 49 bytes (101 + 150 = 251) must fail cleanly with Memory.
        for (second_len, should_succeed) in [(26usize, true), (48, true), (49, false)] {
            let mut ctx = CallContext::new(Default::default());
            let mut buf = Buffer::with_capacity(&mut ctx, 100).unwrap();
            buf.extend(&mut ctx, &[b'a'; 100]).unwrap();
            let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
            let limit = Bytes::header_bytes() + 250;
            ctx.options.limits.memory_bytes = Some(limit);

            assert!(bytes.try_append_in_place(&mut ctx, b"x").unwrap());
            assert_eq!(bytes.data().len(), 101);
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                Bytes::header_bytes() + 125
            );

            let suffix = vec![b'b'; second_len];
            let result = bytes.try_append_in_place(&mut ctx, &suffix);
            if should_succeed {
                assert!(result.unwrap(), "second_len={second_len}");
                assert_eq!(bytes.data().len(), 101 + second_len);
                assert!(ctx.stats().peak_memory_bytes <= limit);
            } else {
                assert_eq!(result.unwrap_err().kind, ErrorKind::Memory);
                assert_eq!(bytes.data().len(), 101);
                assert!(ctx.stats().peak_memory_bytes <= limit);
            }
            drop(bytes);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn dropping_grown_clones_across_threads_releases_charge_cleanly() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 24).unwrap();
        buf.extend(&mut ctx, b"abcdefgh0123456789abcdef").unwrap();
        let mut bytes = Bytes::new(&mut ctx, buf).unwrap();
        assert!(bytes.try_append_in_place(&mut ctx, b"gh").unwrap());
        assert!(ctx.has_grown_buffers());
        let clones: Vec<_> = (0..8).map(|_| bytes.clone()).collect();
        drop(bytes);
        crate::threads::parallel(clones.into_iter().map(|clone| {
            move || {
                assert_eq!(clone.data(), b"abcdefgh0123456789abcdefgh");
                drop(clone);
            }
        }));
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
