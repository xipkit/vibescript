use crate::{
    CallContext, ErrorKind, Result,
    budget::{Buffer, CHUNK, Charge},
};
use std::{
    ops::Deref,
    sync::{Arc, OnceLock},
};

/// A byte-aligned payload leaves one byte for Kind's discriminant. The full
/// inline variant uses its own tag so all fourteen bytes can hold arbitrary data.
#[derive(Clone)]
pub(crate) struct Bytes(Repr);

#[derive(Clone)]
enum Repr {
    Short { len: u8, data: [u8; 13] },
    Full([u8; 14]),
    Owned(PackedArc<Owned>),
    /// Like `Owned`, but its buffer grew past exact length via in-place append
    /// and is counted in `Memory::grown_strings` until shrunk or dropped.
    Grown(PackedArc<Owned>),
    Shared(PackedArc<Shared>),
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

    fn into_arc(self) -> Arc<T> {
        let raw = self.0;
        std::mem::forget(self);
        // SAFETY: `self` owned one strong reference created by `Arc::into_raw`,
        // and `forget` prevents `Drop` from releasing it a second time.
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
        // SAFETY: consume the single strong reference this slot owns.
        drop(unsafe { Arc::from_raw(self.0) });
    }
}

// SAFETY: accesses have the same ownership and synchronization as Arc<T>.
unsafe impl<T: Send + Sync> Send for PackedArc<T> {}
// SAFETY: shared handles expose only shared borrows and atomic Arc operations.
unsafe impl<T: Send + Sync> Sync for PackedArc<T> {}

#[derive(Debug)]
struct Owned {
    data: Data,
    charge: Option<Charge>,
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
    charge: Option<Charge>,
}

impl Bytes {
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
            (Repr::Owned(a) | Repr::Grown(a), Repr::Owned(b) | Repr::Grown(b)) => a.0 == b.0,
            (Repr::Shared(a), Repr::Shared(b)) => a.0 == b.0,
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

    pub(crate) fn strong_count(&self) -> Option<usize> {
        match &self.0 {
            Repr::Owned(bytes) | Repr::Grown(bytes) => Some(bytes.strong_count()),
            Repr::Shared(bytes) => Some(bytes.strong_count()),
            _ => None,
        }
    }

    pub(crate) fn storage_bytes(length: usize) -> usize {
        if length <= Self::INLINE_CAPACITY {
            0
        } else {
            length.saturating_add(Self::header_bytes())
        }
    }

    /// Peak storage for a result assembled in an exact-capacity scratch buffer.
    pub(crate) fn buffered_bytes(length: usize) -> usize {
        Self::storage_bytes(length).max(length)
    }

    pub(crate) fn header_bytes() -> usize {
        // Reserve promotion up front: a host can share a result after its
        // creating call has ended, without access to that call's limits.
        size_of::<Owned>() + size_of::<Vec<u8>>() + 4 * size_of::<usize>()
    }

    pub(crate) fn shared_header_bytes() -> usize {
        size_of::<Shared>() + size_of::<Vec<u8>>() + 4 * size_of::<usize>()
    }

