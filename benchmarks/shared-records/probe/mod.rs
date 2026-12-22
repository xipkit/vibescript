// This module is compiled only in the benchmark's copy of the library.
use super::super::accounting::{Context, Steps};
use super::{Parser, batched, indexed};
use crate::{
    CallContext, CallOptions, Error, ErrorKind, Limits, Result, Value,
    budget::{Buffer, Charge, ContainerBuffer},
    hash::{Hash, INDEX_THRESHOLD},
    value::{Heap, Summary},
};
use std::{mem::size_of, sync::Arc};

mod measure;
mod mutation;

fn context() -> CallContext {
    CallContext::new(CallOptions {
        limits: Limits {
            memory_bytes: Some(64 << 20),
            steps: Some(5_000_000),
            ..Limits::default()
        },
        ..CallOptions::default()
    })
}

const COUNTERS: usize = 2 * size_of::<usize>();
const WIDTH: usize = INDEX_THRESHOLD - 1;
type Fields = Arc<ContainerBuffer<Value>>;

fn fields(ctx: &mut CallContext, keys: &[Value]) -> Result<Fields> {
    let mut names = Buffer::with_capacity(ctx, keys.len())?.into_container();
    names.reserve_header(ctx, size_of::<ContainerBuffer<Value>>() + COUNTERS)?;
    names.data.extend_from_slice(keys);
    Ok(Arc::new(names))
}

// Include the metadata a VM container needs, even for these shallow JSON trees.
struct Metadata {
    depth: u16,
    _at_max: u32,
    _summary: Summary,
    _parent: Option<Slot>,
}

impl Metadata {
    fn of<'a>(values: impl Iterator<Item = &'a Slot>) -> Self {
        let (mut depth, mut count) = (1, 0);
        for value in values {
            let child = value.depth() + 1;
            if child > depth {
                (depth, count) = (child, 1);
            } else if child == depth && depth > 1 {
                count += 1;
            }
        }
        Self {
            depth,
            _at_max: count,
            _summary: Summary::PLAIN,
            _parent: None,
        }
    }
}

struct Container<T> {
    entries: ContainerBuffer<T>,
    meta: Metadata,
    _head_or_index: usize,
}

impl<T> Container<T> {
    fn new(ctx: &mut CallContext, data: Buffer<T>, meta: Metadata) -> Result<Arc<Self>> {
        let mut entries = data.into_container();
        entries.reserve_header(ctx, size_of::<Self>() + COUNTERS)?;
        Ok(Arc::new(Self {
            entries,
            meta,
            _head_or_index: 0,
        }))
    }
}

struct Row<const N: usize> {
    names: Fields,
    values: [Slot; N],
    meta: Metadata,
    _charge: Option<Charge>,
}

impl<const N: usize> Row<N> {
    fn new(ctx: &mut CallContext, names: Fields, values: [Slot; N]) -> Result<Arc<Self>> {
        assert_eq!(names.data.len(), N);
        let charge = ctx.reserve(size_of::<Self>() + COUNTERS)?;
        Ok(Arc::new(Self {
            names,
            meta: Metadata::of(values.iter()),
            values,
            _charge: charge,
        }))
    }
}

type Pair = (Value, Slot);

