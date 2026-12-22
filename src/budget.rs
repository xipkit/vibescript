use crate::{Error, ErrorKind, Result, Value};
use std::{
    collections::BTreeMap,
    fmt,
    mem::size_of,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

pub(crate) const CHUNK: usize = 4096;
pub(crate) const BYTES_PER_STEP: usize = 64;

/// Names the configured step quota, as Go reports it.
pub(crate) fn step_quota_message(limit: u64) -> String {
    format!("step quota exceeded ({limit})")
}

/// Names the configured memory quota, as Go reports it.
pub(crate) fn memory_quota_message(limit: usize) -> String {
    format!("memory quota exceeded ({limit} bytes)")
}
pub(crate) const MAX_VALUE_DEPTH: usize = 10_000;
pub(crate) const MAX_ENVIRONMENT_DEPTH: usize = 128;

/// Execution limits. `None` disables the corresponding step or memory quota.
#[derive(Clone, Debug)]
pub struct Limits {
    pub steps: Option<u64>,
    pub memory_bytes: Option<usize>,
    pub recursion: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            steps: Some(1_000_000),
            memory_bytes: Some(16 << 20),
            recursion: 256,
        }
    }
}

/// A cheap, thread-safe signal observed at interpreter checkpoints.
#[derive(Clone, Default, Debug)]
pub struct CancellationToken(Arc<Signal>);

#[derive(Default, Debug)]
struct Signal {
    cancelled: AtomicBool,
    parent: Option<CancellationToken>,
}

impl CancellationToken {
    /// Creates an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }
    /// Requests cooperative cancellation of all calls sharing this token.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
    }
    /// Reports whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        let mut token = self;
        loop {
            if token.0.cancelled.load(Ordering::Acquire) {
                return true;
            }
            match &token.0.parent {
                Some(parent) => token = parent,
                None => return false,
            }
        }
    }
    /// Creates a child cancelled by its parent; cancelling the child leaves its parent unchanged.
    pub fn child_token(&self) -> Self {
        Self(Arc::new(Signal {
            cancelled: AtomicBool::new(false),
            parent: Some(self.clone()),
        }))
    }
}

/// Controls one invocation. Deadlines use a monotonic clock.
#[derive(Clone, Debug)]
pub struct CallOptions {
    /// Per-call root bindings. Script mutations are isolated from these source values.
    ///
    /// Values are imported on first use, under this call's limits. Strict-effects
    /// scripts validate all globals as data-only before executing any script code.
    pub globals: BTreeMap<String, Value>,
    /// Explicit host grants, bound in order before script initialization.
    ///
    /// Capability bindings may contain host methods in strict-effects mode.
    /// Explicit [`Self::globals`] take precedence over same-named capability
    /// bindings. Factories run once for each call, including shadowed bindings.
    pub capabilities: Vec<crate::Capability>,
    pub limits: Limits,
    pub cancellation: CancellationToken,
    pub deadline: Option<Instant>,
    /// Permits `require` when the receiving script was compiled with strict effects.
    ///
    /// Defaults to false. This does not bypass module roots, allow/deny rules or limits.
    pub allow_require: bool,
    /// Records execution steps and tracked memory counters in [`Stats`].
    ///
    /// Defaults to true. Setting this to false disables step and tracked-memory
    /// counter updates so trusted scripts can be measured without accounting
    /// counters (`Stats` reports all zeros). Both [`Limits::steps`] and
    /// [`Limits::memory_bytes`] must be `None` when accounting is disabled;
    /// combining `accounting: false` with a finite step or memory quota returns
    /// an [`ErrorKind::Argument`] error before execution starts.
    ///
    /// Disabling accounting preserves [`Limits::recursion`], cooperative
    /// cancellation, deadlines, fixed language guards, and value ownership
    /// isolation.
    pub accounting: bool,
    /// The failures a test injects into the work of this call.
    #[cfg(test)]
    pub(crate) faults: Option<Arc<crate::checked::Faults>>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            globals: BTreeMap::new(),
            capabilities: Vec::new(),
            limits: Limits::default(),
            cancellation: CancellationToken::default(),
            deadline: None,
            allow_require: false,
            accounting: true,
            #[cfg(test)]
            faults: None,
        }
    }
}

impl CallOptions {
    /// Rejects option combinations that cannot be honored without silently
    /// dropping a configured quota.
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.accounting && (self.limits.steps.is_some() || self.limits.memory_bytes.is_some()) {
            return Err(Error::new(
                ErrorKind::Argument,
                "execution accounting cannot be disabled when a finite step or memory quota is configured",
            ));
        }
        Ok(())
    }
}

/// Execution counters; memory measures tracked allocation capacity, not process RSS.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub steps: u64,
    pub peak_memory_bytes: usize,
    pub retained_memory_bytes: usize,
}

pub(crate) struct Memory {
    id: MemoryId,
    accounting: bool,
    #[cfg(not(target_arch = "x86_64"))]
    used: AtomicUsize,
    #[cfg(target_arch = "x86_64")]
    reserved: AtomicUsize,
    #[cfg(target_arch = "x86_64")]
    released: AtomicUsize,
    peak: AtomicUsize,
    #[cfg(feature = "tokio")]
    pub(crate) interrupted: AtomicBool,
}

/// Names an invocation's memory account without holding it, so a
/// capability's grant can be checked against a later call by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryId(NonZeroU64);

/// The account's counters, without its id: two invocations that did the
/// same work read the same, which tests of equivalent paths compare.
impl fmt::Debug for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut memory = f.debug_struct("Memory");
        memory
            .field("used", &self.used())
            .field("peak", &self.peak.load(Ordering::Relaxed));
        #[cfg(feature = "tokio")]
        memory.field("interrupted", &self.interrupted.load(Ordering::Relaxed));
        memory.finish()
    }
}

impl Memory {
    pub(crate) fn release(&self, bytes: usize) {
        if !self.accounting {
            return;
        }
        #[cfg(target_arch = "x86_64")]
        self.released.fetch_add(bytes, Ordering::Relaxed);
        #[cfg(not(target_arch = "x86_64"))]
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }

    fn new(accounting: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        // The counter reaches zero only after 2^64 invocations.
        let id = NonZeroU64::new(NEXT.fetch_add(1, Ordering::Relaxed)).unwrap_or(NonZeroU64::MAX);
        Self {
            id: MemoryId(id),
            accounting,
            #[cfg(not(target_arch = "x86_64"))]
            used: AtomicUsize::new(0),
            #[cfg(target_arch = "x86_64")]
            reserved: AtomicUsize::new(0),
            #[cfg(target_arch = "x86_64")]
            released: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            #[cfg(feature = "tokio")]
            interrupted: AtomicBool::new(false),
        }
    }

