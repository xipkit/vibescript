use crate::{
    CallContext, Error, ErrorKind, Result, Value,
    actor::Actor,
    budget::{Buffer, Charge, MAX_VALUE_DEPTH, Memory},
    checked::{Access, Checked, violation},
    hash::Hash,
    memo::Memo,
    namespace::Namespace,
    value::Kind,
};
use std::num::NonZeroU64;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

mod fields;
use fields::Fields;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
const MIN_GC_THRESHOLD: usize = 32;

pub(crate) struct Heap {
    owner: Arc<Memory>,
    data: Actor<Data>,
    _header: Option<Charge>,
}

impl Heap {
    /// Runs `f` with the heap's table, one caller at a time. A table that a
    /// panicking method left behind may be half changed, so it is never
    /// used again: every later call fails with an internal error.
    fn with<R>(&self, f: impl FnOnce(&mut Data) -> Result<R>) -> Result<R> {
        self.data
            .try_with(f)
            .map_err(|_| Error::from(violation("instance heap lock is poisoned")))?
    }

    /// Runs `f` with the heap's table for reading, as [`Self::with`] does.
    fn read<R>(&self, f: impl FnOnce(&Data) -> Result<R>) -> Result<R> {
        self.data
            .try_read(f)
            .map_err(|_| Error::from(violation("instance heap lock is poisoned")))?
    }
}

pub(crate) type Snapshots = Memo<NonZeroU64, Arc<Instance>>;

struct Data {
    entries: Buffer<Entry>,
    classes: Buffer<Arc<Namespace>>,
    imports: Memo<NonZeroU64, Arc<Identity>>,
    next_sequence: u64,
    next_gc: usize,
    pending: Buffer<usize>,
    /// Container frames for garbage-collection marking. Capacity is reserved
    /// when fields are written so marking never allocates, including during
    /// cleanup after the budget is exhausted.
    scratch: Buffer<(Value, usize)>,
}

/// Lazily copied elements of one container being mapped between handle kinds.
enum Mapped {
    Array(Buffer<Value>),
    Hash(Buffer<(Value, Value)>),
}

struct MapFrame<'a> {
    source: &'a Value,
    position: usize,
    mapped: Option<Mapped>,
}

impl<'a> MapFrame<'a> {
    fn new(source: &'a Value) -> Self {
        Self {
            source,
            position: 0,
            mapped: None,
        }
    }

    fn child(&self) -> Option<&'a Value> {
        let source: &'a Value = self.source;
        match &source.0 {
            Kind::Array(array) => array.get(self.position),
            Kind::Hash(hash) => hash.buffer.data.get(self.position).map(|(_, value)| value),
            _ => None,
        }
    }

    /// Replaces one element, copying the source container on first use.
    fn assign(&mut self, ctx: &mut CallContext, index: usize, value: Value) -> Result<()> {
        match &self.source.0 {
            Kind::Array(array) => {
                if self.mapped.is_none() {
                    let mut buffer = Buffer::with_capacity(ctx, array.len())?;
                    buffer.extend(ctx, array.as_slice())?;
                    self.mapped = Some(Mapped::Array(buffer));
                }
                let Some(Mapped::Array(buffer)) = &mut self.mapped else {
                    return Err(crate::checked::internal(
                        "object traversal container and output kinds disagree",
                    ));
                };
                *buffer.at_mut(index)? = value;
            }
            Kind::Hash(hash) => {
                if self.mapped.is_none() {
                    let mut buffer = Buffer::with_capacity(ctx, hash.buffer.data.len())?;
                    buffer.extend(ctx, &hash.buffer.data)?;
                    self.mapped = Some(Mapped::Hash(buffer));
                }
                let Some(Mapped::Hash(buffer)) = &mut self.mapped else {
                    return Err(crate::checked::internal(
                        "object traversal container and output kinds disagree",
                    ));
                };
                buffer.at_mut(index)?.1 = value;
            }
            _ => {
                return Err(crate::checked::internal(
                    "object traversal container and output kinds disagree",
                ));
            }
        }
        Ok(())
    }

    fn finish(self, ctx: &mut CallContext) -> Result<Option<Value>> {
        match (&self.source.0, self.mapped) {
            (_, None) => Ok(None),
            (Kind::Array(_), Some(Mapped::Array(buffer))) => {
                Value::from_array(ctx, buffer).map(Some)
            }
            (Kind::Hash(hash), Some(Mapped::Hash(buffer))) => {
                let mut mapped = Hash::from_entries(ctx, buffer)?;
                mapped.set_object(hash.is_object());
                mapped.tag = hash.tag;
                Value::from_hash(ctx, mapped).map(Some)
            }
            _ => Err(crate::checked::internal(
                "object traversal container and output kinds disagree",
            )),
        }
    }
}

struct Entry {
    internal: Arc<Instance>,
    /// The ordinary import to forget when this entry is swept.
    imported_from: Option<NonZeroU64>,
    fields: Fields,
}

struct Identity {
    id: NonZeroU64,
    sequence: u64,
    nominal_scope: u64,
    roots: AtomicUsize,
    marked: AtomicBool,
    slot: AtomicUsize,
    class: Arc<Namespace>,
    _header: Option<Charge>,
}

/// Who holds an instance handle: a value outside the heap, which roots the
/// instance and keeps the heap alive, or the heap's own table and the fields
/// stored in it.
///
/// The table owns its instances, and an instance stored in a field points
/// back at the table that owns it. A strong pointer there would be a cycle
/// the budget could never collect, and an id would need the heap in hand at
/// every field read, which `with_field_names` and `field_name` have no
/// context for. So this is the runtime's one back-reference.
enum Owner {
    External(Arc<Heap>),
    #[allow(
        clippy::disallowed_types,
        reason = "the runtime's one back-reference; see the enum's documentation"
    )]
    Internal(std::sync::Weak<Heap>),
}

impl Owner {
    /// The heap's own handle to an instance in its table, which must not
    /// keep the heap alive.
    #[allow(
        clippy::disallowed_methods,
        reason = "the runtime's one back-reference; see the enum's documentation"
    )]
    fn internal(heap: &Arc<Heap>) -> Self {
        Self::Internal(Arc::downgrade(heap))
    }
}

/// A test's view of an invocation heap that does not hold it, since `finish`
/// and `cleanup` act on the strong count.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct HeapWatch(
    #[allow(
        clippy::disallowed_types,
        reason = "a test observes the heap's lifetime without holding it"
    )]
    std::sync::Weak<Heap>,
);

#[cfg(test)]
impl HeapWatch {
    /// The heap, while it lives.
    pub fn upgrade(&self) -> Option<Arc<Heap>> {
        self.0.upgrade()
    }

    /// Whether the heap has been dropped.
    pub fn gone(&self) -> bool {
        self.0.strong_count() == 0
    }
}

