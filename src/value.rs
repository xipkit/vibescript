use crate::checked::Checked;
use crate::{
    CallContext, Error, ErrorKind, Result,
    budget::{Buffer, ContainerBuffer, MAX_VALUE_DEPTH},
    hash::Hash,
    range::Range,
};
use std::{collections::HashMap, fmt, mem::size_of, sync::Arc};

mod bytes;
#[cfg(test)]
mod depth_tests;
pub(crate) mod destroy;
mod import;
mod plain;
mod render;
mod summary;
pub(crate) use summary::Summary;

/// An element type whose nested containers can be destroyed without deep recursion.
///
/// `Heap` is only instantiated with [`Value`]; the bound lets its `Drop` stay generic
/// while sites elsewhere keep naming `Heap::<Value>` for size accounting.
pub(crate) trait Element: Sized {
    /// Destroys a buffer stolen from a heap taller than `destroy::SHALLOW`.
    fn destroy(buffer: ContainerBuffer<Self>);
}

impl Element for Value {
    fn destroy(buffer: ContainerBuffer<Self>) {
        destroy::values(buffer);
    }
}

#[derive(Debug)]
pub(crate) struct Heap<T: Element> {
    buffer: ContainerBuffer<T>,
    head: usize,
    summary: Summary,
    depth: u16,
    /// How many elements sit at `depth - 1`, so overwriting one of them
    /// with a shallower value only rescans for a new maximum when the last
    /// one leaves.
    at_max: u32,
    drop_parent: Option<Value>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Heap<Value>>() == 72);

const _: () = assert!(MAX_VALUE_DEPTH < u16::MAX as usize);

/// Packs container metadata. Host values can exceed the runtime depth limit
/// and only need to preserve that fact. A saturated count triggers a rescan
/// before decrementing, so very wide containers can still find their maximum.
pub(crate) fn pack_depth_count(depth: usize, at_max: usize) -> (u16, u32) {
    (
        u16::try_from(depth).unwrap_or(u16::MAX),
        u32::try_from(at_max).unwrap_or(u32::MAX),
    )
}

/// Tests whether a deepest child can be removed without rescanning.
pub(crate) fn can_decrement_depth_count(at_max: usize) -> bool {
    (2..u32::MAX as usize).contains(&at_max)
}

/// Updates `(depth, at_max)` after an existing child grows strictly deeper.
pub(crate) fn grow_depth_count(
    current_depth: usize,
    current_at_max: usize,
    old_child: usize,
    new_child: usize,
) -> (usize, usize) {
    let old = old_child + 1;
    let new = new_child + 1;
    if new > current_depth {
        (new, 1)
    } else if new == current_depth && current_depth > 1 && old != current_depth {
        (current_depth, current_at_max.saturating_add(1))
    } else {
        (current_depth, current_at_max)
    }
}

impl<T: Element> Drop for Heap<T> {
    fn drop(&mut self) {
        if usize::from(self.depth) > destroy::SHALLOW && !self.is_empty() {
            self.head = 0;
            T::destroy(std::mem::replace(
                &mut self.buffer,
                ContainerBuffer::empty(),
            ));
        }
    }
}

impl<T: Element> Heap<T> {
    pub(crate) fn header_bytes() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[T] {
        self.buffer.data.get(self.head..).unwrap_or(&[])
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [T] {
        self.buffer.data.get_mut(self.head..).unwrap_or(&mut [])
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.buffer.data.len().saturating_sub(self.head)
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<&T> {
        self.as_slice().get(index)
    }

    #[inline]
    #[track_caller]
    pub(crate) fn at(&self, index: usize) -> crate::checked::Access<&T> {
        self.as_slice().at(index)
    }

    #[inline]
    #[track_caller]
    fn at_mut(&mut self, index: usize) -> crate::checked::Access<&mut T> {
        self.as_mut_slice().at_mut(index)
    }

    #[inline]
    #[track_caller]
    pub(crate) fn span(&self, start: usize, end: usize) -> crate::checked::Access<&[T]> {
        self.as_slice().span(start, end)
    }

    #[inline]
    #[track_caller]
    pub(crate) fn tail(&self, start: usize) -> crate::checked::Access<&[T]> {
        self.as_slice().tail(start)
    }

    #[inline]
    pub(crate) fn owned_by(&self, ctx: &CallContext) -> bool {
        self.buffer.owned_by(ctx)
    }

    fn compact_head(&mut self, ctx: &mut CallContext) -> Result<()> {
        if self.head == 0 {
            return Ok(());
        }
        ctx.work_bytes(self.buffer.data.len().saturating_mul(size_of::<T>()))?;
        let head = self.head.min(self.buffer.data.len());
        self.buffer.data.drain(..head);
        self.head = 0;
        Ok(())
    }

    fn shrink_to_exact(&mut self, ctx: &CallContext) {
        if self.head > 0 {
            let head = self.head.min(self.buffer.data.len());
            self.buffer.data.drain(..head);
            self.head = 0;
        }
        self.buffer.shrink_to_exact(ctx);
    }

    pub(super) fn pop_for_drop(&mut self) -> Option<T> {
        if self.buffer.data.len() > self.head {
            self.buffer.data.pop()
        } else {
            None
        }
    }

    pub fn new(
        ctx: &mut CallContext,
        buffer: Buffer<T>,
        depth: usize,
        at_max: usize,
        summary: Summary,
    ) -> Result<Arc<Self>> {
        if depth > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        let mut buffer = buffer.into_container();
        buffer.reserve_header(ctx, Self::header_bytes())?;
        let (depth, at_max) = pack_depth_count(depth, at_max);
        Ok(Arc::new(Self {
            buffer,
            head: 0,
            summary,
            depth,
            at_max,
            drop_parent: None,
        }))
    }
    fn untracked(data: Vec<T>, depth: usize, at_max: usize, summary: Summary) -> Arc<Self> {
        let (depth, at_max) = pack_depth_count(depth, at_max);
        Arc::new(Self {
            buffer: ContainerBuffer::untracked(data),
            head: 0,
            summary,
            depth,
            at_max,
            drop_parent: None,
        })
    }
}

impl<T: Element + Clone> Heap<T> {
    fn copy_with_capacity(&self, ctx: &mut CallContext, capacity: usize) -> Result<Arc<Self>> {
        let mut buffer = Buffer::with_capacity(ctx, capacity)?;
        buffer.extend(ctx, self.as_slice())?;
        Self::new(
            ctx,
            buffer,
            usize::from(self.depth),
            self.at_max as usize,
            self.summary,
        )
    }
}

impl Heap<Value> {
    /// Stores a child without changing the depth bookkeeping of a detached path.
    pub(crate) fn replace_child(
        &mut self,
        slot: usize,
        value: Value,
    ) -> crate::checked::Access<()> {
        let summary = self.summary.including(&value);
        *self.at_mut(slot)? = value;
        self.summary = summary;
        Ok(())
    }

    pub(crate) fn may_need_depth_rescan(&self, child_depth: usize) -> bool {
        let heap_depth = usize::from(self.depth);
        child_depth + 1 == heap_depth && !can_decrement_depth_count(self.at_max as usize)
    }

    pub(crate) fn needs_depth_rescan(
        &self,
        old_child_depth: usize,
        new_child_depth: usize,
    ) -> bool {
        let old = old_child_depth + 1;
        let new = new_child_depth + 1;
        let heap_depth = usize::from(self.depth);
        old == heap_depth
            && heap_depth > 1
            && new < heap_depth
            && !can_decrement_depth_count(self.at_max as usize)
    }

    pub(crate) fn rescan_depth_without(
        &self,
        ctx: &mut CallContext,
        skip: usize,
    ) -> Result<(usize, usize)> {
        let mut walked = 1;
        let mut count = 0;
        for (i, item) in self.as_slice().iter().enumerate() {
            ctx.charge(1)?;
            if i != skip {
                let child = item.depth() + 1;
                if child > walked {
                    walked = child;
                    count = 1;
                } else if child == walked && walked > 1 {
                    count += 1;
                }
            }
        }
        Ok((walked, count))
    }

    pub(crate) fn write_detached(
        &mut self,
        slot: usize,
        value: Value,
        old_child_depth: usize,
        rescanned: Option<(usize, usize)>,
    ) -> crate::checked::Access<()> {
        let (depth, at_max) = if let Some((walked, count)) = rescanned {
            let new = value.depth() + 1;
            let depth = walked.max(new);
            let at_max = if depth == walked {
                count + usize::from(new == walked && walked > 1)
            } else {
                1
            };
            (depth, at_max)
        } else {
            let old = old_child_depth + 1;
            let new = value.depth() + 1;
            let heap_depth = usize::from(self.depth);
            let depth = heap_depth.max(new);
            let mut at_max = self.at_max as usize;
            if new > heap_depth {
                at_max = 1;
            } else if old == heap_depth && heap_depth > 1 && new < heap_depth {
                at_max -= 1;
            } else if new == depth && depth > 1 && old != depth {
                at_max += 1;
            }
            (depth, at_max)
        };
        self.replace_child(slot, value)?;
        (self.depth, self.at_max) = pack_depth_count(depth, at_max);
        Ok(())
    }
}

/// Returns an array's nesting depth and how many elements sit at the
/// depth's maximum, so a caller can track when the last deepest element
/// leaves without walking the buffer again. Charges one step per element,
/// as the walks it replaces did.
pub(crate) fn depth_count(ctx: &mut CallContext, values: &[Value]) -> Result<(usize, usize)> {
    let mut depth = 1;
    let mut at_max = 0;
    for value in values {
        ctx.charge(1)?;
        let child = value.depth() + 1;
        if child > depth {
            depth = child;
            at_max = 1;
        } else if child == depth && depth > 1 {
            at_max += 1;
        }
    }
    Ok((depth, at_max))
}

pub(crate) use bytes::Bytes;

#[derive(Clone, Debug)]
pub(crate) enum Kind {
    Host(Arc<crate::capability::BoundMethod>),
    Function(Arc<crate::exports::Function>),
    Instance(Arc<crate::objects::Instance>),
    Namespace(Arc<crate::namespace::Namespace>),
    Offset(Arc<crate::regex::matches::Offset>),
    Regex(Arc<crate::regex::value::Regex>),
    Shape(Arc<crate::shapes::Shape>),
    Nil,
    Builtin(crate::builtin::Builtin),
    Enum(Arc<crate::enums::Enumeration>),
    EnumMember(Arc<crate::enums::Member>),
    Bool(bool),
    Int(i64),
    Big(Arc<crate::integer::Big>),
    Float(f64),
    Money(crate::money::Money),
    Duration(i64),
    Time(crate::time::Stamp),
    Zoned(Arc<crate::time::Zoned>),
    Bytes(Bytes),
    Symbol(Bytes),
    Array(Arc<Heap<Value>>),
    Hash(Arc<Hash>),
    Range(Arc<Range>),
}

/// An immutable Vibescript value. Clones share storage; script updates preserve each clone's value.
#[derive(Clone)]
pub struct Value(pub(crate) Kind);
const _: () = assert!(size_of::<Value>() == 16);

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render::debug(self, f)
    }
}