    fn used(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            // Lifetime totals may wrap, but checked live usage never does.
            self.reserved
                .load(Ordering::Relaxed)
                .wrapping_sub(self.released.load(Ordering::Relaxed))
        }
        #[cfg(not(target_arch = "x86_64"))]
        self.used.load(Ordering::Relaxed)
    }

    // On x86 only the executing call reserves, including its failure cleanup.
    // Releases can race on other threads. Their load is the reservation's
    // accounting point; publishing the total needs no read-modify-write.
    fn reserve(&self, bytes: usize) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            let reserved = self.reserved.load(Ordering::Relaxed);
            let used = reserved.wrapping_sub(self.released.load(Ordering::Relaxed));
            self.reserved
                .store(reserved.wrapping_add(bytes), Ordering::Relaxed);
            used + bytes
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.used.fetch_add(bytes, Ordering::Relaxed) + bytes
        }
    }

    // All peak publishers belong to the same executing call, including JSON's
    // exclusive reservation and failure cleanup. Remote drops only release.
    fn publish_peak(&self, peak: usize) {
        #[cfg(target_arch = "x86_64")]
        if peak > self.peak.load(Ordering::Relaxed) {
            self.peak.store(peak, Ordering::Relaxed);
        }
        // AArch64's ldumax is cheaper than the extra loads and branch here.
        #[cfg(not(target_arch = "x86_64"))]
        self.peak.fetch_max(peak, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub(crate) struct Charge {
    memory: Arc<Memory>,
    bytes: usize,
}

impl Charge {
    pub(crate) fn into_owner(mut self, bytes: usize) -> Arc<Memory> {
        debug_assert_eq!(self.bytes, if self.is_tracked() { bytes } else { 0 });
        self.bytes = 0;
        self.memory.clone()
    }

    pub(crate) fn replace_capacity(mut self, old: usize, actual: usize) {
        if self.is_tracked() {
            if actual > self.bytes {
                let peak = self.memory.reserve(actual - self.bytes);
                self.memory.publish_peak(peak);
            }
            self.bytes = old;
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn is_tracked(&self) -> bool {
        self.memory.accounting
    }

    /// Live usage excluding a reservation's unused tail. Its owner settles
    /// the peak and releases that tail before any other reserve or return.
    pub(crate) fn reserved_usage(&self, unused: usize) -> usize {
        debug_assert!(unused <= self.bytes);
        self.memory.used() - unused
    }

    /// Publishes a peak accumulated by an exclusive, non-reentrant builder.
    pub(crate) fn publish_peak(&self, peak: usize) {
        self.memory.publish_peak(peak);
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        if !self.memory.accounting {
            return;
        }
        assert!(bytes <= self.bytes);
        self.bytes -= bytes;
        self.memory.release(bytes);
    }

    pub(crate) fn merge(into: &mut Option<Self>, other: Option<Self>) {
        if let Some(mut other) = other {
            if let Some(charge) = into {
                debug_assert!(Arc::ptr_eq(&charge.memory, &other.memory));
                charge.bytes += other.bytes;
                other.bytes = 0;
            } else {
                *into = Some(other);
            }
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        self.memory.release(self.bytes);
    }
}

/// A host callback's access to cooperative work and allocation accounting.
pub struct CallContext {
    pub(crate) options: CallOptions,
    pub(crate) strict_effects: bool,
    memory: Arc<Memory>,
    pub(crate) steps: u64,
    /// Remaining logical steps before the next interruption poll when
    /// [`CallOptions::accounting`] is false. Zero forces a checkpoint on the
    /// next charge (at startup and after a latched failure).
    poll: u8,
    exhausted: Option<Error>,
    pub(crate) objects: Option<Arc<crate::objects::Heap>>,
    pub(crate) pending_objects:
        Buffer<(Arc<crate::objects::Instance>, Arc<crate::objects::Instance>)>,
    pub(crate) importing_objects: bool,
    pub(crate) snapshot_objects: Option<crate::objects::Snapshots>,
    pub(crate) snapshot_namespaces:
        Option<Buffer<(Arc<crate::code::Code>, Arc<crate::objects::Instance>)>>,
    pub(crate) namespace_depth: usize,
    pub(crate) scoped_sources: bool,
    pub(crate) has_exports: bool,
    pub(crate) grown_strings: bool,
    pub(crate) grown_arrays: bool,
    pub(crate) code_roots: Option<Buffer<Arc<crate::code::Code>>>,
    pub(crate) host_roots: Option<Buffer<crate::capability::Root>>,
    pub(crate) enum_rebind: crate::enums::Rebind,
    pub(crate) random_source: Option<crate::random::Source>,
    pub(crate) output_writer: Option<crate::output::Writer>,
    pub(crate) error_writer: Option<crate::output::Writer>,
    pub(crate) random: Option<crate::random::Seeded>,
    /// System entropy read ahead for unseeded draws without a random source.
    pub(crate) entropy: Option<Box<crate::random::Pool>>,
    /// Idle buffers left by the invocation's last single regex search.
    pub(crate) regex_search: Option<crate::regex::Search>,
    /// A returned capture buffer available to the next search.
    pub(crate) regex_captures: Buffer<usize>,
    /// Imported regexes by the VM's program index and literal slot.
    pub(crate) regex_literals: crate::bytecode::RegexImports,
    /// Active value depth cap for the current `apply_popped` action; lowered
    /// below `MAX_VALUE_DEPTH` when detached hops sit above the receiver.
    pub(crate) depth_limit: usize,
    /// Set during `apply_popped` when a detached parent hop has a single
    /// deepest child, so a depth-dropping update preserves the original child
    /// until the parent's rescan succeeds.
    pub(crate) preserve_on_depth_drop: bool,
    pub(crate) depth_drop_backup: Option<Value>,
}

impl CallContext {
    pub(crate) fn new(options: CallOptions) -> Self {
        let accounting = options.accounting;
        Self {
            options,
            strict_effects: false,
            memory: Arc::new(Memory::new(accounting)),
            steps: 0,
            poll: 0,
            exhausted: None,
            objects: None,
            pending_objects: Buffer::empty(),
            importing_objects: false,
            snapshot_objects: None,
            snapshot_namespaces: None,
            namespace_depth: 0,
            scoped_sources: false,
            has_exports: false,
            grown_strings: false,
            grown_arrays: false,
            code_roots: None,
            host_roots: None,
            enum_rebind: crate::enums::Rebind::default(),
            random_source: None,
            output_writer: None,
            error_writer: None,
            random: None,
            entropy: None,
            regex_search: None,
            regex_captures: Buffer::empty(),
            regex_literals: crate::bytecode::RegexImports::empty(),
            depth_limit: MAX_VALUE_DEPTH,
            preserve_on_depth_drop: false,
            depth_drop_backup: None,
        }
    }

    #[inline]
    pub(crate) fn depth_limit(&self) -> usize {
        self.depth_limit
    }

    #[inline]
    pub(crate) fn preserve_on_depth_drop(&self) -> bool {
        self.preserve_on_depth_drop
    }

    #[inline]
    pub(crate) fn replace_value(&mut self, slot: &mut Value, updated: Value) {
        if self.preserve_on_depth_drop && updated.depth() < slot.depth() {
            self.depth_drop_backup = Some(std::mem::replace(slot, updated));
        } else {
            *slot = updated;
        }
    }

    #[inline]
    pub(crate) fn take_depth_drop_backup(&mut self) -> Option<Value> {
        self.depth_drop_backup.take()
    }

    /// Reports whether step and tracked-memory counters are enabled for this call.
    #[inline]
    pub(crate) fn accounting(&self) -> bool {
        self.options.accounting
    }

    /// Charges logical work. Exhaustion remains latched even if a callback ignores the error.
    #[inline]
    pub fn charge(&mut self, steps: u64) -> Result<()> {
        if !self.options.accounting {
            if let Ok(steps) = u8::try_from(steps)
                && steps < self.poll
            {
                self.poll -= steps;
                return Ok(());
            }
            return self.poll_checkpoint();
        }
        // Most charges stay within the quota and the current block of 16
        // steps, so no checkpoint is due and only the counter advances.
        let old = self.steps;
        if let Some(new) = old.checked_add(steps)
            && old != 0
            && old / 16 == new / 16
            && self.exhausted.is_none()
            && self.options.limits.steps.is_none_or(|limit| new <= limit)
        {
            self.steps = new;
            return Ok(());
        }
        self.charge_slowly(steps)
    }

    #[inline(never)]
    fn poll_checkpoint(&mut self) -> Result<()> {
        self.checkpoint()?;
        self.poll = 16;
        Ok(())
    }

    #[inline(never)]
    fn charge_slowly(&mut self, steps: u64) -> Result<()> {
        if let Some(err) = &self.exhausted {
            return Err(err.clone());
        }
        let old = self.steps;
        self.steps = match old.checked_add(steps) {
            Some(n) => n,
            None => return self.fail(ErrorKind::Steps, "step counter overflow"),
        };
        if let Some(limit) = self
            .options
            .limits
            .steps
            .filter(|&limit| self.steps > limit)
        {
            return self.fail(ErrorKind::Steps, step_quota_message(limit));
        }
        if old == 0 || old / 16 != self.steps / 16 {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Charges `units` single steps at once. It fails exactly where charging
    /// them one at a time would, leaving the same counter and latched error,
    /// so a loop can charge a run of elements before processing them.
    pub(crate) fn charge_each(&mut self, units: u64) -> Result<()> {
        if units == 0 {
            return Ok(());
        }
        if let Some(limit) = self.options.limits.steps {
            let room = limit.saturating_sub(self.steps);
            if units > room {
                return self.charge(room + 1);
            }
        }
        self.charge(units)
    }

    /// Charges and clears steps a loop deferred, such as the work counted by
    /// [`Buffer::extend_deferred`]. Nothing is charged when none are pending.
    pub(crate) fn charge_pending(&mut self, pending: &mut u64) -> Result<()> {
        match std::mem::take(pending) {
            0 => Ok(()),
            steps => self.charge(steps),
        }
    }

    /// Work that can be deferred without passing a quota or a periodic
    /// checkpoint. The borrower must settle it before using this context.
    #[inline]
    pub(crate) fn step_allowance(&self, maximum: u64) -> u64 {
        if !self.options.accounting {
            return if self.poll == 0 || self.exhausted.is_some() {
                0
            } else {
                maximum.min(u64::from(self.poll - 1))
            };
        }
        if self.steps == 0 || self.exhausted.is_some() {
            return 0;
        }
        maximum.min(15 - self.steps % 16).min(
            self.options
                .limits
                .steps
                .unwrap_or(u64::MAX)
                .saturating_sub(self.steps),
        )
    }

    /// Settles an allowance before its exclusive borrower uses the context
    /// again. The allowance excluded every quota and checkpoint boundary.
    #[inline]
    pub(crate) fn settle_step_allowance(&mut self, steps: u64) {
        debug_assert!(steps <= self.step_allowance(steps));
        if !self.options.accounting {
            self.poll = self
                .poll
                .saturating_sub(u8::try_from(steps).unwrap_or(self.poll));
            return;
        }
        self.steps += steps;
    }

    /// Fails with latched step exhaustion when `steps` further units cannot fit
    /// the quota, without consuming them. Materializers use it to reject work
    /// whose size is known up front before allocating or iterating.
    pub(crate) fn check_steps(&mut self, steps: u64) -> Result<()> {
        if let Some(err) = &self.exhausted {
            return Err(err.clone());
        }
        if let Some(limit) = self.options.limits.steps
            && self
                .steps
                .checked_add(steps)
                .is_none_or(|total| total > limit)
        {
            return self.fail(ErrorKind::Steps, step_quota_message(limit));
        }
        self.checkpoint()
    }

    /// Checks cancellation, deadline, and previously latched exhaustion immediately.
    #[inline]
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.exhausted.is_none()
            && self.options.deadline.is_none()
            && !self.options.cancellation.is_cancelled()
        {
            return Ok(());
        }
        self.checkpoint_slowly()
    }

    #[inline(never)]
    fn checkpoint_slowly(&mut self) -> Result<()> {
        if let Some(err) = &self.exhausted {
            return Err(err.clone());
        }
        if self.options.cancellation.is_cancelled() {
            return self.fail(ErrorKind::Cancelled, "execution cancelled");
        }
        if self
            .options
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return self.fail(ErrorKind::Deadline, "execution deadline exceeded");
        }
        Ok(())
    }

    /// What compilation charged to this context may still spend.
    pub(crate) fn budget(&self) -> crate::compilation::Budget {
        let exhausted = self.exhausted.is_some();
        crate::compilation::Budget {
            steps: self.options.limits.steps.map(|limit| {
                if exhausted {
                    0
                } else {
                    limit.saturating_sub(self.steps)
                }
            }),
            memory: self
                .options
                .limits
                .memory_bytes
                .map(|limit| limit.saturating_sub(self.memory.used())),
            deadline: self.options.deadline,
            cancellation: Some(self.options.cancellation.clone()),
            #[cfg(test)]
            faults: self.options.faults.clone(),
        }
    }

    /// Returns the token for cooperative host operations.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.options.cancellation
    }

    /// Returns the current counters, including allocations retained by returned values.
    pub fn stats(&self) -> Stats {
        Stats {
            steps: self.steps,
            peak_memory_bytes: self.memory.peak.load(Ordering::Relaxed),
            retained_memory_bytes: self.memory.used(),
        }
    }

    /// Copies bytes into a value charged to this execution.
    pub fn bytes(&mut self, bytes: &[u8]) -> Result<Value> {
        Value::copy_bytes(self, bytes, false)
    }

    /// Imports an array and all of its values into this execution's budget.
    pub fn array(&mut self, values: &[Value]) -> Result<Value> {
        let mut out = Buffer::with_capacity(self, values.len())?;
        for value in values {
            out.data.push(self.import(value)?);
        }
        Value::from_array(self, out)
    }

    pub(crate) fn work_bytes(&mut self, bytes: usize) -> Result<()> {
        self.charge(bytes.div_ceil(BYTES_PER_STEP) as u64)?;
        self.checkpoint()
    }

    /// Records `units` of byte-sized scanning work, charging it like
    /// [`Self::work_bytes`] once a chunk has accumulated.
    ///
    /// A scan that examines one byte per loop iteration charges through
    /// `pending` rather than a step per byte; [`Self::settle_bytes`] charges
    /// the remainder when the scan stops. This is the body of such loops, so
    /// it must stay small enough to inline.
    #[inline(always)]
    pub(crate) fn scan_bytes(&mut self, pending: &mut usize, units: usize) -> Result<()> {
        // `pending` is below `CHUNK` between calls and `units` is at most the
        // length of a slice, so the sum cannot wrap.
        *pending = pending.wrapping_add(units);
        if *pending >= CHUNK {
            let units = std::mem::take(pending);
            self.work_bytes(units)?;
        }
        Ok(())
    }

    /// Charges scanning work left pending by [`Self::scan_bytes`].
    pub(crate) fn settle_bytes(&mut self, pending: &mut usize) -> Result<()> {
        let units = std::mem::take(pending);
        if units == 0 {
            return Ok(());
        }
        self.work_bytes(units)
    }

    pub(crate) fn fail<T>(&mut self, kind: ErrorKind, message: impl Into<String>) -> Result<T> {
        let err = Error::new(kind, message);
        if matches!(
            kind,
            ErrorKind::Steps
                | ErrorKind::OutputLimit
                | ErrorKind::Memory
                | ErrorKind::Recursion
                | ErrorKind::Cancelled
                | ErrorKind::Deadline
                | ErrorKind::Internal
        ) {
            self.latch(&err);
        }
        Err(self.exhausted.clone().unwrap_or(err))
    }

    /// Latches `error` as the invocation's terminal failure unless one is
    /// latched already: every later charge or checkpoint returns it, and no
    /// rescue or ensure runs. An internal error latches this way, since the
    /// VM's state can no longer be trusted to run a handler.
    pub(crate) fn latch(&mut self, error: &Error) {
        if self.exhausted.is_none() {
            self.exhausted = Some(error.clone());
            self.poll = 0;
            #[cfg(feature = "tokio")]
            self.memory.interrupted.store(true, Ordering::Release);
            tripped();
        }
    }

    /// Passes `result` through, first latching an internal error. Every way
    /// an error leaves the VM for a handler or for host code goes through
    /// here, so neither can continue the invocation past a failed invariant.
    pub(crate) fn latch_internal<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && error.kind == ErrorKind::Internal
        {
            self.latch(error);
        }
        result
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.exhausted.is_some()
    }

    pub(crate) fn remember_exhaustion(&mut self, error: &Error) {
        if let Some(exhausted) = &mut self.exhausted
            && exhausted.diagnostic.is_none()
        {
            exhausted.offset = error.offset;
            exhausted.diagnostic = error.diagnostic.clone();
        }
    }

    pub(crate) fn guard<T>(&mut self, kind: ErrorKind, message: &str) -> Result<T> {
        self.checkpoint()?;
        Err(Error::limit(kind, message))
    }

    pub(crate) fn check_memory(&mut self, bytes: usize) -> Result<()> {
        self.checkpoint()?;
        if !self.options.accounting {
            return Ok(());
        }
        let used = self.memory.used();
        let Some(next) = used.checked_add(bytes) else {
            return self.fail(ErrorKind::Memory, "memory size overflow");
        };
        if let Some(limit) = self
            .options
            .limits
            .memory_bytes
            .filter(|&limit| next > limit)
        {
            return self.check_memory_after_reclaim(bytes, limit);
        }
        Ok(())
    }

    #[cold]
    fn check_memory_after_reclaim(&mut self, bytes: usize, limit: usize) -> Result<()> {
        self.regex_search = None;
        self.regex_captures = Buffer::empty();
        self.entropy = None;
        if bytes > limit.saturating_sub(self.memory.used()) {
            self.regex_literals = crate::bytecode::RegexImports::empty();
        }
        if bytes > limit.saturating_sub(self.memory.used()) {
            return self.fail(ErrorKind::Memory, memory_quota_message(limit));
        }
        Ok(())
    }

    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<Option<Charge>> {
        self.check_memory(bytes)?;
        if !self.options.accounting {
            return Ok(Some(Charge {
                memory: self.memory.clone(),
                bytes: 0,
            }));
        }
        // Ownership controls import work even when the host sets no memory quota.
        // Execution allocates on one thread; returned values can be dropped on another.
        let actual = self.memory.reserve(bytes);
        self.memory.publish_peak(actual);
        Ok(Some(Charge {
            memory: self.memory.clone(),
            bytes,
        }))
    }

    /// Claims available headroom without failing or publishing a speculative
    /// peak. The caller checks interruption at each original consumption point
    /// and releases unused bytes before calling another allocator or returning.
    pub(crate) fn reserve_available(&mut self, maximum: usize) -> Charge {
        if !self.options.accounting {
            return Charge {
                memory: self.memory.clone(),
                bytes: 0,
            };
        }
        let used = self.memory.used();
        let limit = self.options.limits.memory_bytes.unwrap_or(usize::MAX);
        let bytes = maximum.min(limit.saturating_sub(used));
        self.memory.reserve(bytes);
        Charge {
            memory: self.memory.clone(),
            bytes,
        }
    }

    /// Reserves optional storage without latching exhaustion if the memory
    /// limit would be exceeded.
    pub(crate) fn reserve_cleanup(&self, bytes: usize) -> Option<Charge> {
        if !self.options.accounting {
            return Some(Charge {
                memory: self.memory.clone(),
                bytes: 0,
            });
        }
        let used = self.memory.used();
        let next = used.checked_add(bytes)?;
        if self
            .options
            .limits
            .memory_bytes
            .is_some_and(|limit| next > limit)
        {
            return None;
        }
        let actual = self.memory.reserve(bytes);
        self.memory.publish_peak(actual);
        Some(Charge {
            memory: self.memory.clone(),
            bytes,
        })
    }

    pub(crate) fn memory_used(&self) -> usize {
        self.memory.used()
    }

    pub(crate) fn has_grown_buffers(&self) -> bool {
        self.grown_strings || self.grown_arrays
    }

    pub(crate) fn mark_grown_string(&mut self) {
        self.grown_strings = true;
    }

    pub(crate) fn owns(&self, charge: &Option<Charge>) -> bool {
        charge
            .as_ref()
            .is_some_and(|charge| self.owns_charge(charge))
    }

    pub(crate) fn owns_charge(&self, charge: &Charge) -> bool {
        Arc::ptr_eq(&charge.memory, &self.memory)
    }

    pub(crate) fn owns_memory(&self, memory: &Arc<Memory>) -> bool {
        Arc::ptr_eq(memory, &self.memory)
    }

    pub(crate) fn identity(&self) -> Arc<Memory> {
        self.memory.clone()
    }

    pub(crate) fn memory_id(&self) -> MemoryId {
        self.memory.id
    }
}

/// Elements larger than this, such as the VM's frames, iteration states and
/// pending argument lists, start a buffer at four rather than eight, since
/// those stacks rarely grow past four.
const LARGE: usize = 128;

#[derive(Debug)]
pub(crate) struct BudgetBuffer<T, const CONTAINER: bool> {
    pub data: Vec<T>,
    charge: Option<Charge>,
}

pub(crate) type Buffer<T> = BudgetBuffer<T, false>;

/// A buffer whose charge can also cover the container holding it.
pub(crate) type ContainerBuffer<T> = BudgetBuffer<T, true>;

impl<T> ContainerBuffer<T> {
    /// Charges a container header to the same account as its backing storage.
    pub(crate) fn reserve_header(&mut self, ctx: &mut CallContext, bytes: usize) -> Result<()> {
        if let Some(charge) = &mut self.charge {
            if !ctx.owns_charge(charge) {
                return Err(crate::checked::violation("buffer must belong to the call").into());
            }
            ctx.check_memory(bytes)?;
            if charge.is_tracked() {
                let actual = charge.memory.reserve(bytes);
                charge.memory.publish_peak(actual);
                charge.bytes += bytes;
            }
        } else {
            let total = self
                .data
                .capacity()
                .checked_mul(size_of::<T>())
                .and_then(|storage| storage.checked_add(bytes))
                .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?;
            self.charge = ctx.reserve(total)?;
        }
        Ok(())
    }

    /// Tests whether this buffer and its container header belong to this call.
    pub(crate) fn owned_by(&self, ctx: &CallContext) -> bool {
        ctx.owns(&self.charge)
    }

    /// Trims spare capacity on escape if the call can afford a temporary copy.
    pub(crate) fn shrink_to_exact(&mut self, ctx: &CallContext) {
        let old = self.data.capacity();
        if old > self.data.len()
            && let Some(charge) = &mut self.charge
            && ctx.owns_charge(charge)
            && let Some(_temporary) =
                ctx.reserve_cleanup(std::mem::size_of_val(self.data.as_slice()))
        {
            self.data.shrink_to_fit();
            charge.release((old - self.data.capacity()) * size_of::<T>());
        }
    }

    /// Takes the backing vector out of the container, releasing any header charge.
    pub(crate) fn into_storage(mut self) -> Buffer<T> {
        if let Some(charge) = &mut self.charge
            && charge.is_tracked()
        {
            let header = charge.bytes - self.data.capacity() * size_of::<T>();
            if header != 0 {
                charge.release(header);
            }
        }
        Buffer {
            data: self.data,
            charge: self.charge,
        }
    }

    /// Replaces the vector and its charge, retaining any container header charge.
    pub(crate) fn replace_storage(
        &mut self,
        ctx: &CallContext,
        replacement: Buffer<T>,
    ) -> Result<()> {
        let (data, charge) = replacement.into_parts();
        let old_capacity = self.data.capacity();
        self.check_header_owner(ctx, old_capacity)?;
        if charge
            .as_ref()
            .map_or_else(|| data.capacity() != 0, |charge| !ctx.owns_charge(charge))
        {
            return Err(
                crate::checked::violation("replacement buffer must belong to the call").into(),
            );
        }
        self.data = data;
        self.replace_charge(old_capacity, charge);
        Ok(())
    }
}

impl<T, const CONTAINER: bool> BudgetBuffer<T, CONTAINER> {
    /// The capacity allocated by the first push into an empty buffer.
    pub const fn initial_capacity() -> usize {
        if size_of::<T>() > LARGE { 4 } else { 8 }
    }

    pub fn empty() -> Self {
        Self {
            data: Vec::new(),
            charge: None,
        }
    }
    pub fn untracked(data: Vec<T>) -> Self {
        Self { data, charge: None }
    }

    pub fn into_parts(self) -> (Vec<T>, Option<Charge>) {
        (self.data, self.charge)
    }

    fn check_header_owner(&self, ctx: &CallContext, capacity: usize) -> Result<()> {
        if CONTAINER
            && let Some(charge) = &self.charge
            && (!charge.is_tracked() || charge.bytes > capacity * size_of::<T>())
            && !ctx.owns_charge(charge)
        {
            return Err(
                crate::checked::violation("container header must belong to the call").into(),
            );
        }
        Ok(())
    }

    fn replace_charge(&mut self, old_capacity: usize, mut replacement: Option<Charge>) {
        if CONTAINER && let Some(charge) = &mut self.charge {
            let old_bytes = old_capacity * size_of::<T>();
            if charge.bytes > old_bytes {
                charge.release(old_bytes);
                Charge::merge(&mut replacement, self.charge.take());
            } else if replacement.is_none() && !charge.is_tracked() {
                // A call without accounting keeps ownership in a zero-byte charge.
                return;
            }
        }
        self.charge = replacement;
    }

    pub fn with_capacity(ctx: &mut CallContext, capacity: usize) -> Result<Self> {
        let mut buf = Self::empty();
        buf.ensure(ctx, capacity)?;
        Ok(buf)
    }

    pub fn ensure(&mut self, ctx: &mut CallContext, capacity: usize) -> Result<()> {
        let old_capacity = self.data.capacity();
        if capacity <= old_capacity {
            return Ok(());
        }
        self.check_header_owner(ctx, old_capacity)?;
        let bytes = capacity
            .checked_mul(size_of::<T>())
            .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"));
        let bytes = match bytes {
            Ok(n) => n,
            Err(_) => return ctx.fail(ErrorKind::Memory, "allocation size overflow"),
        };
        if !ctx.accounting() && ctx.owns(&self.charge) {
            ctx.checkpoint()?;
            if self
                .data
                .try_reserve_exact(capacity - self.data.len())
                .is_err()
            {
                return ctx.fail(ErrorKind::Memory, "allocation failed");
            }
            return Ok(());
        }
        let mut charge = ctx.reserve(bytes)?;
        if self
            .data
            .try_reserve_exact(capacity - self.data.len())
            .is_err()
        {
            return ctx.fail(ErrorKind::Memory, "allocation failed");
        }
        if self.data.capacity() != capacity {
            charge = ctx.reserve(
                self.data
                    .capacity()
                    .checked_mul(size_of::<T>())
                    .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?,
            )?;
        }
        self.replace_charge(old_capacity, charge);
        Ok(())
    }

    pub fn push(&mut self, ctx: &mut CallContext, value: T) -> Result<()> {
        if self.data.len() == self.data.capacity() {
            let capacity = if self.data.capacity() == 0 {
                Self::initial_capacity()
            } else {
                self.data
                    .capacity()
                    .max(4)
                    .checked_mul(2)
                    .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?
            };
            self.ensure(ctx, capacity)?;
        }
        self.data.push(value);
        Ok(())
    }
}

impl<T> Buffer<T> {
    /// Transfers the vector and its charge into a container under construction.
    pub(crate) fn into_container(self) -> ContainerBuffer<T> {
        ContainerBuffer {
            data: self.data,
            charge: self.charge,
        }
    }

    /// Pushes `value` using cleanup-budgeted storage, returning `false` without
    /// latching exhaustion if the memory limit or allocator cannot accommodate
    /// the growth.
    pub fn try_push_cleanup(&mut self, ctx: &CallContext, value: T) -> bool {
        if self.data.len() == self.data.capacity() {
            let capacity = if self.data.capacity() == 0 {
                Self::initial_capacity()
            } else {
                let Some(next) = self.data.capacity().max(4).checked_mul(2) else {
                    return false;
                };
                next
            };
            if !self.try_ensure(ctx, capacity) {
                return false;
            }
        }
        self.data.push(value);
        true
    }

    /// Attempts to grow optional storage without latching an allocation error.
    pub fn try_ensure(&mut self, ctx: &CallContext, capacity: usize) -> bool {
        if capacity <= self.data.capacity() {
            return true;
        }
        let Some(bytes) = capacity.checked_mul(size_of::<T>()) else {
            return false;
        };
        let Some(mut charge) = ctx.reserve_cleanup(bytes) else {
            return false;
        };
        if self
            .data
            .try_reserve_exact(capacity - self.data.len())
            .is_err()
        {
            return false;
        }
        if self.data.capacity() != capacity {
            drop(charge);
            let actual = self
                .data
                .capacity()
                .checked_mul(size_of::<T>())
                .and_then(|bytes| ctx.reserve_cleanup(bytes));
            let Some(actual) = actual else {
                *self = Self::empty();
                return false;
            };
            charge = actual;
        }
        self.charge = Some(charge);
        true
    }

    pub fn shrink(&mut self, ctx: &mut CallContext) -> Result<()> {
        if self.data.len() == self.data.capacity() {
            return Ok(());
        }
        if self.data.is_empty() {
            *self = Self::empty();
            return Ok(());
        }
        ctx.work_bytes(std::mem::size_of_val(self.data.as_slice()))?;
        let mut charge = ctx.reserve(std::mem::size_of_val(self.data.as_slice()))?;
        self.data.shrink_to_fit();
        if self.data.capacity() != self.data.len() {
            charge = ctx.reserve(self.data.capacity() * size_of::<T>())?;
        }
        self.charge = charge;
        ctx.checkpoint()
    }

    pub fn shrink_after_failure(&mut self, limit: Option<usize>) {
        if self.data.is_empty() {
            *self = Self::empty();
            return;
        }
        if self.data.len() > self.data.capacity() / 4 {
            return;
        }
        // Cleanup keeps allocation accounting active after work/cancellation has latched.
        // It cannot call user code or resume execution.
        let bytes = std::mem::size_of_val(self.data.as_slice());
        let temporary = if let Some(charge) = &self.charge
            && charge.is_tracked()
        {
            let used = charge.memory.used();
            let Some(next) = used.checked_add(bytes) else {
                return;
            };
            if limit.is_some_and(|limit| next > limit) {
                return;
            }
            let actual = charge.memory.reserve(bytes);
            charge.memory.publish_peak(actual);
            Some(Charge {
                memory: charge.memory.clone(),
                bytes,
            })
        } else {
            None
        };
        self.data.shrink_to_fit();
        if let Some(charge) = &mut self.charge
            && charge.is_tracked()
        {
            let bytes = self.data.capacity() * size_of::<T>();
            charge.release(charge.bytes - bytes);
        }
        drop(temporary);
    }
}

impl Buffer<u8> {
    /// Appends `bytes` exactly as [`Self::extend`] does, adding its work to
    /// `pending` instead of charging it. Pending steps are charged before the
    /// buffer grows, so growth and its failures follow the same charges.
    #[inline]
    pub fn extend_deferred(
        &mut self,
        ctx: &mut CallContext,
        bytes: &[u8],
        pending: &mut u64,
    ) -> Result<()> {
        let length = self.data.len().saturating_add(bytes.len());
        if length > self.data.capacity() {
            ctx.charge_pending(pending)?;
            self.ensure(ctx, length.max(self.data.capacity().saturating_mul(2)))?;
        }
        self.data.extend_from_slice(bytes);
        // One work charge per started 64 bytes, as `extend` charges each chunk.
        *pending += bytes
            .chunks(CHUNK)
            .map(|chunk| chunk.len().div_ceil(BYTES_PER_STEP) as u64)
            .sum::<u64>();
        Ok(())
    }

    /// Appends `byte` exactly as [`Self::push`] does, which charges no work;
    /// pending steps are charged before the buffer grows.
    #[inline]
    pub fn push_deferred(
        &mut self,
        ctx: &mut CallContext,
        byte: u8,
        pending: &mut u64,
    ) -> Result<()> {
        if self.data.len() == self.data.capacity() {
            ctx.charge_pending(pending)?;
            let capacity = self
                .data
                .capacity()
                .max(4)
                .checked_mul(2)
                .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?;
            self.ensure(ctx, capacity)?;
        }
        self.data.push(byte);
        Ok(())
    }
}

impl<T: Clone, const CONTAINER: bool> BudgetBuffer<T, CONTAINER> {
    pub fn extend(&mut self, ctx: &mut CallContext, values: &[T]) -> Result<()> {
        let capacity = self
            .data
            .len()
            .checked_add(values.len())
            .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?;
        if capacity > self.data.capacity() {
            self.ensure(ctx, capacity.max(self.data.capacity().saturating_mul(2)))?;
        }
        for chunk in values.chunks(CHUNK / size_of::<T>().max(1)) {
            ctx.work_bytes(std::mem::size_of_val(chunk))?;
            self.data.extend_from_slice(chunk);
        }
        Ok(())
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::*;
    use crate::actor::Actor;
    #[cfg(not(target_os = "wasi"))]
    use std::sync::mpsc;

    fn counters(ctx: &CallContext) -> (u64, usize, usize) {
        let stats = ctx.stats();
        (
            stats.steps,
            stats.peak_memory_bytes,
            stats.retained_memory_bytes,
        )
    }

    #[test]
    fn container_header_charge_survives_storage_changes() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut buffer = Buffer::<u8>::with_capacity(&mut ctx, 8)
            .unwrap()
            .into_container();
        buffer.reserve_header(&mut ctx, 64).unwrap();
        assert_eq!(Arc::strong_count(&ctx.memory), 2);
        assert_eq!(counters(&ctx), (0, 72, 72));
        assert!(buffer.owned_by(&ctx));

        buffer.ensure(&mut ctx, 16).unwrap();
        assert_eq!(Arc::strong_count(&ctx.memory), 2);
        assert_eq!(counters(&ctx), (0, 88, 80));

        let replacement = Buffer::with_capacity(&mut ctx, 4).unwrap();
        buffer.replace_storage(&ctx, replacement).unwrap();
        assert_eq!(Arc::strong_count(&ctx.memory), 2);
        assert_eq!(counters(&ctx), (0, 88, 68));

        buffer.replace_storage(&ctx, Buffer::empty()).unwrap();
        assert_eq!(counters(&ctx), (0, 88, 64));
        assert!(buffer.owned_by(&ctx));
        assert!(!buffer.owned_by(&CallContext::new(CallOptions::default())));

        ctx.options.limits.memory_bytes = Some(71);
        assert_eq!(
            buffer.ensure(&mut ctx, 8).unwrap_err().kind,
            ErrorKind::Memory
        );
        assert_eq!(counters(&ctx), (0, 88, 64));
        drop(buffer);
        assert_eq!(counters(&ctx), (0, 88, 0));
        assert_eq!(Arc::strong_count(&ctx.memory), 1);
    }

    #[test]
    fn container_storage_keeps_its_owner_without_accounting() {
        let mut ctx = CallContext::new(CallOptions {
            accounting: false,
            limits: Limits {
                steps: None,
                memory_bytes: None,
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let mut buffer = Buffer::<u8>::with_capacity(&mut ctx, 8)
            .unwrap()
            .into_container();
        buffer.reserve_header(&mut ctx, 64).unwrap();
        buffer.ensure(&mut ctx, 16).unwrap();
        assert_eq!(counters(&ctx), (0, 0, 0));

        buffer.replace_storage(&ctx, Buffer::empty()).unwrap();
        assert!(buffer.owned_by(&ctx));
        buffer.push(&mut ctx, 7).unwrap();
        let (data, charge) = buffer.into_storage().into_parts();
        assert_eq!(data, [7]);
        assert!(ctx.owns(&charge));
        assert_eq!(counters(&ctx), (0, 0, 0));
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn remote_releases_restore_exact_headroom_and_preserve_exhaustion() {
        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                memory_bytes: Some(100),
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let mut first = ctx.reserve(60).unwrap().unwrap();
        // Each carries one message, so neither send waits for its receive.
        let (sent, received) = mpsc::sync_channel(1);
        let (resume, resumed) = mpsc::sync_channel(1);
        let worker = move || {
            first.release(20);
            sent.send(()).unwrap();
            resumed.recv().unwrap();
            drop(first);
        };
        // The body owns the sender the worker waits on, so a failed assertion
        // drops it while unwinding and the worker ends instead of blocking
        // the join.
        let ((), (second, error)) = crate::threads::alongside(worker, || {
            received.recv().unwrap();
            assert_eq!(counters(&ctx), (0, 60, 40));
            let second = ctx.reserve(60).unwrap();
            assert_eq!(counters(&ctx), (0, 100, 100));
            let error = ctx.reserve(1).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Memory);
            assert_eq!(error.message, "memory quota exceeded (100 bytes)");
            resume.send(()).unwrap();
            drop(resume);
            (second, error)
        });
        drop(second);
        assert_eq!(counters(&ctx), (0, 100, 0));
        assert_eq!(ctx.reserve(0).unwrap_err(), error);
        assert_eq!(ctx.charge(1).unwrap_err(), error);
        assert_eq!(counters(&ctx), (0, 100, 0));
    }

    #[test]
    fn retained_result_releases_after_call_and_last_clone_on_another_thread() {
        let observed = Arc::new(Actor::new(None));
        let saved = observed.clone();
        let mut engine = crate::Engine::new();
        engine.register("retain", move |ctx, _| {
            saved.with(|memory| *memory = Some(ctx.identity()));
            ctx.bytes(b"retained result")
        });
        let result = engine
            .compile("def run -> any; retain; end")
            .unwrap()
            .call("run", &[], CallOptions::default())
            .unwrap();
        let memory = observed.with(Option::take).unwrap();
        let retained = result.stats.retained_memory_bytes;
        assert!(retained > 0);
        assert_eq!(memory.used(), retained);
        let clone = result.value.clone();
        drop(result);
        assert_eq!(memory.used(), retained);
        crate::threads::elsewhere(move || drop(clone));
        assert_eq!(memory.used(), 0);
        assert_eq!(Arc::strong_count(&memory), 1);
    }

    #[test]
    fn reservation_peak_and_cleanup_share_the_same_account() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut buffer = Buffer::<u8>::with_capacity(&mut ctx, 100).unwrap();
        buffer.data.extend_from_slice(b"0123456789");
        let mut available = ctx.reserve_available(1000);
        assert_eq!(available.reserved_usage(900), 200);
        available.publish_peak(200);
        available.release(900);
        assert_eq!(counters(&ctx), (0, 200, 200));
        let temporary = ctx.reserve(1).unwrap();
        assert_eq!(counters(&ctx), (0, 201, 201));
        drop(temporary);
        let error = ctx.charge(u64::MAX).unwrap_err();
        buffer.shrink_after_failure(None);
        assert_eq!(counters(&ctx), (u64::MAX, 210, 110));
        assert_eq!(ctx.checkpoint().unwrap_err(), error);
        drop(buffer);
        drop(available);
        assert_eq!(counters(&ctx), (u64::MAX, 210, 0));
    }

    #[test]
    fn cumulative_reservations_may_wrap_without_wrapping_live_usage() {
        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                memory_bytes: None,
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let first = ctx.reserve(usize::MAX - 8).unwrap();
        assert_eq!(counters(&ctx), (0, usize::MAX - 8, usize::MAX - 8));
        drop(first);
        let second = ctx.reserve(16).unwrap();
        assert_eq!(counters(&ctx), (0, usize::MAX - 8, 16));
        drop(second);
        let full = ctx.reserve(usize::MAX).unwrap();
        assert_eq!(counters(&ctx), (0, usize::MAX, usize::MAX));
        assert_eq!(ctx.reserve(1).unwrap_err().message, "memory size overflow");
        drop(full);
        assert_eq!(counters(&ctx), (0, usize::MAX, 0));
    }

    #[test]
    #[cfg(not(target_os = "wasi"))]
    fn concurrent_drops_do_not_lose_reservations() {
        let mut ctx = CallContext::new(CallOptions::default());
        let (send, receive) = mpsc::sync_channel(32);
        let worker = move || {
            while let Ok(charge) = receive.recv() {
                drop(charge);
            }
        };
        let ((), retained) = crate::threads::alongside(worker, || {
            let retained = ctx.reserve(7).unwrap();
            for _ in 0..10_000 {
                send.send(ctx.reserve(13).unwrap()).unwrap();
                let temporary = ctx.reserve(11).unwrap();
                drop(temporary);
            }
            drop(send);
            retained
        });
        assert_eq!(ctx.stats().retained_memory_bytes, 7);
        assert!((20..=7 + 34 * 13 + 11).contains(&ctx.stats().peak_memory_bytes));
        drop(retained);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn ignored_host_quota_errors_cannot_be_rescued_by_script() {
        for steps in [true, false] {
            let observed = Arc::new(Actor::new(None));
            let saved = observed.clone();
            let mut engine = crate::Engine::new();
            engine.register("exhaust", move |ctx, _| {
                let error = if steps {
                    ctx.charge(1_000_000).unwrap_err()
                } else {
                    ctx.reserve(16 << 20).unwrap_err()
                };
                saved.with(|saved| *saved = Some((error, counters(ctx), ctx.identity())));
                Ok(Value::nil())
            });
            let error = engine
                .compile("def run -> int\n begin\n exhaust\n 1\n rescue\n 2\n end\nend")
                .unwrap()
                .call("run", &[], CallOptions::default())
                .unwrap_err();
            let (original, stats, memory) = observed.with(Option::take).unwrap();
            assert_eq!(
                (error.kind, error.message),
                (original.kind, original.message)
            );
            assert_eq!(memory.peak.load(Ordering::Relaxed), stats.1);
            assert_eq!(memory.used(), 0);
        }
    }

    #[cfg(feature = "tokio")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn async_resumption_and_task_drops_keep_exact_accounting() {
        let observed = Arc::new(Actor::new(None));
        let saved = observed.clone();
        let mut engine = crate::Engine::new();
        engine.register_method(
            "transfer",
            crate::HostMethod::new_async("transfer", move |call, _, _| {
                let saved = saved.clone();
                Box::pin(async move {
                    let (temporary, before, allocated) = {
                        let ctx = call.context()?;
                        saved.with(|memory| *memory = Some(ctx.identity()));
                        let before = counters(ctx);
                        let value = ctx.bytes(&[b'x'; 512])?;
                        let allocated = counters(ctx);
                        (value, before, allocated)
                    };
                    crate::asynchronous::blocking(move || drop(temporary))
                        .await
                        .unwrap();
                    tokio::task::yield_now().await;
                    let ctx = call.context()?;
                    assert_eq!(counters(ctx), (allocated.0, allocated.1, before.2));
                    ctx.bytes(b"async retained result")
                })
            }),
        );
        let script = engine.compile("def run -> any; transfer; end").unwrap();
        let result = crate::asynchronous::Runner::new(1)
            .unwrap()
            .call(script, "run".into(), vec![], CallOptions::default())
            .await
            .unwrap();
        let memory = observed.with(Option::take).unwrap();
        assert_eq!(memory.used(), result.stats.retained_memory_bytes);
        assert!(result.stats.retained_memory_bytes > 0);
        crate::asynchronous::blocking(move || drop(result))
            .await
            .unwrap();
        assert_eq!(memory.used(), 0);
    }

    #[test]
    fn disabled_accounting_keeps_ownership_and_zero_counters_across_buffer_cleanup() {
        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                steps: None,
                memory_bytes: None,
                recursion: 256,
            },
            accounting: false,
            ..CallOptions::default()
        });
        let mut buffer = Buffer::<u8>::with_capacity(&mut ctx, 128).unwrap();
        assert!(ctx.owns(&buffer.charge));
        buffer.data.extend_from_slice(b"0123456789");
        let mut available = ctx.reserve_available(1000);
        assert!(ctx.owns_charge(&available));
        assert_eq!(available.bytes(), 0);
        available.release(900);
        let temporary = ctx.reserve(256).unwrap().unwrap();
        assert!(ctx.owns_charge(&temporary));
        drop(temporary);
        ctx.charge(100).unwrap();
        assert_eq!(counters(&ctx), (0, 0, 0));
        assert_eq!(ctx.memory.used(), 0);
        assert_eq!(ctx.memory.peak.load(Ordering::Relaxed), 0);

        let token = ctx.cancellation().clone();
        token.cancel();
        let error = ctx.charge(16).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        // Subsequent charges immediately return the latched error.
        assert_eq!(ctx.charge(0).unwrap_err(), error);
        assert_eq!(ctx.charge(1).unwrap_err(), error);
        buffer.shrink_after_failure(None);
        drop(buffer);
        drop(available);
        assert_eq!(counters(&ctx), (0, 0, 0));
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use crate::{ErrorClass, json, regex};

    #[test]
    fn charging_a_run_matches_charging_each_step() {
        let context = |limit| {
            CallContext::new(CallOptions {
                limits: Limits {
                    steps: limit,
                    ..Limits::default()
                },
                ..CallOptions::default()
            })
        };
        for limit in [
            None,
            Some(0),
            Some(1),
            Some(15),
            Some(16),
            Some(17),
            Some(40),
        ] {
            for before in [0, 1, 15, 16, 39] {
                for units in [0, 1, 2, 16, 24, 41, 1000] {
                    let mut each = context(limit);
                    let mut run = context(limit);
                    let prepared = each.charge(before).is_ok();
                    assert_eq!(run.charge(before).is_ok(), prepared);
                    let expected = (0..units).try_for_each(|_| each.charge(1));
                    let actual = run.charge_each(units);
                    assert_eq!(
                        actual.map_err(|error| (error.kind, error.message)),
                        expected.map_err(|error| (error.kind, error.message)),
                        "{limit:?} {before} {units}"
                    );
                    assert_eq!(run.stats().steps, each.stats().steps);
                    assert_eq!(run.exhausted(), each.exhausted());
                }
            }
        }
    }

    #[test]
    fn rejected_json_and_regex_inputs_allow_further_work_without_retaining_scratch() {
        let mut ctx = CallContext::new(CallOptions::default());
        let oversized = vec![b'?'; (1 << 20) + 1];
        let before = ctx.stats();
        let error = json::parse_builtin(&mut ctx, &oversized, "JSON.parse").unwrap_err();
        assert_eq!(error.class(), Some(ErrorClass::Limit));
        assert_eq!(ctx.stats().peak_memory_bytes, before.peak_memory_bytes);
        assert_eq!(
            json::parse_builtin(&mut ctx, b"7", "JSON.parse")
                .unwrap()
                .as_int(),
            Some(7)
        );
        let deep = format!(
            "{}0{}",
            "[".repeat(MAX_VALUE_DEPTH + 1),
            "]".repeat(MAX_VALUE_DEPTH + 1)
        );
        let error = json::parse_builtin(&mut ctx, deep.as_bytes(), "JSON.parse").unwrap_err();
        assert_eq!(error.class(), Some(ErrorClass::Limit));
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        let error = regex::Utility::Match
            .call(
                &mut ctx,
                &[Value::bytes(b"a"), Value::bytes(oversized)],
                &[],
                false,
            )
            .unwrap_err();
        assert_eq!(error.class(), Some(ErrorClass::Limit));
        let steps = ctx.stats().steps;
        ctx.charge(1).unwrap();
        assert_eq!(ctx.stats().steps, steps + 1);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn scan_table_guard_and_output_exhaustion_have_different_continuation_rules() {
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.steps = None;
        let error = regex::operations::member(
            &mut ctx,
            "scan",
            &Value::bytes(vec![b'a'; 20000]),
            &[Value::bytes(b"()".repeat(1000))],
            false,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "string.scan match table exceeds limit 268435456 bytes"
        );
        assert_eq!(error.class(), Some(ErrorClass::Limit));
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        ctx.charge(1).unwrap();
        let error = regex::operations::member(
            &mut ctx,
            "scan",
            &Value::bytes(vec![b'a'; 40000]),
            &[Value::bytes(b"a")],
            false,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "output limit exceeded: string.scan output exceeds limit 1048576 bytes"
        );
        assert_eq!(error.class(), Some(ErrorClass::Limit));
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(ctx.checkpoint().unwrap_err(), error);
        assert_eq!(ctx.bytes(b"x").unwrap_err(), error);
    }

    #[test]
    fn guards_cannot_replace_existing_budget_exhaustion_or_host_cancellation() {
        for kind in [
            ErrorKind::Steps,
            ErrorKind::Memory,
            ErrorKind::Cancelled,
            ErrorKind::Deadline,
        ] {
            let mut ctx = CallContext::new(CallOptions::default());
            let error = match kind {
                ErrorKind::Steps => ctx.charge(u64::MAX).unwrap_err(),
                ErrorKind::Memory => ctx.check_memory(usize::MAX).unwrap_err(),
                ErrorKind::Cancelled => {
                    ctx.cancellation().cancel();
                    ctx.checkpoint().unwrap_err()
                }
                ErrorKind::Deadline => {
                    ctx.options.deadline = Some(Instant::now());
                    ctx.checkpoint().unwrap_err()
                }
                _ => panic!("unexpected test fixture"),
            };
            let steps = ctx.stats().steps;
            assert_eq!(
                json::parse_builtin(&mut ctx, &vec![b'?'; (1 << 20) + 1], "JSON.parse")
                    .unwrap_err(),
                error
            );
            assert_eq!(ctx.bytes(b"x").unwrap_err(), error);
            assert_eq!(ctx.stats().steps, steps);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn guards_observe_new_cancellation_and_deadlines_before_reporting_input_errors() {
        for deadline in [false, true] {
            let mut ctx = CallContext::new(CallOptions::default());
            if deadline {
                ctx.options.deadline = Some(Instant::now());
            } else {
                ctx.cancellation().cancel();
            }
            let error = json::parse_builtin(&mut ctx, &vec![b'?'; (1 << 20) + 1], "JSON.parse")
                .unwrap_err();
            assert_eq!(
                error.kind,
                if deadline {
                    ErrorKind::Deadline
                } else {
                    ErrorKind::Cancelled
                }
            );
            assert_eq!(error.class(), None);
            assert_eq!(ctx.checkpoint().unwrap_err(), error);
        }
    }

    #[test]
    fn foreign_entropy_errors_preserve_metadata_without_spending_the_current_budget() {
        let mut foreign = CallContext::new(CallOptions::default());
        let original = foreign.charge(u64::MAX).unwrap_err();
        let mut ctx = CallContext::new(CallOptions::default());
        let supplied = original.clone();
        ctx.random_source = Some(Arc::new(move |_, _| Err(supplied.clone())));
        let error = crate::random::Method::Id
            .call(&mut ctx, &[], &[], false)
            .unwrap_err();
        assert_eq!(error, original);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        ctx.charge(1).unwrap();
        assert_eq!(
            json::parse_builtin(&mut ctx, b"7", "JSON.parse")
                .unwrap()
                .as_int(),
            Some(7)
        );
        assert_eq!(foreign.checkpoint().unwrap_err(), original);
    }
}

/// What the engine calls the first time each budget stops the work it
/// bounds, once set; see [`set_budget_hook`].
static HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Whether [`HOOK`] is called. The trip path runs inside the object heap's
/// methods, so this is a flag beside the hook rather than an actor.
static HOOK_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets a function the engine calls, on the thread doing the work, the
/// first time any call's or compilation's budget stops it: its steps, its
/// memory, its deadline or its cancellation. A test measures with it what
/// the work does after it should stop. A process has one such function:
/// `None` turns it off, and `Some` of the same function back on.
#[doc(hidden)]
pub fn set_budget_hook(hook: Option<fn()>) {
    use std::sync::atomic::Ordering;
    let Some(hook) = hook else {
        HOOK_ON.store(false, Ordering::Release);
        return;
    };
    let set = HOOK.get_or_init(|| hook);
    assert!(
        std::ptr::fn_addr_eq(*set, hook),
        "a process has one budget hook; this one was set with another"
    );
    HOOK_ON.store(true, Ordering::Release);
}

/// Tells the hook [`set_budget_hook`] set, if any, that a budget stopped its
/// work.
pub(crate) fn tripped() {
    if HOOK_ON.load(std::sync::atomic::Ordering::Acquire)
        && let Some(hook) = HOOK.get()
    {
        hook();
    }
}