#[cfg(test)]
pub(crate) fn inspect_slot_for_test(instance: &Arc<Instance>, field: usize) -> Option<Value> {
    let heap = instance.heap().ok()?;
    heap.read(|data| Ok(data.fields(instance)?.get(field).cloned()))
        .ok()
        .flatten()
}

/// Watches the invocation heap of `ctx`, if it has one.
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a test observes the heap's lifetime without holding it"
)]
pub(crate) fn watch_heap(ctx: &CallContext) -> HeapWatch {
    HeapWatch(
        ctx.objects
            .as_ref()
            .map_or_else(std::sync::Weak::new, Arc::downgrade),
    )
}

pub(crate) struct Instance {
    identity: Arc<Identity>,
    owner: Owner,
    _header: Option<Charge>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if matches!(self.owner, Owner::External(_)) {
            self.identity.roots.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl std::fmt::Debug for Instance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Instance")
            .field(&self.identity.class.definition.name)
            .finish()
    }
}

impl Instance {
    /// Identifies the instance across internal and external handles and heap compaction.
    pub(crate) fn id(&self) -> NonZeroU64 {
        self.identity.id
    }

    /// Allocation order within this heap, stable across collection and
    /// independent of the process-wide IDs used for imports.
    pub(crate) fn heap_sequence(&self) -> u64 {
        self.identity.sequence
    }

    /// Identifies a type scope independently of copies of its mutable state.
    pub(crate) fn nominal_scope(&self) -> u64 {
        self.identity.nominal_scope
    }

    pub fn class(&self) -> &Arc<Namespace> {
        &self.identity.class
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }

    pub(crate) fn alive(&self) -> bool {
        self.identity.slot.load(Ordering::Relaxed) != usize::MAX
    }

    pub(crate) fn rooted(&self) -> bool {
        matches!(self.owner, Owner::External(_))
    }

    fn heap(&self) -> Result<Arc<Heap>> {
        match &self.owner {
            Owner::External(heap) => Ok(heap.clone()),
            Owner::Internal(heap) => heap
                .upgrade()
                .ok_or_else(|| Error::new(ErrorKind::Type, "expired instance reference")),
        }
    }

    fn writable_heap(&self, ctx: &CallContext) -> Result<Arc<Heap>> {
        let heap = self.heap()?;
        if !Arc::ptr_eq(&heap.owner, &ctx.identity()) {
            return Err(Error::new(
                ErrorKind::Type,
                "instance belongs to a different invocation",
            ));
        }
        Ok(heap)
    }
}

pub(crate) fn unroot(instance: &Arc<Instance>) -> Result<Arc<Instance>> {
    let heap = instance.heap()?;
    heap.read(|data| {
        data.entries
            .data
            .get(instance.identity.slot.load(Ordering::Relaxed))
            .filter(|entry| entry.internal.same(instance))
            .map(|entry| entry.internal.clone())
            .ok_or_else(|| Error::new(ErrorKind::Type, "expired instance reference"))
    })
}

impl PartialEq for Instance {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}

impl Eq for Instance {}

fn local(ctx: &mut CallContext) -> Result<Arc<Heap>> {
    if let Some(heap) = &ctx.objects {
        return Ok(heap.clone());
    }
    let header = ctx.reserve(size_of::<Heap>() + 2 * size_of::<usize>())?;
    let heap = Arc::new(Heap {
        owner: ctx.identity(),
        data: Actor::new(Data {
            entries: Buffer::empty(),
            classes: Buffer::empty(),
            imports: Memo::new(),
            next_sequence: 0,
            next_gc: MIN_GC_THRESHOLD,
            pending: Buffer::empty(),
            scratch: Buffer::empty(),
        }),
        _header: header,
    });
    ctx.objects = Some(heap.clone());
    Ok(heap)
}

pub(crate) fn environment(ctx: &mut CallContext) -> Result<Arc<Instance>> {
    new(ctx, environment_class())
}

/// Captures an unbound program's state without changing its declaration types.
pub(crate) fn snapshot_environment(ctx: &mut CallContext) -> Result<Arc<Instance>> {
    new_scoped(ctx, environment_class(), Some(0))
}

fn environment_class() -> &'static Arc<Namespace> {
    static TEMPLATE: std::sync::OnceLock<Arc<Namespace>> = std::sync::OnceLock::new();
    TEMPLATE.get_or_init(|| {
        Namespace::untracked(crate::namespace::Definition::new(
            usize::MAX,
            "<environment>".into(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
            None,
        ))
    })
}

pub(crate) fn new(ctx: &mut CallContext, class: &Arc<Namespace>) -> Result<Arc<Instance>> {
    new_scoped(ctx, class, None)
}

fn new_scoped(
    ctx: &mut CallContext,
    class: &Arc<Namespace>,
    nominal_scope: Option<u64>,
) -> Result<Arc<Instance>> {
    let heap = local(ctx)?;
    if heap.read(|data| Ok(data.entries.data.len() >= data.next_gc))? {
        collect(ctx, &heap, false)?;
    }
    let imported = (class.environment.is_some() || ctx.snapshot_namespaces.is_some())
        .then(|| Namespace::import(ctx, class))
        .transpose()?;
    let class = imported.as_ref().unwrap_or(class);
    let known = heap.read(|data| {
        for candidate in &data.classes.data {
            ctx.charge(1)?;
            if candidate.same_binding(class) {
                return Ok(Some(candidate.clone()));
            }
        }
        Ok(None)
    })?;
    let class = if let Some(known) = known {
        known
    } else {
        // Importing a captured environment can allocate objects in this heap.
        let class = Namespace::import(ctx, class)?;
        heap.with(|data| {
            let class = data.namespace(ctx, &heap, &class, true)?.unwrap_or(class);
            data.classes.push(ctx, class.clone())?;
            Ok(class)
        })?
    };
    let identity_header = ctx.reserve(size_of::<Identity>() + 2 * size_of::<usize>())?;
    let internal_header = ctx.reserve(size_of::<Instance>() + 2 * size_of::<usize>())?;
    let external_header = ctx.reserve(size_of::<Instance>() + 2 * size_of::<usize>())?;
    heap.with(|data| {
        let mut id = NEXT_ID.load(Ordering::Relaxed);
        let id = loop {
            let Some(next) = id.checked_add(1) else {
                return ctx.fail(ErrorKind::Memory, "instance identity space exhausted");
            };
            match NEXT_ID.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break id,
                Err(current) => id = current,
            }
        };
        let needed = data.entries.data.len() + 1;
        if needed > data.pending.data.capacity() {
            data.pending
                .ensure(ctx, needed.max(8).next_power_of_two())?;
        }
        let identity = Arc::new(Identity {
            id: NonZeroU64::new(id).ok_or(violation("zero instance identity"))?,
            sequence: data.next_sequence,
            nominal_scope: nominal_scope.unwrap_or(id),
            roots: AtomicUsize::new(1),
            marked: AtomicBool::new(false),
            slot: AtomicUsize::new(data.entries.data.len()),
            class,
            _header: identity_header,
        });
        let internal = Arc::new(Instance {
            identity: identity.clone(),
            owner: Owner::internal(&heap),
            _header: internal_header,
        });
        let external = Arc::new(Instance {
            identity,
            owner: Owner::External(heap.clone()),
            _header: external_header,
        });
        let fields = Fields::new(internal.class());
        data.entries.push(
            ctx,
            Entry {
                internal,
                imported_from: None,
                fields,
            },
        )?;
        // The checked global ID counter advances at least once per allocation.
        data.next_sequence += 1;
        Ok(external)
    })
}