    pub(super) fn new(ctx: &mut CallContext, buffer: Buffer<u8>) -> Result<Self> {
        if let Some(inline) = Self::inline(&buffer.data) {
            ctx.checkpoint()?;
            return Ok(inline);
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
        Self(Repr::Owned(PackedArc::new(Owned {
            data: Data::new(data),
            charge: storage,
        })))
    }

    pub(crate) fn shared_from_parts(
        data: Vec<u8>,
        mut storage: Option<Charge>,
        header: Option<Charge>,
    ) -> Self {
        debug_assert!(data.len() > Self::INLINE_CAPACITY);
        Charge::merge(&mut storage, header);
        Self(Repr::Shared(PackedArc::new(Shared {
            data: Arc::new(data),
            charge: storage,
        })))
    }

    pub(super) fn from_slice(data: &[u8]) -> Self {
        Self::inline(data).unwrap_or_else(|| Self::shared_from_parts(data.to_vec(), None, None))
    }

    pub(super) fn untracked(data: Vec<u8>) -> Self {
        Self::inline(&data).unwrap_or_else(|| Self::shared_from_parts(data, None, None))
    }

    #[inline]
    pub(crate) fn data(&self) -> &[u8] {
        match &self.0 {
            Repr::Short { len, data } => data.get(..usize::from(*len)).unwrap_or_default(),
            Repr::Full(data) => data,
            Repr::Owned(bytes) | Repr::Grown(bytes) => &bytes.data,
            Repr::Shared(bytes) => &bytes.data,
        }
    }

    pub(super) fn compiler_constant(&self) -> Self {
        if self.charge().is_none() {
            return self.clone();
        }
        self.share(None)
    }

    pub(super) fn charge(&self) -> &Option<Charge> {
        match &self.0 {
            Repr::Owned(bytes) | Repr::Grown(bytes) => &bytes.charge,
            Repr::Shared(bytes) => &bytes.charge,
            _ => &None,
        }
    }

    fn share(&self, charge: Option<Charge>) -> Self {
        let data = match &self.0 {
            Repr::Owned(bytes) | Repr::Grown(bytes) => bytes.data.shared(),
            Repr::Shared(bytes) => bytes.data.clone(),
            _ => return self.clone(),
        };
        Self(Repr::Shared(PackedArc::new(Shared { data, charge })))
    }

    /// Shares the backing allocation while keeping each call's charges independent.
    #[inline]
    pub(crate) fn import(ctx: &mut CallContext, bytes: &Self) -> Result<Self> {
        if bytes.is_inline() || ctx.owns(bytes.charge()) {
            return Ok(bytes.clone());
        }
        let capacity = match &bytes.0 {
            Repr::Owned(bytes) | Repr::Grown(bytes) => bytes.data.capacity(),
            Repr::Shared(bytes) => bytes.data.capacity(),
            _ => return Ok(bytes.clone()),
        };
        let mut storage = ctx.reserve(capacity)?;
        let header = ctx.reserve(Self::shared_header_bytes())?;
        Charge::merge(&mut storage, header);
        Ok(bytes.share(storage))
    }

    /// Appends `suffix` in place when this handle is the sole, unshared owner
    /// charged to `ctx`. Returns `Ok(Err(self))` when copying is required.
    pub(crate) fn try_append_in_place(
        mut self,
        ctx: &mut CallContext,
        suffix: &[u8],
    ) -> Result<std::result::Result<Self, Self>> {
        if !matches!(self.0, Repr::Owned(_) | Repr::Grown(_)) {
            return Ok(Err(self));
        }
        let repr = std::mem::replace(
            &mut self.0,
            Repr::Short {
                len: 0,
                data: [0; 13],
            },
        );
        let (packed, was_grown) = match repr {
            Repr::Owned(packed) => (packed, false),
            Repr::Grown(packed) => (packed, true),
            other => {
                self.0 = other;
                return Ok(Err(self));
            }
        };
        let mut active = ActiveOwned {
            arc: Some(packed.into_arc()),
            grown: was_grown,
        };
        let can_mutate = active
            .arc
            .as_mut()
            .and_then(Arc::get_mut)
            .is_some_and(|owned| owned.data.shared.get().is_none() && ctx.owns(&owned.charge));
        if !can_mutate {
            return Ok(Err(active.into_bytes()));
        }
        let Some(owned) = active.arc.as_mut().and_then(Arc::get_mut) else {
            return Ok(Err(active.into_bytes()));
        };
        let old_len = owned.data.original.len();
        let Some(new_len) = old_len.checked_add(suffix.len()) else {
            return ctx.fail(ErrorKind::Memory, "concatenation size overflow");
        };
        if suffix.is_empty() {
            ctx.checkpoint()?;
            return Ok(Ok(active.into_bytes()));
        }
        let old_cap = owned.data.original.capacity();
        if new_len > old_cap {
            let mut target = new_len.max(old_cap.saturating_mul(2));
            if let Some(limit) = ctx.options.limits.memory_bytes {
                let headroom = limit.saturating_sub(ctx.memory_used());
                if target > headroom {
                    target = new_len;
                }
            }
            let mut storage = ctx.reserve(target)?;
            if owned.data.original.try_reserve_exact(target - old_len).is_err() {
                return ctx.fail(ErrorKind::Memory, "allocation failed");
            }
            let actual_cap = owned.data.original.capacity();
            if actual_cap != target {
                storage = ctx.reserve(actual_cap)?;
            }
            if let Some(charge) = &mut owned.charge {
                charge.release(old_cap);
            }
            Charge::merge(&mut owned.charge, storage);
        }
        for chunk in suffix.chunks(CHUNK) {
            ctx.work_bytes(chunk.len())?;
            owned.data.original.extend_from_slice(chunk);
        }
        let now_grown = owned.data.original.capacity() > owned.data.original.len();
        if now_grown && !active.grown {
            if let Some(charge) = &owned.charge {
                charge.acquire_grown_string();
            }
            active.grown = true;
        } else if !now_grown && active.grown {
            if let Some(charge) = &owned.charge {
                charge.release_grown_string();
            }
            active.grown = false;
        }
        Ok(Ok(active.into_bytes()))
    }

    /// Shrinks a uniquely-owned grown buffer back to its exact byte length and
    /// releases its slack from the call's charge.
    pub(crate) fn shrink_to_exact(&mut self, ctx: &CallContext) {
        if !matches!(self.0, Repr::Grown(_)) {
            return;
        }
        let repr = std::mem::replace(
            &mut self.0,
            Repr::Short {
                len: 0,
                data: [0; 13],
            },
        );
        let Repr::Grown(packed) = repr else {
            return;
        };
        let mut arc = packed.into_arc();
        let shrunk = if let Some(owned) = Arc::get_mut(&mut arc)
            && owned.data.shared.get().is_none()
            && ctx.owns(&owned.charge)
        {
            let old_cap = owned.data.original.capacity();
            let len = owned.data.original.len();
            if old_cap > len {
                if let Some(temporary) = ctx.reserve_cleanup(len) {
                    owned.data.original.shrink_to_fit();
                    let new_cap = owned.data.original.capacity();
                    if let Some(charge) = &mut owned.charge
                        && let Some(freed) = old_cap.checked_sub(new_cap)
                        && freed > 0
                    {
                        charge.release(freed);
                    }
                    drop(temporary);
                }
            }
            if owned.data.original.capacity() == owned.data.original.len() {
                if let Some(charge) = &owned.charge {
                    charge.release_grown_string();
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        let packed = PackedArc::from_arc(arc);
        self.0 = if shrunk {
            Repr::Owned(packed)
        } else {
            Repr::Grown(packed)
        };
    }
}

struct ActiveOwned {
    arc: Option<Arc<Owned>>,
    grown: bool,
}

impl ActiveOwned {
    fn into_bytes(mut self) -> Bytes {
        let Some(arc) = self.arc.take() else {
            return Bytes(Repr::Short {
                len: 0,
                data: [0; 13],
            });
        };
        let packed = PackedArc::from_arc(arc);
        Bytes(if self.grown {
            Repr::Grown(packed)
        } else {
            Repr::Owned(packed)
        })
    }
}

impl Drop for ActiveOwned {
    fn drop(&mut self) {
        if let Some(arc) = self.arc.take() {
            if self.grown {
                if let Ok(owned) = Arc::try_unwrap(arc) {
                    if let Some(charge) = &owned.charge {
                        charge.release_grown_string();
                    }
                    drop(owned);
                }
            }
        }
    }
}

impl Drop for Bytes {
    #[inline]
    fn drop(&mut self) {
        if matches!(self.0, Repr::Grown(_)) {
            let repr = std::mem::replace(
                &mut self.0,
                Repr::Short {
                    len: 0,
                    data: [0; 13],
                },
            );
            if let Repr::Grown(packed) = repr {
                let arc = packed.into_arc();
                if let Ok(owned) = Arc::try_unwrap(arc) {
                    if let Some(charge) = &owned.charge {
                        charge.release_grown_string();
                    }
                    drop(owned);
                }
            }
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
            let Repr::Owned(bytes) = &original.0 else {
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
    fn in_place_append_reuses_unique_storage_and_shrinks_to_exact() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 16).unwrap();
        buf.extend(&mut ctx, b"0123456789abcdef").unwrap();
        let bytes = Bytes::new(&mut ctx, buf).unwrap();
        assert_eq!(ctx.grown_strings(), 0);

        let bytes = bytes.try_append_in_place(&mut ctx, b"gh").unwrap().unwrap();
        assert_eq!(bytes.data(), b"0123456789abcdefgh");
        assert_eq!(ctx.grown_strings(), 1);
        let ptr_after_grow = bytes.data().as_ptr();

        // Subsequent append fits in amortized capacity without reallocating.
        let mut bytes = bytes.try_append_in_place(&mut ctx, b"ij").unwrap().unwrap();
        assert_eq!(bytes.data(), b"0123456789abcdefghij");
        assert_eq!(bytes.data().as_ptr(), ptr_after_grow);
        assert_eq!(ctx.grown_strings(), 1);

        bytes.shrink_to_exact(&ctx);
        assert_eq!(ctx.grown_strings(), 0);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            20 + Bytes::header_bytes()
        );
        assert_eq!(bytes.data(), b"0123456789abcdefghij");
        drop(bytes);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_declines_aliased_shared_and_foreign_handles() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 16).unwrap();
        buf.extend(&mut ctx, b"0123456789abcdef").unwrap();
        let bytes = Bytes::new(&mut ctx, buf).unwrap();

        // Aliased handle (strong_count == 2) must not mutate in place.
        let alias = bytes.clone();
        let bytes = bytes
            .try_append_in_place(&mut ctx, b"x")
            .unwrap()
            .unwrap_err();
        assert_eq!(alias.data(), b"0123456789abcdef");
        drop(alias);

        // Promoted handle (shared OnceLock initialized) must not mutate in place
        // even when strong_count == 1 on the Owned handle.
        let shared = bytes.share(None);
        let bytes = bytes
            .try_append_in_place(&mut ctx, b"x")
            .unwrap()
            .unwrap_err();
        assert_eq!(shared.data(), b"0123456789abcdef");
        drop(shared);
        drop(bytes);

        // Foreign budget handle must not mutate under another context.
        let mut other = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut other, 16).unwrap();
        buf.extend(&mut other, b"0123456789abcdef").unwrap();
        let foreign = Bytes::new(&mut other, buf).unwrap();
        let foreign = foreign
            .try_append_in_place(&mut ctx, b"x")
            .unwrap()
            .unwrap_err();
        assert_eq!(foreign.data(), b"0123456789abcdef");
        drop(foreign);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(other.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn in_place_append_clamps_growth_against_remaining_headroom() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 32).unwrap();
        buf.extend(&mut ctx, &[b'a'; 32]).unwrap();
        let bytes = Bytes::new(&mut ctx, buf).unwrap();
        // Currently used = 32 + header_bytes. Exact growth to 36 reserves 36 bytes
        // transiently (total 68 + header_bytes), while 2x growth would need 64.
        let exact_limit = 32 + Bytes::header_bytes() + 36;
        ctx.options.limits.memory_bytes = Some(exact_limit);

        let bytes = bytes
            .try_append_in_place(&mut ctx, b"bbbb")
            .unwrap()
            .unwrap();
        assert_eq!(bytes.data().len(), 36);
        assert_eq!(ctx.grown_strings(), 0);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            36 + Bytes::header_bytes()
        );

        // One byte below exact growth must fail with Memory and preserve accounting.
        ctx.options.limits.memory_bytes = Some(36 + Bytes::header_bytes() + 39);
        let err = bytes
            .try_append_in_place(&mut ctx, b"cccc")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Memory);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(ctx.grown_strings(), 0);
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn dropping_grown_clones_across_threads_releases_counter_once() {
        let mut ctx = CallContext::new(Default::default());
        let mut buf = Buffer::with_capacity(&mut ctx, 16).unwrap();
        buf.extend(&mut ctx, b"0123456789abcdef").unwrap();
        let bytes = Bytes::new(&mut ctx, buf).unwrap();
        let grown = bytes.try_append_in_place(&mut ctx, b"gh").unwrap().unwrap();
        assert_eq!(ctx.grown_strings(), 1);
        let clones: Vec<_> = (0..8).map(|_| grown.clone()).collect();
        drop(grown);
        assert_eq!(ctx.grown_strings(), 1);
        crate::threads::parallel(clones.into_iter().map(|clone| {
            move || {
                assert_eq!(clone.data(), b"0123456789abcdefgh");
                drop(clone);
            }
        }));
        assert_eq!(ctx.grown_strings(), 0);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