// Sized Arcs keep both the handle and all child slots at 16 bytes. Dispatch
// once per row, then walk the same pair or split slices for every width.
macro_rules! widths {
    ($($variant:ident = $n:literal),+) => {
        #[derive(Clone)]
        enum Slot {
            Scalar(Value),
            Array(Arc<Container<Slot>>),
            Pairs(Arc<Container<Pair>>),
            $($variant(Arc<Row<$n>>)),+
        }

        impl Slot {
            fn record(ctx: &mut CallContext, names: Fields, mut pairs: Buffer<Pair>) -> Result<Self> {
                let n = pairs.data.len();
                let mut values = pairs.data.drain(..).map(|(_, value)| value);
                match n {
                    $($n => Ok(Self::$variant(Row::new(ctx, names,
                        std::array::from_fn(|_| values.next().unwrap()))?)),)+
                    _ => Err(Error::new(ErrorKind::Argument, "unsupported record width")),
                }
            }

            fn split(&self) -> Option<(&Fields, &[Slot])> {
                match self {
                    $(Self::$variant(row) => Some((&row.names, &row.values)),)+
                    _ => None,
                }
            }

            fn depth(&self) -> u16 {
                match self {
                    Self::Scalar(_) => 0,
                    Self::Array(a) => a.meta.depth,
                    Self::Pairs(p) => p.meta.depth,
                    $(Self::$variant(row) => row.meta.depth),+
                }
            }
        }
    };
}

widths!(
    One = 1,
    Two = 2,
    Three = 3,
    Four = 4,
    Five = 5,
    Six = 6,
    Seven = 7,
    Eight = 8,
    Nine = 9,
    Ten = 10,
    Eleven = 11,
    Twelve = 12,
    Thirteen = 13,
    Fourteen = 14,
    Fifteen = 15
);

const _: () = {
    assert!(size_of::<Slot>() == size_of::<Value>());
    assert!(size_of::<Container<Pair>>() == size_of::<Hash>());
    assert!(size_of::<Container<Slot>>() == size_of::<Heap<Value>>());
    assert!(WIDTH == 15);
};

#[derive(Default)]
struct Candidate {
    keys: [Value; WIDTH],
    shared: Option<Fields>,
}

// Freeze a slot on its first repeat. Even a stream of distinct pairs
// repeated twice can create at most WIDTH descriptors in one parse.
#[derive(Default)]
struct Cache([Option<Candidate>; WIDTH]);

impl Cache {
    fn finish(&mut self, ctx: &mut CallContext, pairs: Buffer<Pair>) -> Result<Slot> {
        let n = pairs.data.len();
        if n == 0 || n > WIDTH {
            return ordinary(ctx, pairs);
        }
        for (key, _) in &pairs.data {
            if !key.require_byte_storage()?.is_inline() {
                return ordinary(ctx, pairs);
            }
        }
        let candidate = self.0[n - 1].get_or_insert_with(Candidate::default);
        let keys = &mut candidate.keys[..n];
        if pairs
            .data
            .iter()
            .zip(keys.iter())
            .any(|((k, _), old)| k.as_bytes() != old.as_bytes())
        {
            if candidate.shared.is_none() {
                for ((key, _), slot) in pairs.data.iter().zip(keys) {
                    *slot = key.clone();
                }
            }
            return ordinary(ctx, pairs);
        }
        let names = match &candidate.shared {
            Some(names) => names.clone(),
            None => {
                let names = fields(ctx, keys)?;
                candidate.shared = Some(names.clone());
                names
            }
        };
        Slot::record(ctx, names, pairs)
    }
}

fn ordinary(ctx: &mut CallContext, pairs: Buffer<Pair>) -> Result<Slot> {
    let meta = Metadata::of(pairs.data.iter().map(|(_, value)| value));
    Ok(Slot::Pairs(Container::new(ctx, pairs, meta)?))
}

// Both arms use the VM's scanner, number and string parsers, key cache,
// reservations and work counters. Only the container loop is local. This
// probe accepts the small, shallow objects in the fixtures, not arbitrary JSON.
fn parse<const SHARE: bool>(ctx: &mut CallContext, input: &[u8]) -> Result<Slot> {
    let index = indexed(input);
    if batched(input, index) {
        document::<true, SHARE, _>(Steps::new(ctx, input.len()), input)
    } else if index {
        document::<true, SHARE, _>(ctx, input)
    } else {
        document::<false, SHARE, _>(ctx, input)
    }
}

