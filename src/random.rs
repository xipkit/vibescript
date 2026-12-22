use crate::checked::Checked;
use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    budget::{Buffer, Charge},
    numeric::{to_i64, to_usize, wrapped},
    value::{Bytes, Kind},
};
use std::{
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

mod data;
mod seeded;
pub(crate) use seeded::Seeded;

pub(crate) type Source = Arc<dyn Fn(&mut CallContext, &mut [u8]) -> Result<usize> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Rand,
    Seed,
    Uuid,
    Id,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rand => "rand",
            Self::Seed => "srand",
            Self::Uuid => "uuid",
            Self::Id => "random_id",
        }
    }

    pub fn call(
        self,
        ctx: &mut CallContext,
        args: &[Value],
        keywords: &[(Value, Value)],
        block: bool,
    ) -> Result<Value> {
        ctx.checkpoint()?;
        if let Some(message) = self.misuse(args.len(), !keywords.is_empty(), block) {
            return Err(Error::new(ErrorKind::Argument, message));
        }
        match self {
            Self::Rand => rand(ctx, args.first()),
            Self::Seed => seed(ctx, args.first()),
            Self::Uuid => uuid(ctx),
            Self::Id => identifier(ctx, args.first()),
        }
    }

    fn misuse(self, arguments: usize, keywords: bool, block: bool) -> Option<&'static str> {
        let (keyword, blocked, excess) = match self {
            Self::Uuid if arguments > 0 => return Some("uuid does not take arguments"),
            Self::Uuid if keywords => return Some("uuid does not accept keyword arguments"),
            Self::Uuid => return block.then_some("uuid does not accept blocks"),
            _ if !keywords && !block && arguments <= 1 => return None,
            Self::Rand => (
                "rand does not take keyword arguments",
                "rand does not accept blocks",
                "rand expects at most one argument",
            ),
            Self::Seed => (
                "srand does not take keyword arguments",
                "srand does not accept blocks",
                "srand expects at most one seed",
            ),
            Self::Id => (
                "random_id does not accept keyword arguments",
                "random_id does not accept blocks",
                "random_id expects at most one length argument",
            ),
        };
        Some(if keywords {
            keyword
        } else if block {
            blocked
        } else {
            excess
        })
    }
}

fn read(ctx: &mut CallContext, mut output: &mut [u8]) -> Result<()> {
    let source = ctx.random_source.clone();
    while !output.is_empty() {
        ctx.charge(1)?;
        ctx.work_bytes(output.len())?;
        let read = if let Some(reader) = &source {
            reader(ctx, output)
        } else {
            let pool = match ctx.entropy.take() {
                Some(pool) => pool,
                None => Box::new(Pool::new(ctx.reserve(size_of::<Pool>())?)),
            };
            ctx.entropy
                .insert(pool)
                .fill(output)
                .map(|()| output.len())
                .map_err(|error| {
                    Error::new(ErrorKind::Host, format!("entropy source failed: {error}"))
                })
        };
        ctx.checkpoint()?;
        let count = read?;
        if count == 0 || count > output.len() {
            return Err(Error::new(
                ErrorKind::Host,
                "entropy source returned an invalid byte count",
            ));
        }
        output = output.split_at_mut(count).1;
    }
    Ok(())
}

/// Bytes read from the operating system per refill of a [`Pool`].
const POOL_BYTES: usize = 256;

/// Operating-system entropy read ahead for one call, so unseeded draws make
/// one system call per block rather than one per draw. The bytes are the
/// system's own, handed out in order; each is cleared once handed out and
/// none is shared with another call.
pub(crate) struct Pool {
    bytes: [u8; POOL_BYTES],
    next: usize,
    /// The call's charge for the pool, held for as long as it lives.
    _charge: Option<Charge>,
}

impl Pool {
    fn new(charge: Option<Charge>) -> Self {
        Self {
            bytes: [0; POOL_BYTES],
            next: POOL_BYTES,
            _charge: charge,
        }
    }