impl Default for Value {
    fn default() -> Self {
        Self::nil()
    }
}

impl Value {
    /// Compiles a regex with optional `i` and `m` flags; imports charge retained storage per call.
    pub fn regex(pattern: &[u8], flags: &str) -> Result<Self> {
        let mut bits = 0;
        for flag in flags.bytes() {
            let bit = match flag {
                b'i' => 1,
                b'm' => 2,
                _ => return Err(Error::new(ErrorKind::Argument, "unsupported regex flag")),
            };
            if bits & bit != 0 {
                return Err(Error::new(ErrorKind::Argument, "repeated regex flag"));
            }
            bits |= bit;
        }
        crate::regex::value::Regex::compile(
            &mut crate::integer::unlimited_context(),
            Self::bytes_from_slice(pattern),
            bits,
            "Regexp.new",
        )
    }
    /// Returns a regex's source bytes and canonical flag letters.
    pub fn as_regex(&self) -> Option<(&[u8], &str)> {
        if let Kind::Regex(regex) = &self.0 {
            Some((regex.source.as_bytes()?, regex.flags()))
        } else {
            None
        }
    }

    /// Returns a type literal's canonical annotation bytes, or `None` for other values.
    pub fn as_type_literal(&self) -> Option<&[u8]> {
        if let Kind::Shape(shape) = &self.0 {
            Some(&shape.definition.text)
        } else {
            None
        }
    }
    /// Creates nil.
    pub const fn nil() -> Self {
        Self(Kind::Nil)
    }
    /// Creates a boolean.
    pub const fn boolean(value: bool) -> Self {
        Self(Kind::Bool(value))
    }
    /// Creates a compact signed integer.
    pub const fn int(value: i64) -> Self {
        Self(Kind::Int(value))
    }
    /// Parses a caller-owned integer in base 2 through 36, with an optional sign.
    ///
    /// Values outside the signed 64-bit range use shared immutable storage.
    /// Importing the result into a call charges its retained storage separately.
    pub fn parse_integer(text: &str, radix: u32) -> Result<Self> {
        crate::integer::parse(
            &mut crate::integer::unlimited_context(),
            text.as_bytes(),
            radix,
        )
    }
    /// Reports whether this value is an integer, including arbitrary-precision values.
    pub fn is_integer(&self) -> bool {
        matches!(self.0, Kind::Int(_) | Kind::Big(_))
    }
    /// Creates a floating-point value.
    pub const fn float(value: f64) -> Self {
        Self(Kind::Float(value))
    }
    /// Creates a caller-owned integer range; a missing endpoint represents an open bound.
    pub fn range(start: Option<i64>, end: Option<i64>, exclusive: bool) -> Self {
        Self(Kind::Range(Range::untracked(start, end, exclusive)))
    }
    /// Returns a range's start, end, and whether its end is excluded.
    pub fn as_range(&self) -> Option<(Option<i64>, Option<i64>, bool)> {
        if let Kind::Range(r) = &self.0 {
            Some((r.start, r.end, r.exclusive))
        } else {
            None
        }
    }
    /// Creates caller-owned bytes. For borrowed inputs, see [`Self::bytes_from_slice`].
    pub fn bytes(value: impl Into<Vec<u8>>) -> Self {
        Self(Kind::Bytes(Bytes::untracked(value.into())))
    }
    /// Creates a symbol from owned bytes. For borrowed inputs, see [`Self::symbol_from_slice`].
    pub fn symbol(value: impl Into<Vec<u8>>) -> Self {
        Self(Kind::Symbol(Bytes::untracked(value.into())))
    }
    /// Copies a borrowed string. Inputs up to 14 bytes allocate nothing, and longer inputs are copied once.
    pub fn bytes_from_slice(value: &[u8]) -> Self {
        Self(Kind::Bytes(Bytes::from_slice(value)))
    }
    /// Copies a borrowed symbol. Inputs up to 14 bytes allocate nothing, and longer inputs are copied once.
    pub fn symbol_from_slice(value: &[u8]) -> Self {
        Self(Kind::Symbol(Bytes::from_slice(value)))
    }
    /// Creates a caller-owned array.
    pub fn array(values: Vec<Value>) -> Self {
        let depth = 1 + values.iter().map(Self::depth).max().unwrap_or(0);
        let mut summary = Summary::PLAIN;
        let mut at_max = 0;
        for value in &values {
            summary = summary.including(value);
            at_max += usize::from(value.depth() + 1 == depth);
        }
        Self(Kind::Array(Heap::untracked(values, depth, at_max, summary)))
    }
    /// Creates a caller-owned insertion-ordered hash with string keys, replacing duplicate values.
    pub fn hash(entries: Vec<(Vec<u8>, Value)>) -> Self {
        Self(Kind::Hash(Arc::new(Self::hash_data(entries))))
    }
    fn hash_data(entries: Vec<(Vec<u8>, Value)>) -> Hash {
        let mut values: Vec<(Value, Value)> = Vec::with_capacity(entries.len());
        let mut positions: HashMap<Bytes, usize> = HashMap::with_capacity(entries.len());
        for (key, value) in entries {
            if let Some(previous) = positions
                .get(key.as_slice())
                .and_then(|&i| values.get_mut(i))
            {
                previous.1 = value;
            } else {
                let bytes = Bytes::untracked(key);
                positions.insert(bytes.clone(), values.len());
                values.push((Self(Kind::Bytes(bytes)), value));
            }
        }
        let depth = 1 + values.iter().map(|(_, v)| v.depth()).max().unwrap_or(0);
        Hash::untracked(values, depth)
    }
    /// Creates a host namespace whose fields take precedence over hash methods.
    ///
    /// Objects support scoped member access and may contain [`crate::HostMethod`]
    /// descriptors. Imports and script mutations follow ordinary value semantics.
    pub fn object(entries: Vec<(Vec<u8>, Value)>) -> Self {
        let mut hash = Self::hash_data(entries);
        hash.set_object(true);
        Self(Kind::Hash(Arc::new(hash)))
    }
    /// Returns an integer when this value fits the compact signed 64-bit representation.
    pub fn as_int(&self) -> Option<i64> {
        if let Kind::Int(n) = self.0 {
            Some(n)
        } else {
            None
        }
    }
    /// Returns a number converted to f64, if numeric.
    pub fn as_float(&self) -> Option<f64> {
        match self.0 {
            Kind::Int(n) => Some(n as f64),
            Kind::Big(ref n) => Some(n.to_float()),
            Kind::Float(n) => Some(n),
            _ => None,
        }
    }
    /// Constructs an inline duration from a signed number of whole seconds.
    pub fn duration(seconds: i64) -> Self {
        Self(Kind::Duration(seconds))
    }
    /// Returns a duration's signed whole-second count.
    pub fn as_duration(&self) -> Option<i64> {
        if let Kind::Duration(seconds) = self.0 {
            Some(seconds)
        } else {
            None
        }
    }
    /// Constructs an inline UTC timestamp from Unix seconds and nanoseconds within the second.
    pub fn time(seconds: i64, nanoseconds: u32) -> Result<Self> {
        if nanoseconds >= 1_000_000_000 {
            return Err(Error::new(
                ErrorKind::Argument,
                "time nanoseconds must be below one second",
            ));
        }
        Ok(Self(Kind::Time(crate::time::Stamp::new(
            seconds,
            nanoseconds,
        ))))
    }
    /// Returns a timestamp's Unix seconds and nanoseconds, independent of its display timezone.
    pub fn as_time(&self) -> Option<(i64, u32)> {
        crate::time::stamp(self).map(|stamp| (stamp.seconds(), stamp.nanos()))
    }
    /// Constructs inline money from signed cents and a three-letter ASCII currency.
    pub fn money(cents: i64, currency: &str) -> Result<Self> {
        crate::money::Money::new(cents, currency.as_bytes()).map(|money| Self(Kind::Money(money)))
    }
    /// Returns a money value's signed cents and uppercase currency code.
    pub fn as_money(&self) -> Option<(i64, &str)> {
        if let Kind::Money(money) = &self.0 {
            Some((money.cents(), money.currency().ok()?))
        } else {
            None
        }
    }
    /// Returns an enum type's declared name.
    pub fn as_enum_type(&self) -> Option<&str> {
        if let Kind::Enum(value) = &self.0 {
            Some(&value.definition.name)
        } else {
            None
        }
    }
    /// Returns an enum member's type name, declared name, and normalized symbol.
    ///
    /// Equal names from separately compiled scripts still represent distinct types.
    pub fn as_enum_member(&self) -> Option<(&str, &str, &str)> {
        if let Kind::EnumMember(value) = &self.0 {
            let definition = value.definition().ok()?;
            Some((
                &value.enumeration.definition.name,
                &definition.name,
                &definition.symbol,
            ))
        } else {
            None
        }
    }
    /// Returns the raw bytes of a string or symbol, including invalid UTF-8.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        self.byte_storage().map(Bytes::data)
    }
    fn byte_storage(&self) -> Option<&Bytes> {
        match &self.0 {
            Kind::Bytes(h) | Kind::Symbol(h) => Some(h),
            _ => None,
        }
    }
    /// Returns the elements of an array.
    pub fn as_array(&self) -> Option<&[Value]> {
        if let Kind::Array(h) = &self.0 {
            Some(h.as_slice())
        } else {
            None
        }
    }
    /// Returns insertion-ordered hash or namespace entries.
    pub fn as_hash(&self) -> Option<&[(Value, Value)]> {
        if let Kind::Hash(h) = &self.0 {
            Some(&h.buffer.data)
        } else {
            None
        }
    }
    /// Reports Vibescript truthiness: only nil and false are false.
    pub fn truthy(&self) -> bool {
        !matches!(self.0, Kind::Nil | Kind::Bool(false))
    }
    /// Reports this value's language type.
    pub fn type_name(&self) -> &'static str {
        match self.0 {
            Kind::Host(_) => "builtin",
            Kind::Function(_) => "function",
            Kind::Regex(_) => "regex",
            Kind::Namespace(_) => "class",
            Kind::Instance(_) => "instance",
            Kind::Shape(_) => "shape",
            Kind::Nil => "nil",
            Kind::Builtin(_) | Kind::Offset(_) => "builtin",
            Kind::Enum(_) => "enum",
            Kind::EnumMember(_) => "enum value",
            Kind::Bool(_) => "bool",
            Kind::Int(_) | Kind::Big(_) => "int",
            Kind::Float(_) => "float",
            Kind::Money(_) => "money",
            Kind::Duration(_) => "duration",
            Kind::Time(_) | Kind::Zoned(_) => "time",
            Kind::Bytes(_) => "string",
            Kind::Symbol(_) => "symbol",
            Kind::Array(_) => "array",
            Kind::Hash(ref hash) if hash.is_object() => "object",
            Kind::Hash(_) => "hash",
            Kind::Range(_) => "range",
        }
    }

    pub(crate) fn copy_bytes(ctx: &mut CallContext, bytes: &[u8], symbol: bool) -> Result<Self> {
        if let Some(inline) = Bytes::inline(bytes) {
            ctx.checkpoint()?;
            ctx.work_bytes(bytes.len())?;
            return Ok(Self(if symbol {
                Kind::Symbol(inline)
            } else {
                Kind::Bytes(inline)
            }));
        }
        let mut buf = Buffer::with_capacity(ctx, bytes.len())?;
        buf.extend(ctx, bytes)?;
        let heap = Bytes::new(ctx, buf)?;
        Ok(Self(if symbol {
            Kind::Symbol(heap)
        } else {
            Kind::Bytes(heap)
        }))
    }
    pub(crate) fn from_bytes(ctx: &mut CallContext, bytes: Buffer<u8>) -> Result<Self> {
        Ok(Self(Kind::Bytes(Bytes::new(ctx, bytes)?)))
    }

    /// Shrinks uniquely-owned strings and arrays that grew with amortized slack back to
    /// their exact length.
    pub(crate) fn shrink_grown_buffers(&mut self, ctx: &CallContext) {
        if !ctx.has_grown_buffers() {
            return;
        }
        enum Frame<'a> {
            Array(std::slice::IterMut<'a, Value>),
            Hash {
                iter: std::slice::IterMut<'a, (Value, Value)>,
                value: Option<&'a mut Value>,
            },
        }
        impl<'a> Frame<'a> {
            fn next(&mut self) -> Option<&'a mut Value> {
                match self {
                    Self::Array(iter) => iter.next(),
                    Self::Hash { iter, value } => {
                        if let Some(val) = value.take() {
                            Some(val)
                        } else if let Some((key, val)) = iter.next() {
                            *value = Some(val);
                            Some(key)
                        } else {
                            None
                        }
                    }
                }
            }
        }
        fn enter<'a>(value: &'a mut Value, ctx: &CallContext) -> Option<Frame<'a>> {
            match &mut value.0 {
                Kind::Bytes(bytes) | Kind::Symbol(bytes) => {
                    bytes.shrink_to_exact(ctx);
                    None
                }
                Kind::Array(array) => {
                    let heap = Arc::get_mut(array)?;
                    if ctx.grown_arrays {
                        heap.shrink_to_exact(ctx);
                    }
                    Some(Frame::Array(heap.as_mut_slice().iter_mut()))
                }
                Kind::Hash(hash) => Arc::get_mut(hash).map(|table| Frame::Hash {
                    iter: table.buffer.data.iter_mut(),
                    value: None,
                }),
                _ => None,
            }
        }

        let Some(root) = enter(self, ctx) else {
            return;
        };
        const INLINE: usize = 16;
        let mut inline: [Option<Frame<'_>>; INLINE] = [const { None }; INLINE];
        if let Some(slot) = inline.first_mut() {
            *slot = Some(root);
        }
        let mut inline_len = 1usize;
        let mut overflow: Buffer<Frame<'_>> = Buffer::empty();

        loop {
            let next_value = if let Some(frame) = overflow.data.last_mut() {
                frame.next()
            } else if inline_len > 0 {
                let Some(Some(frame)) = inline.get_mut(inline_len - 1) else {
                    break;
                };
                frame.next()
            } else {
                break;
            };

            let Some(child) = next_value else {
                if !overflow.data.is_empty() {
                    overflow.data.pop();
                } else {
                    inline_len -= 1;
                    if let Some(slot) = inline.get_mut(inline_len) {
                        *slot = None;
                    }
                }
                continue;
            };

            if let Some(child_frame) = enter(child, ctx) {
                if overflow.data.is_empty() && inline_len < INLINE {
                    if let Some(slot) = inline.get_mut(inline_len) {
                        *slot = Some(child_frame);
                        inline_len += 1;
                    }
                } else if !overflow.try_push_cleanup(ctx, child_frame) {
                    return;
                }
            }
        }
    }
    pub(crate) fn compiler_constant(&self) -> Self {
        let (Kind::Bytes(bytes) | Kind::Symbol(bytes)) = &self.0 else {
            return self.clone();
        };
        let compiled = bytes.compiler_constant();
        Self(if matches!(self.0, Kind::Symbol(_)) {
            Kind::Symbol(compiled)
        } else {
            Kind::Bytes(compiled)
        })
    }
    pub(crate) fn from_array(ctx: &mut CallContext, values: Buffer<Value>) -> Result<Self> {
        ctx.charge_each(values.data.len() as u64)?;
        let mut depth = 1;
        let mut at_max = 0;
        let mut summary = Summary::PLAIN;
        for value in &values.data {
            summary = summary.including(value);
            let child = value.depth() + 1;
            if child > depth {
                depth = child;
                at_max = 1;
            } else if child == depth && depth > 1 {
                at_max += 1;
            }
        }
        Ok(Self(Kind::Array(Heap::new(
            ctx, values, depth, at_max, summary,
        )?)))
    }
    pub(crate) fn from_hash(ctx: &mut CallContext, hash: Hash) -> Result<Self> {
        Ok(Self(Kind::Hash(hash.into_arc(ctx)?)))
    }
    pub(crate) fn set_hash_index(
        &mut self,
        ctx: &mut CallContext,
        key: Value,
        value: Value,
        detached_depth: Option<usize>,
    ) -> Result<()> {
        let Kind::Hash(hash) = &mut self.0 else {
            return Err(Error::new(ErrorKind::Type, "expected hash"));
        };
        if let Some(old) = Hash::write_preserving(ctx, hash, key, value, detached_depth)? {
            ctx.depth_drop_backup = Some(Self(Kind::Hash(old)));
        }
        Ok(())
    }
    pub(crate) fn push(mut self, ctx: &mut CallContext, values: &[Value]) -> Result<Self> {
        self.extend_array(ctx, values)?;
        Ok(self)
    }

    /// Appends at the end of a loop body, limiting speculative growth to
    /// one additional slot per remaining iteration.
    pub(crate) fn zz(&self) {}
    pub(crate) fn push_loop(
        &mut self,
        ctx: &mut CallContext,
        values: &[Value],
        remaining: usize,
    ) -> Result<()> {
        self.push_capacity(ctx, values, remaining)
    }

    /// Extends an array, preserving its contents if metering interrupts the append.
    pub(crate) fn extend_array(&mut self, ctx: &mut CallContext, values: &[Value]) -> Result<()> {
        self.push_capacity(ctx, values, usize::MAX)
    }

    fn push_capacity(
        &mut self,
        ctx: &mut CallContext,
        values: &[Value],
        remaining: usize,
    ) -> Result<()> {
        let Kind::Array(heap) = &mut self.0 else {
            return Err(Error::new(ErrorKind::Type, "expected array"));
        };
        let mut depth = usize::from(heap.depth);
        let mut at_max = heap.at_max as usize;
        let mut summary = heap.summary;
        for value in values {
            ctx.charge(1)?;
            summary = summary.including(value);
            let child = value.depth() + 1;
            if child > depth {
                depth = child;
                at_max = 1;
            } else if child == depth && depth > 1 {
                at_max += 1;
            }
        }
        if depth > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        if !values.is_empty() {
            let raw_len = heap.buffer.data.len();
            if let Some(writable) = Arc::get_mut(heap)
                && raw_len
                    .checked_add(values.len())
                    .is_some_and(|needed| needed <= writable.buffer.data.capacity())
            {
                if let Err(error) = writable.buffer.extend(ctx, values) {
                    writable.buffer.data.truncate(raw_len);
                    return Err(error);
                }
                writable.summary = summary;
                (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
                return Ok(());
            }
            Self::push_capacity_slow(heap, ctx, values, remaining, depth, at_max, summary)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn push_capacity_slow(
        heap: &mut Arc<Heap<Value>>,
        ctx: &mut CallContext,
        values: &[Value],
        remaining: usize,
        depth: usize,
        at_max: usize,
        summary: Summary,
    ) -> Result<()> {
        let original_len = heap.len();
        let Some(capacity) = original_len.checked_add(values.len()) else {
            return ctx.fail(ErrorKind::Memory, "array size overflow");
        };
        let mut copy = (Arc::get_mut(heap).is_none())
            .then(|| heap.copy_with_capacity(ctx, capacity))
            .transpose()?;
        let writable = Arc::get_mut(copy.as_mut().unwrap_or(heap))
            .ok_or(crate::checked::violation("array must be uniquely owned"))?;
        let mut old_capacity = writable.buffer.data.capacity();
        if writable
            .buffer
            .data
            .len()
            .checked_add(values.len())
            .is_none_or(|needed| needed > old_capacity)
        {
            if writable.head > 0 && capacity <= old_capacity {
                let mut should_compact = writable.head >= original_len
                    || writable.head >= old_capacity / 2
                    || old_capacity >= capacity.saturating_add(remaining);
                if !should_compact && let Some(limit) = ctx.options.limits.memory_bytes {
                    let headroom = limit.saturating_sub(ctx.memory_used()) / size_of::<Value>();
                    let grown = old_capacity
                        .saturating_mul(2)
                        .clamp(capacity, capacity.saturating_add(remaining));
                    should_compact = grown > headroom;
                }
                if should_compact {
                    writable.compact_head(ctx)?;
                }
            }
            if writable
                .buffer
                .data
                .len()
                .checked_add(values.len())
                .is_none_or(|needed| needed > old_capacity)
            {
                if let Some(limit) = ctx.options.limits.memory_bytes {
                    let headroom = limit.saturating_sub(ctx.memory_used()) / size_of::<Value>();
                    if capacity > headroom && old_capacity > original_len {
                        writable.compact_head(ctx)?;
                        writable.buffer.shrink_to_exact(ctx);
                        old_capacity = writable.buffer.data.capacity();
                    }
                }
                let mut target = old_capacity
                    .saturating_mul(2)
                    .clamp(capacity, capacity.saturating_add(remaining));
                if let Some(limit) = ctx.options.limits.memory_bytes {
                    let headroom = limit.saturating_sub(ctx.memory_used()) / size_of::<Value>();
                    if target > headroom {
                        target = capacity + headroom.saturating_sub(capacity) / 2;
                    }
                }
                if writable.head > 0 {
                    if target <= old_capacity {
                        writable.compact_head(ctx)?;
                    } else {
                        let mut out = Buffer::with_capacity(ctx, target)?;
                        out.extend(ctx, writable.as_slice())?;
                        writable.buffer.replace_storage(ctx, out)?;
                        writable.head = 0;
                        ctx.grown_arrays |= writable.buffer.data.capacity() > capacity;
                    }
                } else {
                    writable.buffer.ensure(ctx, target)?;
                    ctx.grown_arrays |= writable.buffer.data.capacity() > capacity;
                }
            }
        }
        let raw_before_extend = writable.buffer.data.len();
        if let Err(error) = writable.buffer.extend(ctx, values) {
            writable.buffer.data.truncate(raw_before_extend);
            return Err(error);
        }
        writable.summary = summary;
        (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
        if let Some(copy) = copy {
            *heap = copy;
        }
        Ok(())
    }

    pub(crate) fn insert_array(
        &mut self,
        ctx: &mut CallContext,
        at: usize,
        values: &[Value],
    ) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let len = {
            let Kind::Array(heap) = &self.0 else {
                return Err(Error::new(ErrorKind::Type, "expected array"));
            };
            heap.len()
        };
        if at == len {
            return self.push_capacity(ctx, values, usize::MAX);
        }
        let Kind::Array(heap) = &mut self.0 else {
            return Err(Error::new(ErrorKind::Type, "expected array"));
        };
        let mut depth = usize::from(heap.depth);
        let mut at_max = heap.at_max as usize;
        let mut summary = heap.summary;
        for value in values {
            ctx.charge(1)?;
            summary = summary.including(value);
            let child = value.depth() + 1;
            if child > depth {
                depth = child;
                at_max = 1;
            } else if child == depth && depth > 1 {
                at_max += 1;
            }
        }
        if depth > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        let Some(new_len) = len.checked_add(values.len()) else {
            return ctx.fail(ErrorKind::Memory, "array size overflow");
        };
        if Arc::get_mut(heap).is_none() {
            let mut out = Buffer::with_capacity(ctx, new_len)?;
            out.extend(ctx, heap.span(0, at)?)?;
            out.extend(ctx, values)?;
            out.extend(ctx, heap.tail(at)?)?;
            *heap = Heap::new(ctx, out, depth, at_max, summary)?;
            return Ok(());
        }
        let writable =
            Arc::get_mut(heap).ok_or(crate::checked::violation("array must be uniquely owned"))?;
        if at == 0 && writable.head >= values.len() {
            ctx.work_bytes(std::mem::size_of_val(values))?;
            let new_head = writable.head - values.len();
            for (slot, value) in writable
                .buffer
                .data
                .span_mut(new_head, writable.head)?
                .iter_mut()
                .zip(values)
            {
                *slot = value.clone();
            }
            writable.head = new_head;
            writable.summary = summary;
            (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
            return Ok(());
        }
        let mut old_capacity = writable.buffer.data.capacity();
        let needs_grow = if writable
            .buffer
            .data
            .len()
            .checked_add(values.len())
            .is_none_or(|needed| needed > old_capacity)
        {
            if writable.head > 0 && new_len <= old_capacity {
                writable.compact_head(ctx)?;
                false
            } else {
                true
            }
        } else {
            false
        };
        if needs_grow {
            if let Some(limit) = ctx.options.limits.memory_bytes {
                let headroom = limit.saturating_sub(ctx.memory_used()) / size_of::<Value>();
                if new_len > headroom && old_capacity > len {
                    writable.compact_head(ctx)?;
                    writable.buffer.shrink_to_exact(ctx);
                    old_capacity = writable.buffer.data.capacity();
                }
            }
            let mut target = old_capacity.saturating_mul(2).max(new_len);
            if let Some(limit) = ctx.options.limits.memory_bytes {
                let headroom = limit.saturating_sub(ctx.memory_used()) / size_of::<Value>();
                if target > headroom {
                    target = new_len + headroom.saturating_sub(new_len) / 2;
                }
            }
            let mut out = Buffer::with_capacity(ctx, target)?;
            out.extend(ctx, writable.span(0, at)?)?;
            out.extend(ctx, values)?;
            out.extend(ctx, writable.tail(at)?)?;
            writable.buffer.replace_storage(ctx, out)?;
            writable.head = 0;
            ctx.grown_arrays |= writable.buffer.data.capacity() > new_len;
        } else {
            let tail_len = len - at;
            ctx.charge_each(tail_len as u64)?;
            let raw_before_extend = writable.buffer.data.len();
            if let Err(error) = writable.buffer.extend(ctx, values) {
                writable.buffer.data.truncate(raw_before_extend);
                return Err(error);
            }
            writable
                .as_mut_slice()
                .span_mut(at, new_len)?
                .rotate_right(values.len());
        }
        writable.summary = summary;
        (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
        Ok(())
    }

    pub(crate) fn fill_array(
        &mut self,
        ctx: &mut CallContext,
        start: usize,
        end: usize,
        value: &Value,
    ) -> Result<()> {
        let Kind::Array(heap) = &mut self.0 else {
            return Err(Error::new(ErrorKind::Type, "expected array"));
        };
        let len = heap.len();
        if start == end {
            return Ok(());
        }
        let new = value.depth() + 1;
        if new > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        let fill_len = end - start;
        let full = start == 0 && end == len;
        let heap_depth = usize::from(heap.depth);
        let summary = if full { Summary::PLAIN } else { heap.summary }.including(value);
        let (new_depth, new_at_max) = if full {
            (new, if new > 1 { len } else { 0 })
        } else if new > heap_depth {
            (new, fill_len)
        } else if new == heap_depth {
            let mut at_max = heap.at_max as usize;
            if heap_depth > 1 {
                for item in heap.span(start, end)? {
                    if item.depth() + 1 < heap_depth {
                        at_max = at_max.saturating_add(1);
                    }
                }
            }
            (heap_depth, at_max)
        } else {
            let mut at_max = heap.at_max as usize;
            let mut needs_rescan = false;
            for item in heap.span(start, end)? {
                if item.depth() + 1 == heap_depth {
                    if !needs_rescan && can_decrement_depth_count(at_max) {
                        at_max -= 1;
                    } else {
                        needs_rescan = true;
                    }
                }
            }
            if needs_rescan {
                let mut walked = 1;
                let mut count = 0;
                for item in heap.span(0, start)?.iter().chain(heap.span(end, len)?) {
                    ctx.charge(1)?;
                    let child = item.depth() + 1;
                    if child > walked {
                        walked = child;
                        count = 1;
                    } else if child == walked && walked > 1 {
                        count += 1;
                    }
                }
                let depth = walked.max(new);
                let count = if depth == walked {
                    count
                        + if new == walked && walked > 1 {
                            fill_len
                        } else {
                            0
                        }
                } else {
                    fill_len
                };
                (depth, count)
            } else {
                (heap_depth, at_max)
            }
        };
        if Arc::get_mut(heap).is_none() || (ctx.preserve_on_depth_drop() && new_depth < heap_depth)
        {
            let mut out = Buffer::with_capacity(ctx, len)?;
            out.extend(ctx, heap.span(0, start)?)?;
            let chunk = crate::budget::CHUNK / size_of::<Value>();
            let mut remaining = fill_len;
            while remaining > 0 {
                let count = remaining.min(chunk);
                ctx.charge_each(count as u64)?;
                for _ in 0..count {
                    out.data.push(value.clone());
                }
                remaining -= count;
            }
            out.extend(ctx, heap.span(end, len)?)?;
            let updated = Self(Kind::Array(Heap::new(
                ctx, out, new_depth, new_at_max, summary,
            )?));
            ctx.replace_value(self, updated);
            return Ok(());
        }
        // Charge all fill work before writing so quota/cancellation failures leave
        // the array untouched for rollback-safe mutations.
        ctx.charge_each(fill_len as u64)?;
        let writable =
            Arc::get_mut(heap).ok_or(crate::checked::violation("array must be uniquely owned"))?;
        for slot in writable.as_mut_slice().span_mut(start, end)? {
            *slot = value.clone();
        }
        writable.summary = summary;
        (writable.depth, writable.at_max) = pack_depth_count(new_depth, new_at_max);
        Ok(())
    }

    pub(crate) fn keep_array_range(
        &mut self,
        ctx: &mut CallContext,
        start: usize,
        end: usize,
    ) -> Result<()> {
        let Kind::Array(heap) = &mut self.0 else {
            return Err(crate::checked::internal("array slicing requires an array"));
        };
        let len = heap.len();
        let length = end - start;
        if start == 0 && end == len {
            return Ok(());
        }
        if length == 0 || length < heap.buffer.data.capacity() / 4 || Arc::get_mut(heap).is_none() {
            let mut buffer = Buffer::with_capacity(ctx, length)?;
            buffer.extend(ctx, heap.span(start, end)?)?;
            let updated = Self::from_array(ctx, buffer)?;
            ctx.replace_value(self, updated);
            return Ok(());
        }
        let heap_depth = usize::from(heap.depth);
        let mut at_max = heap.at_max as usize;
        let mut needs_rescan = false;
        let mut remove_depth = |child_depth: usize| {
            if heap_depth > 1 && child_depth + 1 == heap_depth {
                if !needs_rescan && can_decrement_depth_count(at_max) {
                    at_max -= 1;
                } else {
                    needs_rescan = true;
                }
            }
        };
        for item in heap.span(0, start)? {
            remove_depth(item.depth());
        }
        for item in heap.span(end, len)? {
            remove_depth(item.depth());
        }
        for _ in 0..(len - length) {
            ctx.charge(1)?;
        }
        let (new_depth, new_at_max) = if needs_rescan {
            depth_count(ctx, heap.span(start, end)?)?
        } else {
            (heap_depth, at_max)
        };
        if ctx.preserve_on_depth_drop() && new_depth < heap_depth {
            let mut buffer = Buffer::with_capacity(ctx, length)?;
            buffer.extend(ctx, heap.span(start, end)?)?;
            let updated = Self::from_array(ctx, buffer)?;
            ctx.replace_value(self, updated);
            return Ok(());
        }
        let writable = Arc::get_mut(heap).ok_or(crate::checked::violation(
            "array slice must be uniquely owned",
        ))?;
        if start != 0 {
            let old_head = writable.head;
            for slot in writable.buffer.data.span_mut(old_head, old_head + start)? {
                *slot = Value::nil();
            }
            writable.head = old_head + start;
        }
        writable.buffer.data.truncate(writable.head + length);
        if needs_rescan || heap_depth > 1 {
            (writable.depth, writable.at_max) = pack_depth_count(new_depth, new_at_max);
        }
        ctx.grown_arrays |= writable.head > 0 || length < writable.buffer.data.capacity() / 2;
        Ok(())
    }
    pub(crate) fn delete_hash(&mut self, ctx: &mut CallContext, key: &Value) -> Result<Self> {
        let Kind::Hash(hash) = &mut self.0 else {
            return Err(crate::checked::internal("hash deletion requires a hash"));
        };
        let Some(index) = hash.find(ctx, key.require_bytes()?)? else {
            return Ok(Self::nil());
        };
        let (removed, old) = Hash::remove_preserving(ctx, hash, index)?;
        if let Some(old) = old {
            ctx.depth_drop_backup = Some(Self(Kind::Hash(old)));
        }
        Ok(removed)
    }
    pub(crate) fn set_array_index(
        &mut self,
        ctx: &mut CallContext,
        index: usize,
        value: Value,
        detached_depth: Option<usize>,
    ) -> Result<()> {
        let Kind::Array(heap) = &mut self.0 else {
            return Err(Error::new(ErrorKind::Type, "expected array"));
        };
        let old = detached_depth.unwrap_or(heap.at(index)?.depth()) + 1;
        let new = value.depth() + 1;
        let heap_depth = usize::from(heap.depth);
        let mut depth = heap_depth.max(new);
        let mut at_max = heap.at_max as usize;
        if new > heap_depth {
            // The new element is deeper than any current maximum, so it is
            // the only one at the new maximum.
            at_max = 1;
        } else if old == heap_depth && heap_depth > 1 && new < heap_depth {
            // The overwritten element sat at the maximum and the new one is
            // shallower. Only walk for a new maximum when it was the last
            // one; otherwise the count alone says the maximum stands.
            if can_decrement_depth_count(at_max) {
                at_max -= 1;
            } else {
                let (walked, count) = heap.rescan_depth_without(ctx, index)?;
                depth = walked.max(new);
                at_max = if depth == walked {
                    count + usize::from(new == walked && walked > 1)
                } else {
                    1
                };
            }
        } else if new == depth && depth > 1 && old != depth {
            // The new element joins the current maximum without replacing
            // one there.
            at_max += 1;
        }
        if depth > ctx.depth_limit() {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        let len = heap.len();
        if Arc::get_mut(heap).is_none() || (ctx.preserve_on_depth_drop() && depth < heap_depth) {
            let mut buffer = Buffer::with_capacity(ctx, len)?;
            buffer.extend(ctx, heap.as_slice())?;
            let summary = heap.summary.including(&value);
            *buffer.at_mut(index)? = value;
            let updated = Self(Kind::Array(Heap::new(ctx, buffer, depth, at_max, summary)?));
            ctx.replace_value(self, updated);
            return Ok(());
        }
        let writable =
            Arc::get_mut(heap).ok_or(crate::checked::violation("array must be uniquely owned"))?;
        writable.replace_child(index, value)?;
        (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
        Ok(())
    }
    /// Appends `right` onto `self[raw]` in place when this array is uniquely
    /// owned and slot `index` still holds `left`, preserving depth invariants.
    pub(crate) fn try_add_array_index(
        &mut self,
        ctx: &mut CallContext,
        raw: i64,
        left: Value,
        right: &Value,
    ) -> Result<std::result::Result<Value, Value>> {
        let Kind::Array(heap) = &mut self.0 else {
            return Ok(Err(left));
        };
        let Some(writable) = Arc::get_mut(heap) else {
            return Ok(Err(left));
        };
        let len = writable.len();
        let Some(index) = crate::ops::normalized(raw, len) else {
            return Ok(Err(left));
        };
        if index >= len {
            return Ok(Err(left));
        }
        let slot = writable.at_mut(index)?;
        let (old_depth, new_depth) =
            match crate::ops::add_slot(ctx, slot, left, right, Some(ctx.depth_limit()))? {
                Ok(depths) => depths,
                Err(left) => return Ok(Err(left)),
            };
        let updated = slot.clone();
        writable.summary = writable.summary.including(&updated);
        if new_depth > old_depth {
            let (depth, at_max) = grow_depth_count(
                usize::from(writable.depth),
                writable.at_max as usize,
                old_depth,
                new_depth,
            );
            (writable.depth, writable.at_max) = pack_depth_count(depth, at_max);
        }
        Ok(Ok(updated))
    }

    /// Returns a container's address when more owners than the source and
    /// the walk's own handles exist. The source must stay live for the walk.
    pub(crate) fn shared_container(&self, unique_owners: usize) -> Option<std::num::NonZeroUsize> {
        let address = match &self.0 {
            Kind::Array(array) if Arc::strong_count(array) > unique_owners => {
                Arc::as_ptr(array).addr()
            }
            Kind::Hash(hash) if Arc::strong_count(hash) > unique_owners => Arc::as_ptr(hash).addr(),
            _ => return None,
        };
        std::num::NonZeroUsize::new(address)
    }
    pub(crate) fn depth(&self) -> usize {
        match &self.0 {
            Kind::Array(h) => usize::from(h.depth),
            Kind::Hash(h) => usize::from(h.depth),
            _ => 0,
        }
    }
    pub(crate) fn require_byte_storage(&self) -> Result<&Bytes> {
        self.byte_storage()
            .ok_or_else(|| Error::new(ErrorKind::Type, "expected string or symbol"))
    }
    pub(crate) fn require_bytes(&self) -> Result<&[u8]> {
        self.require_byte_storage().map(Bytes::data)
    }
    /// Returns the entry name a hash key addresses. A key is a string; every
    /// other kind is rejected, naming what a key must be.
    pub(crate) fn hash_key(&self) -> Result<&[u8]> {
        self.hash_key_storage(None::<&str>).map(Bytes::data)
    }
    /// Like [`Self::hash_key`], naming the member input that supplied the key, as
    /// in `hash.fetch key is an`. The site is rendered only on failure.
    pub(crate) fn hash_key_for(&self, site: impl fmt::Display) -> Result<&[u8]> {
        self.hash_key_storage(Some(site)).map(Bytes::data)
    }
    pub(crate) fn hash_key_storage(&self, site: Option<impl fmt::Display>) -> Result<&Bytes> {
        match &self.0 {
            Kind::Bytes(bytes) => Ok(bytes),
            _ => Err(Error::new(
                ErrorKind::Type,
                match site {
                    Some(site) => format!("{site} unsupported hash key: {}", UnsupportedKey(self)),
                    None => UnsupportedKey(self).to_string(),
                },
            )),
        }
    }
    /// Returns the name of the key a string or symbol becomes, where a member
    /// such as `group_by` or `to_h` builds keys from either. `site` names the
    /// input on failure.
    pub(crate) fn key_name_for(&self, site: impl fmt::Display) -> Result<&[u8]> {
        self.as_bytes().ok_or_else(|| {
            Error::new(
                ErrorKind::Type,
                format!("{site} unsupported hash key: {}", UnsupportedKey(self)),
            )
        })
    }
    pub(crate) fn require_int(&self) -> Result<i64> {
        self.as_int()
            .ok_or_else(|| Error::new(ErrorKind::Type, "expected integer"))
    }
}

impl CallContext {
    /// Parses an integer in base 2 through 36, charging conversion work and retained storage.
    pub fn parse_integer(&mut self, text: &str, radix: u32) -> Result<Value> {
        let result = crate::integer::parse(self, text.as_bytes(), radix);
        self.latch_internal(result)
    }

    /// Imports a host value, sharing immutable bytes and charging retained storage to this call.
    ///
    /// Containers are copied iteratively; the traversal frames are charged to this call and
    /// released together with any partial result when the import fails.
    #[inline]
    pub fn import(&mut self, value: &Value) -> Result<Value> {
        // Immediates hold no storage, so importing one only charges its step.
        if matches!(
            value.0,
            Kind::Nil
                | Kind::Builtin(_)
                | Kind::Bool(_)
                | Kind::Int(_)
                | Kind::Float(_)
                | Kind::Money(_)
                | Kind::Duration(_)
                | Kind::Time(_)
        ) {
            self.charge(1)?;
            return Ok(value.clone());
        }
        let result = self.import_value(value, false);
        self.latch_internal(result)
    }

    /// Imports source-heap references rooted in temporarily allocated containers.
    pub(crate) fn import_rooted(&mut self, value: &Value) -> Result<Value> {
        self.import_value(value, true)
    }

    /// Copies mutable state with a fresh graph memo, preserving aliases and cycles
    /// within this snapshot without sharing the invocation's ordinary import cache.
    pub(crate) fn snapshot(&mut self, value: &Value) -> Result<Value> {
        let mut values = [value.clone()];
        self.snapshot_values(&mut values)?;
        Ok(std::mem::take(&mut values[0]))
    }

    /// Copies several roots with one memo, so aliases crossing argument slots survive.
    pub(crate) fn snapshot_values(&mut self, values: &mut [Value]) -> Result<()> {
        self.checkpoint()?;
        debug_assert!(!self.importing_objects);
        let previous = self
            .snapshot_objects
            .replace(crate::objects::Snapshots::new());
        let result = values.iter_mut().try_for_each(|value| {
            *value = self.import_rooted(value)?;
            Ok(())
        });
        self.snapshot_objects = previous;
        result
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render::display(self, f)
    }
}

/// The reason a value cannot key a hash, naming its kind. A symbol becomes a
/// key only where a member builds keys, so a lookup refuses it.
struct UnsupportedKey<'a>(&'a Value);

impl fmt::Display for UnsupportedKey<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let allowed = if matches!(self.0.0, Kind::Symbol(_)) {
            "strings"
        } else {
            "strings or symbols"
        };
        write!(
            f,
            "unsupported hash key type {}: hash keys must be {allowed}; convert the key with to_s",
            self.0.type_name()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn array_growth_can_drop_a_spare_slot_but_never_exceed_the_quota() {
        let minimum = Heap::<Value>::header_bytes() + (2 + 3) * size_of::<Value>();
        for limit in [minimum, minimum - 1] {
            let mut ctx = CallContext::new(CallOptions::default());
            ctx.options.limits.memory_bytes = Some(limit);
            let mut items = ctx.array(&[Value::int(1), Value::int(2)]).unwrap();
            let result = items.extend_array(&mut ctx, &[Value::int(3)]);
            if limit == minimum {
                result.unwrap();
                assert_eq!(items.as_array().unwrap().len(), 3);
                assert_eq!(ctx.stats().peak_memory_bytes, minimum);
            } else {
                assert_eq!(result.unwrap_err().kind, ErrorKind::Memory);
                assert_eq!(items.as_array().unwrap().len(), 2);
            }
            drop(items);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn array_growth_clamps_headroom_to_exact_quota_edge() {
        for (budget_slots, extra_bytes) in
            [(250usize, 0usize), (251, 0), (251, size_of::<Value>() - 1)]
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let initial = vec![Value::int(1); 100];
            let mut items = ctx.array(&initial).unwrap();
            let limit =
                Heap::<Value>::header_bytes() + budget_slots * size_of::<Value>() + extra_bytes;
            ctx.options.limits.memory_bytes = Some(limit);

            let max_exact_len = budget_slots.div_ceil(2);
            let mut retained = ctx.stats().retained_memory_bytes;
            let mut resizes = 0usize;
            while items.as_array().unwrap().len() < max_exact_len {
                items.extend_array(&mut ctx, &[Value::int(2)]).unwrap();
                let next_retained = ctx.stats().retained_memory_bytes;
                if next_retained != retained {
                    resizes += 1;
                    retained = next_retained;
                }
            }
            assert_eq!(resizes, 1);
            assert_eq!(
                retained,
                Heap::<Value>::header_bytes() + max_exact_len * size_of::<Value>()
            );
            assert_eq!(items.as_array().unwrap().len(), max_exact_len);
            assert!(ctx.stats().peak_memory_bytes <= limit);

            // The next push crosses the exact quota edge and must fail with Memory.
            let retained_before = ctx.stats().retained_memory_bytes;
            let err = items.extend_array(&mut ctx, &[Value::int(3)]).unwrap_err();
            assert_eq!(err.kind, ErrorKind::Memory);
            assert_eq!(items.as_array().unwrap().len(), max_exact_len);
            assert_eq!(ctx.stats().retained_memory_bytes, retained_before);
            drop(items);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }

        // push_loop still caps speculative growth by remaining iterations under a limit.
        let mut ctx = CallContext::new(CallOptions::default());
        let initial = vec![Value::int(1); 100];
        let mut items = ctx.array(&initial).unwrap();
        ctx.options.limits.memory_bytes =
            Some(Heap::<Value>::header_bytes() + 260 * size_of::<Value>());
        items.push_loop(&mut ctx, &[Value::int(2)], 4).unwrap();
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array");
        };
        assert_eq!(heap.buffer.data.len(), 101);
        assert_eq!(heap.buffer.data.capacity(), 105);
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn array_growth_reclaims_speculative_slack_for_larger_appends() {
        // 100-slot array under 250-slot budget: 1-slot push grows with slack to 125;
        // a follow-up 26-slot or exact-edge 48-slot append (101 + 149 = 250) must
        // succeed by reclaiming slack first, while 49 slots (101 + 150 = 251) fails.
        for (second_len, should_succeed) in [(26usize, true), (48, true), (49, false)] {
            let mut ctx = CallContext::new(CallOptions::default());
            let initial = vec![Value::int(1); 100];
            let mut items = ctx.array(&initial).unwrap();
            let limit = Heap::<Value>::header_bytes() + 250 * size_of::<Value>();
            ctx.options.limits.memory_bytes = Some(limit);

            items.extend_array(&mut ctx, &[Value::int(2)]).unwrap();
            assert_eq!(items.as_array().unwrap().len(), 101);
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                Heap::<Value>::header_bytes() + 125 * size_of::<Value>()
            );

            let extra = vec![Value::int(3); second_len];
            let result = items.extend_array(&mut ctx, &extra);
            if should_succeed {
                result.unwrap();
                assert_eq!(items.as_array().unwrap().len(), 101 + second_len);
                assert!(ctx.stats().peak_memory_bytes <= limit);
            } else {
                assert_eq!(result.unwrap_err().kind, ErrorKind::Memory);
                assert_eq!(items.as_array().unwrap().len(), 101);
                assert!(ctx.stats().peak_memory_bytes <= limit);
            }
            drop(items);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn array_shrink_hysteresis_avoids_thrashing_and_trims_on_return() {
        let mut ctx = CallContext::new(CallOptions::default());
        let initial: Vec<Value> = (0..64).map(Value::int).collect();
        let mut items = ctx.array(&initial).unwrap();
        items = items.push(&mut ctx, &[Value::int(64)]).unwrap();
        let cap_after_grow = match &items.0 {
            Kind::Array(heap) => heap.buffer.data.capacity(),
            _ => panic!("expected array"),
        };
        assert_eq!(cap_after_grow, 128);
        let ptr_after_grow = items.as_array().unwrap().as_ptr();

        // Alternating push + pop + pop drains from 65 down to 32 without reallocating.
        while items.as_array().unwrap().len() > 32 {
            items = items.push(&mut ctx, &[Value::int(0)]).unwrap();
            let len = items.as_array().unwrap().len();
            items.keep_array_range(&mut ctx, 0, len - 1).unwrap();
            let len = items.as_array().unwrap().len();
            items.keep_array_range(&mut ctx, 0, len - 1).unwrap();
            assert_eq!(items.as_array().unwrap().as_ptr(), ptr_after_grow);
        }
        assert_eq!(items.as_array().unwrap().len(), 32);

        // One more pop crosses len < cap / 4 (31 < 32) and shrinks to exact length.
        items.keep_array_range(&mut ctx, 0, 31).unwrap();
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array");
        };
        assert_eq!(heap.buffer.data.len(), 31);
        assert_eq!(heap.buffer.data.capacity(), 31);
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // An exact-sized array popped into [cap/4, cap/2) marks grown_arrays so
        // completion cleanup trims it back to exact length.
        let mut ctx = CallContext::new(CallOptions::default());
        let initial: Vec<Value> = (0..16).map(Value::int).collect();
        let mut items = ctx.array(&initial).unwrap();
        assert!(!ctx.grown_arrays);
        items.keep_array_range(&mut ctx, 0, 6).unwrap();
        assert!(ctx.grown_arrays);
        items.shrink_grown_buffers(&ctx);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            Heap::<Value>::header_bytes() + 6 * size_of::<Value>()
        );
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn array_shift_uses_head_offset_drops_immediately_and_compacts_in_place() {
        // Shifted elements are dropped immediately and head advances in O(1) steps.
        let mut ctx = CallContext::new(CallOptions::default());
        let nested: Vec<Value> = (0..16)
            .map(|i| ctx.array(&vec![Value::int(i); 32]).unwrap())
            .collect();
        let mut items = ctx.array(&nested).unwrap();
        drop(nested);
        let retained_before = ctx.stats().retained_memory_bytes;
        let child_bytes = Heap::<Value>::header_bytes() + 32 * size_of::<Value>();
        let steps_before = ctx.stats().steps;
        items.keep_array_range(&mut ctx, 1, 16).unwrap();
        assert_eq!(ctx.stats().steps - steps_before, 1);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            retained_before - child_bytes
        );
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.head, 1);
        assert_eq!(heap.len(), 15);
        assert!(ctx.grown_arrays);

        // Completion cleanup compacts head back to 0 and trims capacity to exact len.
        items.shrink_grown_buffers(&ctx);
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.head, 0);
        assert_eq!(heap.buffer.data.capacity(), 15);
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // Steady-state FIFO queue (push + shift) compacts in-place without reallocating
        // once capacity >= 2 * len.
        let mut ctx = CallContext::new(CallOptions::default());
        let initial: Vec<Value> = (0..64).map(Value::int).collect();
        let mut queue = ctx.array(&initial).unwrap();
        queue = queue.push(&mut ctx, &[Value::int(64)]).unwrap();
        let cap = match &queue.0 {
            Kind::Array(heap) => heap.buffer.data.capacity(),
            _ => panic!("expected array"),
        };
        assert_eq!(cap, 128);
        // Drain to 40 elements (still >= cap/4 = 32), then run 500 push+shift cycles.
        queue.keep_array_range(&mut ctx, 25, 65).unwrap();
        let retained_steady = ctx.stats().retained_memory_bytes;
        let base_ptr = match &queue.0 {
            Kind::Array(heap) => heap.buffer.data.as_ptr(),
            _ => panic!("expected array"),
        };
        for i in 0..500_i64 {
            queue = queue.push(&mut ctx, &[Value::int(100 + i)]).unwrap();
            let len = queue.as_array().unwrap().len();
            queue.keep_array_range(&mut ctx, 1, len).unwrap();
            let Kind::Array(heap) = &queue.0 else {
                panic!("expected array")
            };
            assert_eq!(heap.buffer.data.as_ptr(), base_ptr);
            assert_eq!(ctx.stats().retained_memory_bytes, retained_steady);
        }
        assert_eq!(queue.as_array().unwrap().len(), 40);
        assert_eq!(
            queue.as_array().unwrap().first().unwrap().as_int(),
            Some(560)
        );
        assert_eq!(
            queue.as_array().unwrap().last().unwrap().as_int(),
            Some(599)
        );
        drop(queue);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // Under zero remaining memory quota headroom, push into an array with head > 0
        // and new_len <= capacity compacts in-place instead of failing with Memory.
        let mut ctx = CallContext::new(CallOptions::default());
        let initial: Vec<Value> = (0..32).map(Value::int).collect();
        let mut items = ctx.array(&initial).unwrap();
        items.keep_array_range(&mut ctx, 4, 32).unwrap();
        let exact_used = ctx.stats().retained_memory_bytes;
        ctx.options.limits.memory_bytes = Some(exact_used);
        items = items
            .push(&mut ctx, &[Value::int(99), Value::int(100)])
            .unwrap();
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.head, 0);
        assert_eq!(heap.len(), 30);
        assert_eq!(ctx.stats().retained_memory_bytes, exact_used);
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn array_insert_reuses_capacity_and_front_head_slack() {
        // End-insert grows geometrically and matches push behavior.
        let mut ctx = CallContext::new(CallOptions::default());
        let mut items = Value::from_array(&mut ctx, Buffer::empty()).unwrap();
        let mut resizes = 0usize;
        let mut cap = 0usize;
        for i in 0..512_i64 {
            let len = items.as_array().unwrap().len();
            items.insert_array(&mut ctx, len, &[Value::int(i)]).unwrap();
            let next_cap = match &items.0 {
                Kind::Array(heap) => heap.buffer.data.capacity(),
                _ => panic!("expected array"),
            };
            if next_cap != cap {
                resizes += 1;
                cap = next_cap;
            }
        }
        assert!(resizes <= 12, "resizes={resizes}");
        assert_eq!(items.as_array().unwrap().len(), 512);

        // Middle insert with spare capacity shifts in place without reallocating.
        let base_ptr = match &items.0 {
            Kind::Array(heap) => heap.buffer.data.as_ptr(),
            _ => panic!("expected array"),
        };
        // Pop a few elements to guarantee spare capacity.
        items.keep_array_range(&mut ctx, 0, 500).unwrap();
        items
            .insert_array(&mut ctx, 250, &[Value::int(-1), Value::int(-2)])
            .unwrap();
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.buffer.data.as_ptr(), base_ptr);
        assert_eq!(heap.as_slice()[249].as_int(), Some(249));
        assert_eq!(heap.as_slice()[250].as_int(), Some(-1));
        assert_eq!(heap.as_slice()[251].as_int(), Some(-2));
        assert_eq!(heap.as_slice()[252].as_int(), Some(250));

        // Prepend after shift reuses front head slack in O(values.len()) without shifting.
        items.keep_array_range(&mut ctx, 5, 502).unwrap();
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.head, 5);
        let steps_before = ctx.stats().steps;
        items
            .insert_array(&mut ctx, 0, &[Value::int(1000), Value::int(1001)])
            .unwrap();
        assert!(
            ctx.stats().steps - steps_before <= 4,
            "steps={}",
            ctx.stats().steps - steps_before
        );
        let Kind::Array(heap) = &items.0 else {
            panic!("expected array")
        };
        assert_eq!(heap.head, 3);
        assert_eq!(heap.buffer.data.as_ptr(), base_ptr);
        assert_eq!(heap.as_slice()[0].as_int(), Some(1000));
        assert_eq!(heap.as_slice()[1].as_int(), Some(1001));
        assert_eq!(heap.as_slice()[2].as_int(), Some(5));
        drop(items);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn inline_bytes_and_symbols_have_no_cross_budget_storage() {
        let raw = [0xff, 0, b'a', 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        for length in 0..=raw.len() {
            let bytes = &raw[..length];
            for symbol in [false, true] {
                let mut first = CallContext::new(CallOptions::default());
                let mut second = CallContext::new(CallOptions::default());
                let inline = length <= Bytes::INLINE_CAPACITY;
                if inline {
                    first.options.limits.memory_bytes = Some(0);
                    second.options.limits.memory_bytes = Some(0);
                }
                let value = Value::copy_bytes(&mut first, bytes, symbol).unwrap();
                let imported = second.import(&value).unwrap();
                let constant = imported.compiler_constant();
                let copied = constant.clone();
                drop((constant, value, imported));
                assert_eq!(copied.as_bytes(), Some(bytes));
                assert_eq!(copied.type_name(), if symbol { "symbol" } else { "string" });
                assert_eq!(first.stats().peak_memory_bytes == 0, inline);
                assert_eq!(second.stats().peak_memory_bytes == 0, inline);
                assert_eq!(first.stats().retained_memory_bytes, 0);
                assert_eq!(second.stats().retained_memory_bytes, 0);
            }
        }
    }

    #[test]
    fn shared_bytes_have_independent_budget_lifetimes() {
        let mut first = CallContext::new(CallOptions::default());
        let original = first.bytes(&[b'x'; 8192]).unwrap();
        let mut second = CallContext::new(CallOptions::default());
        let imported = second.import(&original).unwrap();
        assert_eq!(
            original.as_bytes().unwrap().as_ptr(),
            imported.as_bytes().unwrap().as_ptr()
        );
        assert!(first.stats().retained_memory_bytes >= 8192);
        let retained = second.stats().retained_memory_bytes;
        assert!(retained >= 8192);
        let alias = second.import(&imported).unwrap();
        assert_eq!(second.stats().retained_memory_bytes, retained);
        drop(original);
        assert_eq!(first.stats().retained_memory_bytes, 0);
        assert_eq!(imported.as_bytes().unwrap(), &[b'x'; 8192]);
        drop(imported);
        assert_eq!(second.stats().retained_memory_bytes, retained);
        drop(alias);
        assert_eq!(second.stats().retained_memory_bytes, 0);
    }
}

impl Heap<Value> {
    /// Scratch: appends a scalar without growing; false when it would copy or grow.
    #[inline(always)]
    pub(crate) fn quick_push(self: &mut Arc<Self>, v: Value) -> bool {
        let Some(h) = Arc::get_mut(self) else { return false };
        let n = h.buffer.data.len();
        if n - h.head <= 4 || n == h.buffer.data.capacity() || h.depth == 0 { return false; }
        if h.depth == 1 { h.at_max = h.at_max.wrapping_add(0); }
        h.buffer.data.push(v);
        true
    }
}