impl Data {
    /// The fields of an instance in this heap, found by its slot.
    #[inline]
    #[track_caller]
    fn fields(&self, instance: &Instance) -> Access<&Fields> {
        let slot = instance.identity.slot.load(Ordering::Relaxed);
        Ok(&self.entries.at(slot)?.fields)
    }

    /// The fields of an instance in this heap, mutably.
    #[inline]
    #[track_caller]
    fn fields_mut(&mut self, instance: &Instance) -> Access<&mut Fields> {
        let slot = instance.identity.slot.load(Ordering::Relaxed);
        Ok(&mut self.entries.at_mut(slot)?.fields)
    }

    fn root(
        &self,
        ctx: &mut CallContext,
        heap: &Arc<Heap>,
        identity: &Arc<Identity>,
    ) -> Result<Arc<Instance>> {
        self.entries
            .data
            .get(identity.slot.load(Ordering::Relaxed))
            .filter(|entry| Arc::ptr_eq(identity, &entry.internal.identity))
            .ok_or_else(|| Error::new(ErrorKind::Type, "expired instance reference"))?;
        let header = ctx.reserve(size_of::<Instance>() + 2 * size_of::<usize>())?;
        identity.roots.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Instance {
            identity: identity.clone(),
            owner: Owner::External(heap.clone()),
            _header: header,
        }))
    }

    fn instance(
        &self,
        ctx: &mut CallContext,
        heap: &Arc<Heap>,
        instance: &Arc<Instance>,
        internal: bool,
    ) -> Result<Option<Arc<Instance>>> {
        if !Arc::ptr_eq(heap, &instance.heap()?) {
            return Err(Error::new(
                ErrorKind::Type,
                "instance field belongs to a different invocation",
            ));
        }
        match (&instance.owner, internal) {
            (Owner::Internal(_), true) | (Owner::External(_), false) => Ok(None),
            (_, true) => {
                let slot = instance.identity.slot.load(Ordering::Relaxed);
                Ok(Some(self.entries.at(slot)?.internal.clone()))
            }
            (_, false) => self.root(ctx, heap, &instance.identity).map(Some),
        }
    }

    fn namespace(
        &self,
        ctx: &mut CallContext,
        heap: &Arc<Heap>,
        namespace: &Arc<Namespace>,
        internal: bool,
    ) -> Result<Option<Arc<Namespace>>> {
        let Some(environment) = &namespace.environment else {
            return Ok(None);
        };
        ctx.charge(1)?;
        self.instance(ctx, heap, environment, internal)?
            .map(|environment| Namespace::with_environment(ctx, namespace, environment))
            .transpose()
    }

    /// Converts instance references inside a field value between internal and
    /// external handles. Containers are copied only along paths that change;
    /// the walk keeps its frames in a metered buffer sized from the cached
    /// height and never recurses natively. Only value containers count toward depth.
    fn map(
        &mut self,
        ctx: &mut CallContext,
        heap: &Arc<Heap>,
        value: &Value,
        internal: bool,
    ) -> Result<Option<Value>> {
        ctx.charge(1)?;
        nesting(ctx, value.depth())?;
        if value.summary().no_instances() {
            return Ok(None);
        }
        if !matches!(value.0, Kind::Array(_) | Kind::Hash(_)) {
            return self.leaf(ctx, heap, value, internal);
        }
        let mut frames = Buffer::with_capacity(ctx, value.depth().min(MAX_VALUE_DEPTH))?;
        frames.push(ctx, MapFrame::new(value))?;
        loop {
            let frame = frames
                .data
                .last_mut()
                .ok_or(violation("missing object mapping frame"))?;
            let Some(child) = frame.child() else {
                let finished = frames
                    .data
                    .pop()
                    .ok_or(violation("missing finished object mapping frame"))?;
                let mapped = finished.finish(ctx)?;
                let Some(parent) = frames.data.last_mut() else {
                    return Ok(mapped);
                };
                if let Some(mapped) = mapped {
                    let index = parent.position - 1;
                    parent.assign(ctx, index, mapped)?;
                }
                continue;
            };
            let index = frame.position;
            frame.position += 1;
            ctx.charge(1)?;
            if child.summary().no_instances() {
                continue;
            }
            if matches!(child.0, Kind::Array(_) | Kind::Hash(_)) {
                frames.push(ctx, MapFrame::new(child))?;
            } else if let Some(mapped) = self.leaf(ctx, heap, child, internal)? {
                frames
                    .data
                    .last_mut()
                    .ok_or(violation("missing object mapping frame"))?
                    .assign(ctx, index, mapped)?;
            }
        }
    }

    fn leaf(
        &self,
        ctx: &mut CallContext,
        heap: &Arc<Heap>,
        value: &Value,
        internal: bool,
    ) -> Result<Option<Value>> {
        match &value.0 {
            Kind::Function(function) => self
                .instance(ctx, heap, &function.environment, internal)?
                .map(|environment| {
                    crate::exports::Function::with_environment(ctx, function, environment)
                        .map(|value| Value(Kind::Function(value)))
                })
                .transpose(),
            Kind::Instance(instance) => self
                .instance(ctx, heap, instance, internal)
                .map(|value| value.map(|value| Value(Kind::Instance(value)))),
            Kind::Namespace(namespace) => self
                .namespace(ctx, heap, namespace, internal)
                .map(|value| value.map(|value| Value(Kind::Namespace(value)))),
            _ => Ok(None),
        }
    }

    /// Reserves marking frames for a field value before it is stored.
    fn reserve_scratch(&mut self, ctx: &mut CallContext, depth: usize) -> Result<()> {
        if depth > self.scratch.data.capacity() {
            self.scratch.ensure(ctx, depth.max(8).next_power_of_two())?;
        }
        Ok(())
    }

    fn has_objects(&mut self, ctx: &mut CallContext, inputs: &[Value]) -> Result<bool> {
        for input in inputs {
            if is_object_leaf(input) {
                return Ok(true);
            }
            if input.summary().no_instances() {
                continue;
            }
            self.scratch.data.clear();
            let result = walk_has_objects(input, &mut self.scratch.data, &mut || ctx.charge(1));
            self.scratch.data.clear();
            if result? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn is_object_leaf(value: &Value) -> bool {
    match &value.0 {
        Kind::Instance(_) | Kind::Function(_) => true,
        Kind::Namespace(namespace) => namespace.environment.is_some(),
        _ => false,
    }
}

fn value_may_contain_objects(value: &Value) -> bool {
    !value.summary().no_instances()
}

fn walk_has_objects(
    root: &Value,
    scratch: &mut Vec<(Value, usize)>,
    tick: &mut impl FnMut() -> Result<()>,
) -> Result<bool> {
    if is_object_leaf(root) {
        return Ok(true);
    }
    if !matches!(root.0, Kind::Array(_) | Kind::Hash(_)) {
        return Ok(false);
    }
    if scratch.len() == scratch.capacity() {
        return Ok(true);
    }
    scratch.push((root.clone(), 0));
    loop {
        let Some((container, position)) = scratch.last_mut() else {
            return Ok(false);
        };
        let child = match &container.0 {
            Kind::Array(array) => array.get(*position),
            Kind::Hash(hash) => hash.buffer.data.get(*position).map(|(_, value)| value),
            _ => {
                return Err(crate::checked::internal(
                    "object traversal container and output kinds disagree",
                ));
            }
        };
        let Some(child) = child else {
            scratch.pop();
            continue;
        };
        *position += 1;
        tick()?;
        if is_object_leaf(child) {
            return Ok(true);
        }
        let next = if matches!(child.0, Kind::Array(_) | Kind::Hash(_)) {
            Some(child.clone())
        } else {
            None
        };
        if let Some(next) = next {
            if scratch.len() == scratch.capacity() {
                return Ok(true);
            }
            scratch.push((next, 0));
        }
    }
}

fn nesting(ctx: &mut CallContext, depth: usize) -> Result<()> {
    if depth > MAX_VALUE_DEPTH {
        return ctx.guard(ErrorKind::Recursion, "instance field nesting too deep");
    }
    Ok(())
}

pub(crate) fn field(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
) -> Result<Option<Value>> {
    let heap = instance.heap()?;
    heap.with(|data| {
        let fields = data.fields(instance)?;
        let Some(index) = fields.find(ctx, instance.class(), name)? else {
            return Ok(None);
        };
        let value = fields
            .get(index)
            .ok_or(violation("missing resolved instance field"))?
            .clone();
        Ok(Some(data.map(ctx, &heap, &value, false)?.unwrap_or(value)))
    })
}

/// Reads a compiler-selected field without looking up its name.
pub(crate) fn get_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    slot: usize,
) -> Result<Value> {
    let heap = instance.heap()?;
    heap.with(|data| {
        let Some(value) = data.fields(instance)?.get(slot).cloned() else {
            return Ok(Value::nil());
        };
        Ok(data.map(ctx, &heap, &value, false)?.unwrap_or(value))
    })
}

pub(crate) enum ArrayElement {
    Found(Value),
    Missing(usize),
}

/// Selects under the heap lock and promotes only the selected subtree. A
/// non-array declines without charging so ordinary receiver dispatch can run.
pub(crate) fn slot_element(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    slot: usize,
    index: i64,
) -> Result<Option<ArrayElement>> {
    let heap = instance.heap()?;
    heap.with(|data| {
        let Some(field @ Value(Kind::Array(array))) = data.fields(instance)?.get(slot) else {
            return Ok(None);
        };
        ctx.charge(1)?;
        nesting(ctx, field.depth())?;
        let Some(value) = crate::ops::normalized(index, array.len()).and_then(|i| array.get(i))
        else {
            return Ok(Some(ArrayElement::Missing(array.len())));
        };
        let value = value.clone();
        let value = if field.summary().no_instances() {
            value
        } else {
            data.map(ctx, &heap, &value, false)?.unwrap_or(value)
        };
        Ok(Some(ArrayElement::Found(value)))
    })
}

/// Addresses a compiler-selected field, preserving first-write order.
pub(crate) fn address_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    slot: usize,
) -> Result<crate::address::Address> {
    let heap = instance.writable_heap(ctx)?;
    heap.with(|data| {
        let instance = data
            .instance(ctx, &heap, instance, false)?
            .unwrap_or_else(|| instance.clone());
        let fields = data.fields_mut(&instance)?;
        if fields.get(slot).is_none() {
            fields.set_slot(ctx, slot, Value::nil())?;
        }
        let value = fields
            .get(slot)
            .ok_or(violation("missing addressed instance slot"))?
            .clone();
        let value = data.map(ctx, &heap, &value, false)?.unwrap_or(value);
        Ok(crate::address::Address::object(instance, slot, value))
    })
}