    /// Fills `output` from the pool, refilling it from the system as it
    /// runs out. A failed refill leaves the pool empty.
    fn fill(&mut self, output: &mut [u8]) -> std::result::Result<(), getrandom::Error> {
        for out in output {
            if self.next >= POOL_BYTES {
                getrandom::fill(&mut self.bytes)?;
                self.next = 0;
            }
            if let Some(byte) = self.bytes.get_mut(self.next) {
                *out = std::mem::take(byte);
            }
            self.next += 1;
        }
        Ok(())
    }
}

fn entropy(ctx: &mut CallContext) -> Result<u64> {
    let mut bytes = [0; 8];
    read(ctx, &mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

fn next(ctx: &mut CallContext) -> Result<u64> {
    ctx.charge(1)?;
    if let Some(random) = &mut ctx.random {
        Ok(random.next()?)
    } else {
        entropy(ctx)
    }
}

/// Draws a uniform integer below `bound` from the call's seeded sequence or its
/// entropy source, exactly as `rand(bound)` does, so array sampling shares the
/// call-local random state and its determinism under a fixed seed.
pub(crate) fn bounded(ctx: &mut CallContext, bound: u64) -> Result<u64> {
    debug_assert!(bound > 0);
    if ctx.random.is_some() && bound <= i64::MAX as u64 {
        if bound.is_power_of_two() {
            return Ok(next(ctx)? & (bound - 1));
        }
        let maximum = (i64::MAX as u64) - (1u64 << 63) % bound;
        loop {
            let raw = next(ctx)? & i64::MAX as u64;
            if raw <= maximum {
                return Ok(raw % bound);
            }
        }
    }
    let maximum = u64::MAX - bound.wrapping_neg() % bound;
    loop {
        let raw = next(ctx)?;
        if raw <= maximum {
            return Ok(raw % bound);
        }
    }
}

fn rand(ctx: &mut CallContext, argument: Option<&Value>) -> Result<Value> {
    match argument.map(|v| &v.0) {
        None | Some(Kind::Nil) => {
            if ctx.random.is_some() {
                loop {
                    let value = (next(ctx)? & i64::MAX as u64) as f64 / (1u64 << 63) as f64;
                    if value < 1.0 {
                        return Ok(Value::float(value));
                    }
                }
            } else {
                Ok(Value::float(
                    (entropy(ctx)? >> 11) as f64 / (1u64 << 53) as f64,
                ))
            }
        }
        Some(Kind::Int(bound)) if *bound > 0 => {
            Ok(Value::int(to_i64(bounded(ctx, bound.unsigned_abs())?)))
        }
        Some(Kind::Int(_)) => Err(Error::new(
            ErrorKind::Argument,
            "rand integer bound must be positive",
        )),
        Some(Kind::Big(_)) => Err(Error::new(
            ErrorKind::Argument,
            "rand integer bound must fit in a 64-bit integer",
        )),
        Some(Kind::Range(range)) => {
            let (Some(mut low), Some(mut high)) = (range.start, range.end) else {
                return Err(Error::new(
                    ErrorKind::Argument,
                    "rand range must be bounded",
                ));
            };
            if low > high {
                std::mem::swap(&mut low, &mut high);
                if range.exclusive {
                    low += 1;
                }
            } else if range.exclusive {
                let Some(end) = high.checked_sub(1) else {
                    return Err(Error::new(ErrorKind::Argument, "rand range is empty"));
                };
                high = end;
            }
            if low > high {
                return Err(Error::new(ErrorKind::Argument, "rand range is empty"));
            }
            let size = high.abs_diff(low).wrapping_add(1);
            let offset = if size == 0 {
                next(ctx)?
            } else {
                bounded(ctx, size)?
            };
            Ok(Value::int(low.wrapping_add_unsigned(offset)))
        }
        _ => Err(Error::new(
            ErrorKind::Argument,
            "rand expects an integer bound or integer range",
        )),
    }
}

fn seed(ctx: &mut CallContext, argument: Option<&Value>) -> Result<Value> {
    let explicit = match argument.map(|v| &v.0) {
        None | Some(Kind::Nil) => None,
        Some(Kind::Int(seed)) => Some(*seed),
        Some(Kind::Big(_)) => {
            return Err(Error::new(
                ErrorKind::Argument,
                "srand seed must fit in a 64-bit integer",
            ));
        }
        _ => {
            return Err(Error::new(
                ErrorKind::Argument,
                "srand seed must be integer or nil",
            ));
        }
    };
    if ctx.random.is_none() {
        ctx.check_memory(Seeded::storage())?;
    }
    let seed = match explicit {
        Some(seed) => seed,
        None => wrapped(entropy(ctx)?),
    };
    let previous = ctx.random.take();
    let result = previous
        .as_ref()
        .map_or_else(Value::nil, |old| Value::int(old.seed));
    ctx.random = Some(Seeded::initialize(ctx, seed, previous)?);
    Ok(result)
}

/// The last timestamp prefix this process put in a UUID: Unix milliseconds
/// shifted left by 12, plus a 12-bit sub-millisecond fraction.
static LAST_STAMP: AtomicU64 = AtomicU64::new(0);

/// The current time as a UUIDv7 timestamp prefix (RFC 9562 §6.2, method 3).
fn clock() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = crate::numeric::low_u64(since.as_millis()) & ((1 << 48) - 1);
    let fraction = u64::from(since.subsec_nanos() % 1_000_000) * 4096 / 1_000_000;
    millis << 12 | fraction
}

/// Returns a timestamp prefix greater than every earlier one in this process,
/// so UUIDs sort in creation order. When the clock has not advanced, the
/// fraction counts up instead. Once the current millisecond's 4096 values are
/// used, it waits for the clock rather than run ahead; after the clock steps
/// backwards it keeps counting from the last prefix, as RFC 9562 suggests.
fn stamp() -> u64 {
    loop {
        let now = clock();
        let last = LAST_STAMP.load(Ordering::Acquire);
        if last >> 12 == now >> 12 && last & 0xfff == 0xfff {
            std::hint::spin_loop();
            continue;
        }
        let next = now.max(last + 1);
        if LAST_STAMP
            .compare_exchange_weak(last, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return next;
        }
    }
}

fn uuid(ctx: &mut CallContext) -> Result<Value> {
    ctx.check_memory(Bytes::header_bytes() + 36)?;
    let mut raw = [0; 16];
    read(ctx, &mut raw)?;
    let stamp = stamp();
    let [_, _, millis @ ..] = (stamp >> 12).to_be_bytes();
    for (slot, byte) in raw.iter_mut().zip(millis) {
        *slot = byte;
    }
    raw[6] = 0x70 | ((stamp >> 8) & 0x0f) as u8;
    let [fraction, ..] = stamp.to_le_bytes();
    raw[7] = fraction;
    raw[8] = (raw[8] & 0x3f) | 0x80;
    let mut text = [0; 36];
    let mut position = 0;
    const HEX: &[u8] = b"0123456789abcdef";
    for (i, byte) in raw.into_iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            *text.at_mut(position)? = b'-';
            position += 1;
        }
        *text.at_mut(position)? = *HEX.at((byte >> 4) as usize)?;
        *text.at_mut(position + 1)? = *HEX.at((byte & 15) as usize)?;
        position += 2;
    }
    ctx.bytes(&text)
}