fn document<const INDEX: bool, const SHARE: bool, C: Context>(
    ctx: C,
    input: &[u8],
) -> Result<Slot> {
    let mut parser = Parser::with_index(ctx, input, INDEX);
    let mut cache = SHARE.then(Cache::default);
    let value = read::<INDEX, _>(&mut parser, &mut cache, 0)?;
    parser.space()?;
    if !parser.finished() {
        return Err(Error::new(ErrorKind::Json, "trailing input"));
    }
    Ok(value)
}

fn read<const INDEX: bool, C: Context>(
    p: &mut Parser<'_, '_, C>,
    cache: &mut Option<Cache>,
    depth: usize,
) -> Result<Slot> {
    if depth > 8 {
        return Err(Error::new(ErrorKind::Recursion, "probe depth exceeded"));
    }
    p.space_with::<INDEX>()?;
    if p.take::<INDEX>(b'[')? {
        p.ctx.charge(1)?;
        let mut items = Buffer::empty();
        p.space_with::<INDEX>()?;
        if !p.take::<INDEX>(b']')? {
            loop {
                let value = read::<INDEX, _>(p, cache, depth + 1)?;
                items.push(&mut p.ctx, value)?;
                p.space_with::<INDEX>()?;
                if p.take::<INDEX>(b']')? {
                    break;
                }
                if !p.take::<INDEX>(b',')? {
                    return Err(Error::new(ErrorKind::Json, "expected array separator"));
                }
            }
        }
        p.ctx.charge_each(items.data.len() as u64)?;
        let meta = Metadata::of(items.data.iter());
        return Ok(Slot::Array(Container::new(&mut p.ctx, items, meta)?));
    }
    if !p.take::<INDEX>(b'{')? {
        let scalar = p
            .start::<INDEX, false, false>(&mut Buffer::empty())?
            .ok_or_else(|| Error::new(ErrorKind::Json, "expected scalar"))?;
        return Ok(Slot::Scalar(scalar));
    }
    p.ctx.charge(1)?;
    let mut pairs = Buffer::empty();
    p.space_with::<INDEX>()?;
    if !p.take::<INDEX>(b'}')? {
        loop {
            let key = p.key::<INDEX, false>()?;
            let value = read::<INDEX, _>(p, cache, depth + 1)?;
            if insert(&mut p.ctx, &mut pairs, key, value)? && INDEX {
                p.clear_strings();
            }
            p.space_with::<INDEX>()?;
            if p.take::<INDEX>(b'}')? {
                break;
            }
            if !p.take::<INDEX>(b',')? {
                return Err(Error::new(ErrorKind::Json, "expected object separator"));
            }
        }
    }
    match cache {
        Some(cache) => cache.finish(&mut p.ctx, pairs),
        None => ordinary(&mut p.ctx, pairs),
    }
}

fn insert(
    ctx: &mut CallContext,
    pairs: &mut Buffer<Pair>,
    key: Value,
    value: Slot,
) -> Result<bool> {
    ctx.charge(1)?;
    // At the index boundary Hash prepares a hash even for a replacement.
    let bytes = key.require_byte_storage()?;
    if pairs.data.len() == WIDTH {
        for chunk in bytes.data().chunks(crate::budget::CHUNK) {
            ctx.work_bytes(chunk.len())?;
        }
    }
    for (i, (name, old)) in pairs.data.iter().enumerate() {
        ctx.charge(1)?;
        if name.require_byte_storage()?.equal_inline(ctx, bytes)? {
            if old.depth() > value.depth()
                && pairs
                    .data
                    .iter()
                    .enumerate()
                    .all(|(j, (_, other))| i == j || other.depth() < old.depth())
            {
                ctx.charge_each(pairs.data.len() as u64)?;
            }
            pairs.data[i].1 = value;
            return Ok(true);
        }
    }
    if pairs.data.len() == WIDTH {
        return Err(Error::new(
            ErrorKind::Argument,
            "indexed object outside probe",
        ));
    }
    pairs.push(ctx, (key, value))?;
    Ok(false)
}