/// Renders with the instance's field names, as for a lookup-failure suggestion.
pub(crate) fn with_field_names<R>(
    instance: &Arc<Instance>,
    render: impl FnOnce(&mut dyn Iterator<Item = &[u8]>) -> R,
) -> Result<R> {
    let heap = instance.heap()?;
    heap.read(|data| {
        let fields = data.fields(instance)?;
        Ok(render(&mut fields.names(instance.class())))
    })
}

pub(crate) fn children(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    values: &mut Buffer<Value>,
) -> Result<()> {
    let heap = instance.heap()?;
    heap.read(|data| {
        if let Some(environment) = &instance.class().environment {
            ctx.charge(1)?;
            values.push(ctx, Value(Kind::Instance(environment.clone())))?;
        }
        let fields = data.fields(instance)?;
        for (_, value) in fields.iter().rev() {
            ctx.charge(1)?;
            values.push(ctx, value.clone())?;
        }
        Ok(())
    })
}

pub(crate) fn bindings(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
) -> Result<Buffer<(Value, Value)>> {
    let heap = instance.heap()?;
    heap.with(|data| {
        let fields = data.fields(instance)?;
        let mut values = fields.bindings(ctx, instance.class())?;
        for (_, value) in &mut values.data {
            ctx.charge(1)?;
            if let Some(mapped) = data.map(ctx, &heap, value, false)? {
                *value = mapped;
            }
        }
        Ok(values)
    })
}

pub(crate) fn set(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
    value: &Value,
) -> Result<()> {
    let heap = instance.writable_heap(ctx)?;
    let value = ctx.import(value)?;
    heap.with(|data| {
        let value = data.map(ctx, &heap, &value, true)?.unwrap_or(value);
        data.reserve_scratch(ctx, value.depth())?;
        data.fields_mut(instance)?
            .set(ctx, instance.class(), name, value)
    })
}