fn identifier(ctx: &mut CallContext, argument: Option<&Value>) -> Result<Value> {
    let length = match argument.map(|v| &v.0) {
        None => 16,
        Some(Kind::Int(length)) if *length > 0 => *length,
        Some(Kind::Int(_)) => {
            return Err(Error::new(
                ErrorKind::Argument,
                "random_id length must be positive",
            ));
        }
        Some(Kind::Big(_)) => {
            return Err(Error::new(
                ErrorKind::Argument,
                "random_id length must fit in a 64-bit integer",
            ));
        }
        _ => {
            return Err(Error::new(
                ErrorKind::Argument,
                "random_id length must be integer",
            ));
        }
    };
    if length > 1024 {
        return ctx.guard(
            ErrorKind::OutputLimit,
            "random_id length exceeds maximum 1024",
        );
    }
    let length = to_usize(length);
    ctx.check_memory(Bytes::buffered_bytes(length))?;
    let mut output = Buffer::with_capacity(ctx, length)?;
    let mut scratch = [0; 1024];
    let mut stalled = 0;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    while output.data.len() < length {
        let needed = length - output.data.len();
        read(ctx, scratch.span_mut(0, needed)?)?;
        let before = output.data.len();
        for &byte in scratch.span(0, needed)? {
            ctx.charge(1)?;
            if byte < 248 {
                output
                    .data
                    .push(*ALPHABET.at(usize::from(byte) % ALPHABET.len())?);
            }
        }
        if output.data.len() == before {
            stalled += 1;
            if stalled > 8 {
                return Err(Error::new(
                    ErrorKind::Host,
                    "entropy source rejected too many bytes",
                ));
            }
        } else {
            stalled = 0;
        }
    }
    Value::from_bytes(ctx, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_pool_hands_out_each_system_byte_once_in_order() {
        let mut pool = Pool::new(None);
        let pattern = || (1..=u8::MAX).cycle();
        for (byte, value) in pool.bytes.iter_mut().zip(pattern()) {
            *byte = value;
        }
        pool.next = 0;
        let mut head = [0; 8];
        pool.fill(&mut head).unwrap();
        assert_eq!(head, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(pool.next, 8);
        assert!(pool.bytes[..8].iter().all(|&byte| byte == 0));
        let mut rest = [0; POOL_BYTES - 8];
        pool.fill(&mut rest).unwrap();
        assert!(
            rest.iter()
                .copied()
                .eq(pattern().skip(8).take(POOL_BYTES - 8))
        );
        assert!(pool.bytes.iter().all(|&byte| byte == 0));
        // The next draw refills from the system, across as many blocks as it needs.
        let mut long = [0; 2 * POOL_BYTES + 3];
        pool.fill(&mut long).unwrap();
        assert_eq!(pool.next, 3);
        assert!(long.iter().any(|&byte| byte != 0));
        assert!(pool.bytes[..3].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn unseeded_draws_share_one_pool_per_call_and_charge_as_before() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut draws = Vec::new();
        for _ in 0..64 {
            draws.push(entropy(&mut ctx).unwrap());
        }
        draws.sort_unstable();
        draws.dedup();
        assert_eq!(draws.len(), 64);
        // 64 draws of 8 bytes took two blocks, the second used up.
        assert_eq!(ctx.entropy.as_ref().unwrap().next, POOL_BYTES);
        let steps = ctx.stats().steps;
        let mut seeded = CallContext::new(CallOptions::default());
        seeded.random_source = Some(Arc::new(|_, output: &mut [u8]| {
            output.fill(7);
            Ok(output.len())
        }));
        for _ in 0..64 {
            entropy(&mut seeded).unwrap();
        }
        assert_eq!(seeded.stats().steps, steps);
        assert!(seeded.entropy.is_none());
        let other = CallContext::new(CallOptions::default());
        assert!(other.entropy.is_none());
    }

    #[test]
    fn the_entropy_pool_is_charged_to_the_call_for_its_lifetime() {
        let pool = size_of::<Pool>();
        let mut ctx = CallContext::new(CallOptions::default());
        entropy(&mut ctx).unwrap();
        assert_eq!(ctx.stats().retained_memory_bytes, pool);
        entropy(&mut ctx).unwrap();
        assert_eq!(ctx.stats().retained_memory_bytes, pool);
        ctx.entropy = None;
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        let limited = |bytes| {
            CallContext::new(CallOptions {
                limits: crate::Limits {
                    memory_bytes: Some(bytes),
                    ..crate::Limits::default()
                },
                ..CallOptions::default()
            })
        };
        let mut small = limited(pool - 1);
        assert_eq!(entropy(&mut small).unwrap_err().kind, ErrorKind::Memory);
        assert!(small.entropy.is_none());
        assert_eq!(small.stats().retained_memory_bytes, 0);
        let mut exact = limited(pool);
        entropy(&mut exact).unwrap();
    }

    #[test]
    fn stamps_increase_strictly_and_never_run_ahead_of_the_clock() {
        let mut previous = stamp();
        for _ in 0..100_000 {
            let next = stamp();
            assert!(next > previous);
            previous = next;
        }
        assert!(previous >> 12 <= clock() >> 12);
    }

    fn context(byte: u8) -> (CallContext, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.random_source = Some(Arc::new(move |_, output| {
            count.fetch_add(1, Ordering::SeqCst);
            output.fill(byte);
            Ok(output.len())
        }));
        (ctx, reads)
    }

    #[test]
    fn output_and_seed_storage_are_checked_before_entropy_is_read() {
        for method in [Method::Uuid, Method::Id, Method::Seed] {
            let (mut ctx, reads) = context(0);
            let storage = match method {
                Method::Uuid => Bytes::header_bytes() + 36,
                Method::Id => Bytes::buffered_bytes(16),
                Method::Seed => Seeded::storage(),
                _ => panic!("unexpected test fixture"),
            };
            ctx.options.limits.memory_bytes = Some(storage - 1);
            assert_eq!(
                method.call(&mut ctx, &[], &[], false).unwrap_err().kind,
                ErrorKind::Memory
            );
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
            assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Memory);
        }
    }

    #[test]
    fn identifier_and_uuid_outputs_use_exact_capacity_and_release_storage() {
        for (method, length) in [(Method::Uuid, 36), (Method::Id, 16)] {
            let (mut ctx, reads) = context(0xab);
            let storage = Bytes::buffered_bytes(length);
            ctx.options.limits.memory_bytes = Some(storage);
            let output = method.call(&mut ctx, &[], &[], false).unwrap();
            assert_eq!(output.as_bytes().unwrap().len(), length);
            assert_eq!(
                ctx.stats().retained_memory_bytes,
                Bytes::storage_bytes(length)
            );
            assert_eq!(ctx.stats().peak_memory_bytes, storage);
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            drop(output);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn reseeding_reuses_storage_and_interrupted_seeding_reclaims_it() {
        let (mut ctx, reads) = context(0);
        ctx.options.limits.memory_bytes = Some(Seeded::storage());
        assert_eq!(
            seed(&mut ctx, Some(&Value::int(7))).unwrap().type_name(),
            "nil"
        );
        assert_eq!(
            seed(&mut ctx, Some(&Value::int(42))).unwrap().as_int(),
            Some(7)
        );
        assert_eq!(ctx.stats().peak_memory_bytes, Seeded::storage());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        let before = ctx.stats().steps;
        ctx.options.limits.steps = Some(before + 10);
        assert_eq!(
            seed(&mut ctx, Some(&Value::int(1))).unwrap_err().kind,
            ErrorKind::Steps
        );
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert!(ctx.random.is_none());
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
    }

    #[test]
    fn entropy_failures_preserve_the_previous_seed_and_release_partial_output() {
        let (mut ctx, _) = context(0);
        seed(&mut ctx, Some(&Value::int(7))).unwrap();
        ctx.random_source = Some(Arc::new(|_, _| {
            Err(Error::new(ErrorKind::Host, "no entropy"))
        }));
        assert_eq!(seed(&mut ctx, None).unwrap_err().kind, ErrorKind::Host);
        assert_eq!(ctx.random.as_ref().unwrap().seed, 7);
        let baseline = ctx.stats().retained_memory_bytes;
        assert_eq!(
            identifier(&mut ctx, None).unwrap_err().kind,
            ErrorKind::Host
        );
        assert_eq!(ctx.stats().retained_memory_bytes, baseline);
        assert_eq!(
            seed(&mut ctx, Some(&Value::int(42))).unwrap().as_int(),
            Some(7)
        );
    }

    #[test]
    fn rejection_sampling_observes_work_and_cancellation_limits() {
        let (mut ctx, reads) = context(255);
        ctx.options.limits.steps = Some(20);
        assert_eq!(
            rand(&mut ctx, Some(&Value::int(3))).unwrap_err().kind,
            ErrorKind::Steps
        );
        assert!(reads.load(Ordering::SeqCst) > 1);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);

        let (mut ctx, reads) = context(255);
        let count = reads.clone();
        ctx.random_source = Some(Arc::new(move |ctx, output| {
            count.fetch_add(1, Ordering::SeqCst);
            output.fill(255);
            ctx.cancellation().cancel();
            Ok(output.len())
        }));
        assert_eq!(
            identifier(&mut ctx, None).unwrap_err().kind,
            ErrorKind::Cancelled
        );
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Cancelled);
    }
}