pub(crate) fn address(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
) -> Result<crate::address::Address> {
    let heap = instance.writable_heap(ctx)?;
    heap.with(|data| {
        let instance = data
            .instance(ctx, &heap, instance, false)?
            .unwrap_or_else(|| instance.clone());
        let fields = data.fields_mut(&instance)?;
        let field = if let Some(field) = fields.find(ctx, instance.class(), name)? {
            field
        } else {
            fields.set(ctx, instance.class(), name, Value::nil())?;
            fields
                .find(ctx, instance.class(), name)?
                .ok_or(violation("missing inserted instance field"))?
        };
        let value = fields
            .get(field)
            .ok_or(violation("missing addressed instance field"))?
            .clone();
        let value = data.map(ctx, &heap, &value, false)?.unwrap_or(value);
        Ok(crate::address::Address::object(
            instance.clone(),
            field,
            value,
        ))
    })
}

pub(crate) enum FieldName {
    Declared(Arc<Namespace>, usize),
    Named(Value),
}

impl FieldName {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Declared(class, slot) => Some(class.field_layout()?.get(*slot)?.as_bytes()),
            Self::Named(value) => value.as_bytes(),
        }
    }
}

pub(crate) fn field_name(instance: &Arc<Instance>, field: usize) -> Result<FieldName> {
    if let Some(layout) = instance.class().field_layout() {
        layout.at(field)?;
        return Ok(FieldName::Declared(instance.class().clone(), field));
    }
    let heap = instance.heap()?;
    heap.read(|data| {
        let fields = data.fields(instance)?;
        let Fields::Named(named) = fields else {
            return Err(crate::checked::internal(
                "dynamic field names require named storage",
            ));
        };
        Ok(FieldName::Named(named.buffer.at(field)?.0.clone()))
    })
}

pub(crate) fn field_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
) -> Result<Option<usize>> {
    let heap = instance.heap()?;
    heap.read(|data| data.fields(instance)?.find(ctx, instance.class(), name))
}

pub(crate) struct TakenSlot {
    kind: fields::TakenField,
    backup: Option<Value>,
    scratch_capacity: usize,
    needs_map: bool,
}

impl TakenSlot {
    pub(crate) fn has_backup(&self) -> bool {
        self.backup.is_some()
    }
}

/// Clears a pre-resolved instance field slot for an in-place address update,
/// validating writability, reserving GC scratch for known inputs, and returning
/// `None` when moving would require fallible re-mapping on rollback.
pub(crate) fn take_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    field: usize,
    current: &Value,
    path_len: usize,
    inputs: &[Value],
    rollback: bool,
) -> Result<Option<TakenSlot>> {
    let heap = instance.writable_heap(ctx)?;
    heap.with(|data| {
        if !data.fields(instance)?.slot_present(field)? {
            return Ok(None);
        }
        let same_as_current = {
            let previous = data
                .fields(instance)?
                .get(field)
                .ok_or(violation("present field slot must exist"))?;
            crate::address::same_storage(previous, current) && !is_object_leaf(previous)
        };
        let mut inputs_have_objects = false;
        if rollback && same_as_current {
            let mut max_input_depth = 0usize;
            let mut has_container = false;
            for input in inputs {
                if is_object_leaf(input) {
                    return Ok(None);
                }
                if matches!(input.0, Kind::Array(_) | Kind::Hash(_)) {
                    if input.depth() > MAX_VALUE_DEPTH {
                        return Ok(None);
                    }
                    has_container = true;
                    max_input_depth = max_input_depth.max(input.depth());
                }
            }
            let prev_depth = data
                .fields(instance)?
                .get(field)
                .ok_or(violation("present field slot must exist"))?
                .depth();
            let needed_depth = if max_input_depth > 0 {
                prev_depth
                    .max(path_len.saturating_add(1).saturating_add(max_input_depth))
                    .min(MAX_VALUE_DEPTH)
            } else {
                prev_depth
            };
            data.reserve_scratch(ctx, needed_depth)?;
            if has_container && data.has_objects(ctx, inputs)? {
                return Ok(None);
            }
        } else if !rollback {
            inputs_have_objects = inputs.iter().any(value_may_contain_objects);
        }
        let scratch_capacity = data.scratch.data.capacity();
        let (previous, kind) = data.fields_mut(instance)?.take_slot_direct(field)?;
        let backup = (!same_as_current).then_some(previous);
        let needs_map = !same_as_current || inputs_have_objects;
        Ok(Some(TakenSlot {
            kind,
            backup,
            scratch_capacity,
            needs_map,
        }))
    })
}

/// Restores a slot cleared by [`take_slot`] without allocating or charging steps.
pub(crate) fn restore_slot(instance: &Arc<Instance>, field: usize, taken: TakenSlot, value: Value) {
    let Ok(heap) = instance.heap() else {
        return;
    };
    let restored = taken.backup.unwrap_or(value);
    let Ok(()) = heap.with(|data| {
        if let Ok(fields) = data.fields_mut(instance) {
            fields.restore_taken_slot(field, taken.kind, restored);
        }
        Ok(())
    }) else {
        return;
    };
}

/// Performs any fallible internal mapping and scratch reservation needed before
/// committing `updated` to a slot cleared by [`take_slot`].
pub(crate) fn prepare_commit(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    taken: &TakenSlot,
    updated: &Value,
) -> Result<Option<Value>> {
    if !taken.needs_map && updated.depth() <= taken.scratch_capacity {
        return Ok(None);
    }
    let heap = instance.writable_heap(ctx)?;
    heap.with(|data| {
        let mapped = if taken.needs_map {
            data.map(ctx, &heap, updated, true)?
        } else {
            None
        };
        let depth = mapped.as_ref().unwrap_or(updated).depth();
        data.reserve_scratch(ctx, depth)?;
        Ok(mapped)
    })
}

/// Writes the prepared value back to a pre-resolved slot without fallible work.
pub(crate) fn finish_commit(
    instance: &Arc<Instance>,
    field: usize,
    taken: TakenSlot,
    value: Value,
) -> Result<()> {
    let heap = instance.heap()?;
    heap.with(|data| {
        #[cfg(debug_assertions)]
        if !taken.needs_map {
            data.scratch.data.clear();
            let has = walk_has_objects(&value, &mut data.scratch.data, &mut || Ok(()))?;
            data.scratch.data.clear();
            debug_assert!(!has, "unmapped object value committed to instance slot");
        }
        data.fields_mut(instance)?
            .write_taken_slot(field, taken.kind, value)
            .map_err(Into::into)
    })
}

pub(crate) fn set_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    field: usize,
    value: Value,
) -> Result<()> {
    let heap = instance.writable_heap(ctx)?;
    let value = ctx.import(&value)?;
    heap.with(|data| {
        let value = data.map(ctx, &heap, &value, true)?.unwrap_or(value);
        data.reserve_scratch(ctx, value.depth())?;
        let fields = data.fields_mut(instance)?;
        fields.set_slot(ctx, field, value)
    })
}

/// Appends to declared field `slot` in place when `a` still matches its stored
/// value, mapping array operands across the heap boundary when needed.
pub(crate) fn add_slot(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    slot: usize,
    a: Value,
    b: &Value,
) -> Result<std::result::Result<Value, Value>> {
    add_in_heap(ctx, instance, a, b, |ctx, fields, a, rhs| {
        fields.add_slot(ctx, slot, a, rhs)
    })
}

/// Appends to named field `name` in place when `a` still matches its stored
/// value, returning `(field_slot, updated)` on success.
pub(crate) fn add_named(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
    a: Value,
    b: &Value,
) -> Result<std::result::Result<(usize, Value), Value>> {
    let class = instance.class().clone();
    add_in_heap(ctx, instance, a, b, |ctx, fields, a, rhs| {
        fields.add_named(ctx, &class, name, a, rhs)
    })
}

/// Concatenates string `args` onto existing named string field `name` in
/// place when `a` still shares its storage.
pub(crate) fn concat_named(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    name: &str,
    a: Value,
    args: &[Value],
) -> Result<std::result::Result<(usize, Value), Value>> {
    let heap = instance.writable_heap(ctx)?;
    let class = instance.class().clone();
    heap.with(|data| {
        data.fields_mut(instance)?
            .concat_named(ctx, &class, name, a, args)
    })
}

fn add_in_heap<T>(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    a: Value,
    b: &Value,
    apply: impl FnOnce(
        &mut CallContext,
        &mut Fields,
        Value,
        &Value,
    ) -> Result<std::result::Result<T, Value>>,
) -> Result<std::result::Result<T, Value>> {
    let heap = instance.writable_heap(ctx)?;
    let imported_b = if matches!(a.0, Kind::Array(_)) && matches!(b.0, Kind::Array(_)) {
        Some(ctx.import(b)?)
    } else {
        None
    };
    heap.with(|data| {
        let rhs = if let Some(ref imported) = imported_b {
            if data.map(ctx, &heap, imported, true)?.is_some() {
                return Ok(Err(a));
            }
            data.reserve_scratch(ctx, a.depth().max(imported.depth()))?;
            imported
        } else {
            b
        };
        let fields = data.fields_mut(instance)?;
        apply(ctx, fields, a, rhs)
    })
}

fn import_root(ctx: &mut CallContext, instance: &Arc<Instance>) -> Result<Arc<Instance>> {
    if ctx.snapshot_objects.is_some() {
        return snapshot_root(ctx, instance);
    }
    let source = instance.heap()?;
    if Arc::ptr_eq(&source.owner, &ctx.identity()) {
        return if matches!(instance.owner, Owner::External(_)) {
            Ok(instance.clone())
        } else {
            source.read(|data| data.root(ctx, &source, &instance.identity))
        };
    }
    let target = local(ctx)?;
    ctx.charge(1)?;
    let imported = target.read(|data| {
        data.imports
            .get(instance.id())
            .map(|identity| data.root(ctx, &target, identity))
            .transpose()
    })?;
    if let Some(imported) = imported {
        return Ok(imported);
    }
    let result = new_scoped(ctx, instance.class(), Some(instance.nominal_scope()))?;
    target.with(|data| {
        let slot = result.identity.slot.load(Ordering::Relaxed);
        let entry = data.entries.at_mut(slot)?;
        data.imports
            .insert(ctx, instance.id(), result.identity.clone())?;
        entry.imported_from = Some(instance.id());
        Ok(())
    })?;
    queue_import(ctx, instance, result)
}

fn snapshot_root(ctx: &mut CallContext, instance: &Arc<Instance>) -> Result<Arc<Instance>> {
    ctx.charge(1)?;
    if let Some(target) = ctx
        .snapshot_objects
        .as_ref()
        .ok_or(violation("missing object snapshot memo"))?
        .get(instance.id())
    {
        return Ok(target.clone());
    }
    let result = new_scoped(ctx, instance.class(), Some(instance.nominal_scope()))?;
    let mut copies = ctx
        .snapshot_objects
        .take()
        .ok_or(violation("missing object snapshot memo"))?;
    // Fields and class environments can already refer to the copy. Both
    // handles must resolve to it before we queue its children.
    let saved = copies
        .insert(ctx, instance.id(), result.clone())
        .and_then(|_| copies.insert(ctx, result.id(), result.clone()));
    ctx.snapshot_objects = Some(copies);
    saved?;
    queue_import(ctx, instance, result)
}

fn queue_import(
    ctx: &mut CallContext,
    instance: &Arc<Instance>,
    result: Arc<Instance>,
) -> Result<Arc<Instance>> {
    let mut pending = std::mem::replace(&mut ctx.pending_objects, Buffer::empty());
    let queued = pending.push(ctx, (instance.clone(), result.clone()));
    ctx.pending_objects = pending;
    queued?;
    Ok(result)
}

pub(crate) fn import(ctx: &mut CallContext, instance: &Arc<Instance>) -> Result<Arc<Instance>> {
    if ctx.importing_objects {
        return import_root(ctx, instance);
    }
    ctx.importing_objects = true;
    let work = (|| -> Result<Arc<Instance>> {
        let result = import_root(ctx, instance)?;
        while let Some((instance, target)) = ctx.pending_objects.data.pop() {
            ctx.charge(1)?;
            let fields = bindings(ctx, &instance)?;
            for (name, value) in fields.data {
                let value = ctx.import_rooted(&value)?;
                let name = std::str::from_utf8(
                    name.as_bytes()
                        .ok_or(violation("instance field name is not bytes"))?,
                )
                .map_err(|_| Error::new(ErrorKind::Type, "instance field name is not UTF-8"))?;
                set(ctx, &target, name, &value)?;
            }
        }
        Ok(result)
    })();
    ctx.importing_objects = false;
    ctx.pending_objects = Buffer::empty();
    work
}

pub(crate) fn finish(ctx: &mut CallContext) -> Result<()> {
    if let Some(heap) = ctx.objects.take()
        && Arc::strong_count(&heap) != 1
    {
        if let Err(error) = collect(ctx, &heap, true) {
            ctx.objects = Some(heap);
            return Err(error);
        }
        if ctx.has_grown_buffers() {
            heap.with(|data| {
                for entry in &mut data.entries.data {
                    entry.fields.shrink_grown_buffers(ctx);
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

pub(crate) fn cleanup(ctx: &mut CallContext) {
    ctx.pending_objects = Buffer::empty();
    if let Some(heap) = ctx.objects.take()
        && Arc::strong_count(&heap) != 1
    {
        let limit = ctx.options.limits.memory_bytes;
        let reclaimed = heap.with(|data| {
            let depth = reclaim(data, &mut || Ok(())).ok();
            data.imports = Memo::new();
            data.pending = Buffer::empty();
            if depth == Some(0) {
                data.scratch = Buffer::empty();
            }
            prune_classes(data)?;
            data.classes.shrink_after_failure(limit);
            data.entries.shrink_after_failure(limit);
            data.pending.shrink_after_failure(limit);
            if ctx.has_grown_buffers() {
                for entry in &mut data.entries.data {
                    entry.fields.shrink_grown_buffers(ctx);
                }
            }
            Ok(())
        });
        // A poisoned heap may be inconsistent, so it is not reclaimed.
        if let Err(error) = reclaimed {
            let _latched = ctx.latch_internal::<()>(Err(error));
        }
    }
}

fn collect(ctx: &mut CallContext, heap: &Arc<Heap>, shrink: bool) -> Result<()> {
    heap.with(|data| {
        let depth = reclaim(data, &mut || ctx.charge(1))?;
        if depth == 0 {
            data.scratch = Buffer::empty();
        }
        let mut slot = 0;
        while let Some(class) = data.classes.data.get(slot) {
            ctx.charge(1)?;
            let mut used = false;
            for entry in &data.entries.data {
                ctx.charge(1)?;
                if entry.internal.class().same_binding(class) {
                    used = true;
                    break;
                }
            }
            if used {
                slot += 1;
            } else {
                swap_out(&mut data.classes.data, slot)?;
            }
        }
        if shrink {
            data.imports = Memo::new();
            data.classes.shrink(ctx)?;
            data.entries.shrink(ctx)?;
            data.pending.shrink(ctx)?;
            // Retained instances can still be imported or collected after finish.
            // Their field traversal must remain possible after budget exhaustion.
            if data.entries.data.is_empty() {
                data.scratch = Buffer::empty();
            }
        }
        Ok(())
    })
}

fn prune_classes(data: &mut Data) -> Access<()> {
    let mut slot = 0;
    while let Some(class) = data.classes.data.get(slot) {
        if data
            .entries
            .data
            .iter()
            .any(|entry| entry.internal.class().same_binding(class))
        {
            slot += 1;
        } else {
            swap_out(&mut data.classes.data, slot)?;
        }
    }
    Ok(())
}

/// Removes the item at `slot` in constant time by moving the last item into
/// its place, as `Vec::swap_remove` does.
fn swap_out<T>(items: &mut Vec<T>, slot: usize) -> Access<T> {
    items.at(slot)?;
    let last = items.pop().ok_or(violation("removed item must be held"))?;
    Ok(match items.get_mut(slot) {
        Some(item) => std::mem::replace(item, last),
        None => last,
    })
}

fn reclaim(data: &mut Data, tick: &mut impl FnMut() -> Result<()>) -> Result<usize> {
    let mut depth = 0;
    data.pending.data.clear();
    data.scratch.data.clear();
    for (slot, entry) in data.entries.data.iter().enumerate() {
        tick()?;
        let rooted = entry.internal.identity.roots.load(Ordering::Relaxed) != 0;
        entry
            .internal
            .identity
            .marked
            .store(rooted, Ordering::Relaxed);
        if rooted {
            data.pending.data.push(slot);
        }
    }
    while let Some(slot) = data.pending.data.pop() {
        let entry = data.entries.at(slot)?;
        if let Some(environment) = &entry.internal.class().environment {
            tick()?;
            mark_instance(environment, &mut data.pending.data);
        }
        for (_, value) in entry.fields.iter() {
            depth = depth.max(value.depth());
            mark_references(value, &mut data.pending.data, &mut data.scratch.data, tick)?;
        }
    }
    let mut slot = 0;
    while let Some(entry) = data.entries.data.get(slot) {
        tick()?;
        if entry.internal.identity.marked.load(Ordering::Relaxed) {
            slot += 1;
        } else {
            if let Some(source) = entry.imported_from {
                tick()?;
                data.imports.remove(source)?;
            }
            let removed = swap_out(&mut data.entries.data, slot)?;
            removed
                .internal
                .identity
                .slot
                .store(usize::MAX, Ordering::Relaxed);
            if let Some(moved) = data.entries.data.get(slot) {
                moved.internal.identity.slot.store(slot, Ordering::Relaxed);
            }
        }
    }
    // Amortize the next full scan over as many new entries as survived this one.
    data.next_gc = data
        .entries
        .data
        .len()
        .saturating_mul(2)
        .max(MIN_GC_THRESHOLD);
    Ok(depth)
}

fn mark_instance(instance: &Arc<Instance>, pending: &mut Vec<usize>) {
    if !instance.identity.marked.swap(true, Ordering::Relaxed) {
        debug_assert!(pending.len() < pending.capacity());
        pending.push(instance.identity.slot.load(Ordering::Relaxed));
    }
}

/// Marks every instance reachable from one field value. Container frames use
/// the heap's pre-reserved scratch so marking allocates nothing, which keeps
/// it usable during cleanup after the budget is exhausted.
fn mark_references(
    value: &Value,
    pending: &mut Vec<usize>,
    scratch: &mut Vec<(Value, usize)>,
    tick: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    debug_assert!(scratch.is_empty());
    let result = mark_walk(value, pending, scratch, tick);
    scratch.clear();
    result
}

fn mark_walk(
    value: &Value,
    pending: &mut Vec<usize>,
    scratch: &mut Vec<(Value, usize)>,
    tick: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    if !mark_value(value, pending, tick, 0)? {
        return Ok(());
    }
    push_scratch(scratch, value.clone())?;
    loop {
        let depth = scratch.len();
        let Some((container, position)) = scratch.last_mut() else {
            return Ok(());
        };
        let child = match &container.0 {
            Kind::Array(array) => array.get(*position),
            Kind::Hash(hash) => hash.buffer.data.get(*position).map(|(_, value)| value),
            _ => {
                return Err(crate::checked::internal(
                    "object traversal container and output kinds disagree",
                ));
            }
        };
        let Some(child) = child else {
            scratch.pop();
            continue;
        };
        *position += 1;
        let next = if mark_value(child, pending, tick, depth)? {
            Some(child.clone())
        } else {
            None
        };
        if let Some(next) = next {
            push_scratch(scratch, next)?;
        }
    }
}

/// Marks one value and reports whether it is a container to descend into.
fn mark_value(
    value: &Value,
    pending: &mut Vec<usize>,
    tick: &mut impl FnMut() -> Result<()>,
    depth: usize,
) -> Result<bool> {
    tick()?;
    if depth > MAX_VALUE_DEPTH {
        return Err(Error::limit(
            ErrorKind::Recursion,
            "instance field nesting too deep",
        ));
    }
    match &value.0 {
        Kind::Function(function) => mark_instance(&function.environment, pending),
        Kind::Instance(instance) => mark_instance(instance, pending),
        Kind::Namespace(namespace) => {
            if let Some(environment) = &namespace.environment {
                tick()?;
                mark_instance(environment, pending);
            }
        }
        Kind::Array(_) | Kind::Hash(_) => return Ok(!value.summary().no_instances()),
        _ => (),
    }
    Ok(false)
}

fn push_scratch(scratch: &mut Vec<(Value, usize)>, value: Value) -> Result<()> {
    // Field writes reserve one frame per nesting level, so this never allocates.
    debug_assert!(scratch.len() < scratch.capacity());
    if scratch.len() == scratch.capacity() {
        return Err(Error::limit(
            ErrorKind::Recursion,
            "instance field nesting too deep",
        ));
    }
    scratch.push((value, 0));
    Ok(())
}

#[cfg(test)]
mod retirement_tests;

#[cfg(test)]
mod checked_tests;

#[cfg(test)]
mod environments_tests;

#[cfg(test)]
mod import_tests;

#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, namespace::Definition};

    fn class() -> Arc<Namespace> {
        Namespace::untracked(Definition::new(
            0,
            "Node".into(),
            Vec::new(),
            Vec::new(),
            Some((0, false)),
            Vec::new(),
            None,
        ))
    }

    #[test]
    #[cfg_attr(not(panic = "unwind"), ignore = "catching a panic requires unwinding")]
    fn a_poisoned_heap_import_is_terminal_even_when_the_host_ignores_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut source = CallContext::new(CallOptions::default());
        let root = new(&mut source, &class()).unwrap();
        let heap = root.heap().unwrap();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            heap.data.with(|_| panic!("poison the instance heap"));
        }));
        assert!(poisoned.is_err());
        let value = Value(Kind::Instance(root));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut engine = crate::Engine::new();
        engine.register("try_import", move |ctx, _| {
            let error = ctx.import(&value).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Internal);
            assert!(error.message.contains("instance heap lock is poisoned"));
            assert_eq!(ctx.checkpoint().unwrap_err().message, error.message);
            Ok(Value::nil())
        });
        let seen = calls.clone();
        engine.register("mark", move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(Value::nil())
        });
        let script = engine
            .compile("begin\ntry_import()\nrescue\nmark()\nensure\nmark()\nend\nmark()")
            .unwrap();
        let error = script.run(CallOptions::default()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        // Failure cleanup must not try to reclaim an inconsistent poisoned heap.
        cleanup(&mut source);
        assert_eq!(source.checkpoint().unwrap_err().kind, ErrorKind::Internal);
    }

    #[test]
    fn invalid_object_metadata_returns_an_error_or_an_absent_diagnostic_name() {
        let mut ctx = CallContext::new(CallOptions::default());
        let root = new(&mut ctx, &class()).unwrap();
        root.identity.slot.store(usize::MAX, Ordering::Relaxed);
        let error = get_slot(&mut ctx, &root, 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("out of range"));
        assert!(FieldName::Named(Value::int(1)).as_bytes().is_none());
        assert!(FieldName::Declared(class(), 0).as_bytes().is_none());
        let error = snapshot_root(&mut ctx, &root).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("missing object snapshot memo"));
    }

    #[test]
    fn foreign_writes_require_an_independent_import() {
        let mut source = CallContext::new(CallOptions::default());
        let root = new(&mut source, &class()).unwrap();
        set(&mut source, &root, "value", &Value::int(1)).unwrap();
        let mut target = CallContext::new(CallOptions::default());
        assert_eq!(
            set(&mut target, &root, "value", &Value::int(2))
                .unwrap_err()
                .kind,
            ErrorKind::Type
        );
        assert!(matches!(
            address(&mut target, &root, "missing"),
            Err(Error {
                kind: ErrorKind::Type,
                ..
            })
        ));
        assert_eq!(
            set_slot(&mut target, &root, 0, Value::int(3))
                .unwrap_err()
                .kind,
            ErrorKind::Type
        );
        assert_eq!(target.stats().retained_memory_bytes, 0);
        assert_eq!(
            field(&mut source, &root, "value")
                .unwrap()
                .unwrap()
                .as_int(),
            Some(1)
        );
        assert!(field(&mut source, &root, "missing").unwrap().is_none());
        drop(root);
        finish(&mut source).unwrap();
        assert_eq!(source.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn imports_do_not_retain_the_source_invocation() {
        let class = class();
        let mut source = CallContext::new(CallOptions::default());
        let root = new(&mut source, &class).unwrap();
        set(
            &mut source,
            &root,
            "link",
            &Value(Kind::Instance(root.clone())),
        )
        .unwrap();
        finish(&mut source).unwrap();
        let mut target = CallContext::new(CallOptions::default());
        let copied = import(&mut target, &root).unwrap();
        drop(root);
        assert_eq!(source.stats().retained_memory_bytes, 0);
        let value = field(&mut target, &copied, "link").unwrap().unwrap();
        assert!(matches!(&value.0, Kind::Instance(link) if copied.same(link)));
        drop(value);
        finish(&mut target).unwrap();
        drop(copied);
        assert_eq!(target.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn promoting_fields_does_not_leave_weak_handle_allocations() {
        let class = class();
        let mut ctx = CallContext::new(CallOptions::default());
        let a = new(&mut ctx, &class).unwrap();
        let b = new(&mut ctx, &class).unwrap();
        set(&mut ctx, &a, "link", &Value(Kind::Instance(b.clone()))).unwrap();
        drop(b);
        let baseline = ctx.stats().retained_memory_bytes;
        for _ in 0..1000 {
            let child = field(&mut ctx, &a, "link").unwrap().unwrap();
            drop(child);
            assert_eq!(ctx.stats().retained_memory_bytes, baseline);
        }
        drop(a);
        finish(&mut ctx).unwrap();
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn failure_cleanup_reclaims_unrelated_graphs_and_keeps_exhaustion_latched() {
        let class = class();
        let mut ctx = CallContext::new(CallOptions::default());
        let kept = new(&mut ctx, &class).unwrap();
        let mut roots = Buffer::with_capacity(&mut ctx, 2048).unwrap();
        let bytes = vec![b'x'; 4096];
        for _ in 0..2048 {
            let node = new(&mut ctx, &class).unwrap();
            let bytes = ctx.bytes(&bytes).unwrap();
            set(&mut ctx, &node, "payload", &bytes).unwrap();
            roots.data.push(node);
        }
        assert!(ctx.stats().retained_memory_bytes > 8 << 20);
        ctx.options.limits.steps = Some(ctx.stats().steps);
        assert_eq!(ctx.charge(1).unwrap_err().kind, ErrorKind::Steps);
        drop(roots);
        cleanup(&mut ctx);
        assert!(
            ctx.stats().retained_memory_bytes < 8192,
            "{:?}",
            ctx.stats()
        );
        assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
        drop(kept);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
