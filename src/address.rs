use crate::checked::{Access, Checked};
use crate::{
    CallContext, Error, ErrorKind, Result, Value, budget::Buffer, numeric::to_i64, ops, value::Kind,
};

struct Hop {
    container: Value,
    key: Value,
}

/// For a single unit of copy work, keep the exact-sized copy. Reusing
/// small buffers can leave more capacity than the update itself needs.
fn large_receiver(value: &Value) -> bool {
    let bytes = match &value.0 {
        Kind::Bytes(bytes) => bytes.data().len(),
        Kind::Array(array) => std::mem::size_of_val(array.buffer.data.as_slice()),
        Kind::Hash(hash) => std::mem::size_of_val(hash.buffer.data.as_slice()),
        _ => return false,
    };
    bytes > crate::budget::BYTES_PER_STEP
}

impl Hop {
    /// The next hop or the receiver already holds the selected value. Release
    /// the parent's reference only if the parent is private to this write.
    /// Its cached depth still describes the original child until write-back.
    fn detach(&mut self, ctx: &mut CallContext) -> Result<bool> {
        use std::sync::Arc;
        let child = match &mut self.container.0 {
            Kind::Array(array) => {
                let Some(array) = Arc::get_mut(array) else {
                    return Ok(false);
                };
                let Some(index) =
                    ops::normalized(ops::index_selector(&self.key)?, array.buffer.data.len())
                else {
                    return Ok(false);
                };
                array.buffer.at_mut(index)?
            }
            Kind::Hash(hash) if !hash.tag.protected() => {
                let Some(hash) = Arc::get_mut(hash) else {
                    return Ok(false);
                };
                let key = self.key.hash_key_storage(None::<&str>)?;
                let Some(index) = hash.find_key_bytes(ctx, key)? else {
                    return Ok(false);
                };
                &mut hash.buffer.at_mut(index)?.1
            }
            _ => return Ok(false),
        };
        ctx.charge(1)?;
        *child = Value::nil();
        Ok(true)
    }

    /// The error for a write through the element this hop found missing.
    fn missing(&self, ctx: &mut CallContext) -> Result<Error> {
        const WHAT: &str = "cannot write through a missing element";
        let Kind::Array(array) = &self.container.0 else {
            return crate::collections::missing_key(ctx, &format!("{WHAT}: hash"), &self.key);
        };
        let index = crate::sequence::integer(&self.key)?;
        let length = array.buffer.data.len();
        Ok(Error::new(
            ErrorKind::Argument,
            format!(
                "{WHAT}: array index {index} outside of array bounds: {}...{length}",
                -(length as i128)
            ),
        ))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Root {
    Local(usize),
    Global(usize),
    Binding(usize),
    Field(usize, usize),
    Object(std::sync::Arc<crate::objects::Instance>, usize),
    Environment(std::sync::Arc<crate::objects::Instance>, usize),
}

impl From<usize> for Root {
    fn from(slot: usize) -> Self {
        Self::Local(slot)
    }
}

/// Whether an active `begin ... rescue` or `ensure` handler can observe a
/// failed mutation, and which local slots belong to guarded frames.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Recover {
    /// No active handler can observe a failed mutation.
    None,
    /// An active handler exists; non-local roots and local slots below
    /// `locals_before` may still be observed on unwind.
    Active { locals_before: usize },
}

impl Recover {
    /// Reports whether `root` could be observed if the mutation unwinds into an
    /// active handler.
    pub(crate) fn guards(self, root: &Root) -> bool {
        match self {
            Self::None => false,
            Self::Active { locals_before } => match root {
                Root::Local(slot) => *slot < locals_before,
                Root::Global(_)
                | Root::Binding(_)
                | Root::Field(..)
                | Root::Object(..)
                | Root::Environment(..) => true,
            },
        }
    }
}

pub(crate) struct Bindings<'a> {
    pub guard: Option<crate::types::Prepared<'a>>,
    pub recover: Recover,
    pub locals: &'a mut [Option<Value>],
    pub globals: &'a mut [Option<Value>],
    pub bindings: &'a mut [(Value, Value)],
    pub namespaces: &'a mut [crate::namespace::State],
}

impl Bindings<'_> {
    fn set(&mut self, ctx: &mut CallContext, root: &Root, value: Option<Value>) -> Result<()> {
        match root {
            Root::Local(slot) => *self.locals.at_mut(*slot)? = value,
            Root::Global(slot) => *self.globals.at_mut(*slot)? = value,
            Root::Binding(slot) => self.bindings.at_mut(*slot)?.1 = value.unwrap_or_default(),
            Root::Field(module, field) => {
                self.namespaces
                    .at_mut(*module)?
                    .fields
                    .buffer
                    .at_mut(*field)?
                    .1 = value.unwrap_or_default()
            }
            Root::Object(instance, field) | Root::Environment(instance, field) => {
                crate::objects::set_slot(ctx, instance, *field, value.unwrap_or_default())?
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(crate) enum Target {
    #[default]
    None,
    Capability(crate::capability::SelectedMethod),
    Exported(std::sync::Arc<crate::exports::Function>),
}

pub(crate) struct Address {
    root: Option<Root>,
    pub value: Value,
    pub target: Target,
    path_base: u32,
    path_len: u32,
    selector_base: u32,
    protected: crate::hash::Tag,
    pub member_target: bool,
    /// Whether an index on the way here found its element missing, so that
    /// the value is nil and a write cannot reach its place. The address is
    /// then unrooted, and its path holds only that index.
    missing: bool,
    /// Whether the checker proves every value stored through this address,
    /// so an instance variable it reaches needs no type guard.
    pub proven: bool,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Address>() == 80);

impl Address {
    pub fn has_binding(&self) -> bool {
        self.root.is_some()
    }

    pub fn object_binding(&self) -> Option<(&std::sync::Arc<crate::objects::Instance>, usize)> {
        match self.root.as_ref() {
            Some(Root::Object(instance, field)) => Some((instance, *field)),
            _ => None,
        }
    }

    pub fn new(root: Option<usize>, value: Value) -> Self {
        Self {
            root: root.map(Root::Local),
            value,
            target: Target::None,
            path_base: 0,
            path_len: 0,
            selector_base: 0,
            protected: crate::hash::Tag::None,
            member_target: false,
            missing: false,
            proven: false,
        }
    }

    pub fn global(slot: usize, value: Value) -> Self {
        let mut address = Self::new(None, value);
        address.root = Some(Root::Global(slot));
        address
    }

    pub fn binding(slot: usize, value: Value) -> Self {
        let mut address = Self::new(None, value);
        address.root = Some(Root::Binding(slot));
        address
    }

    pub fn field(module: usize, field: usize, value: Value) -> Self {
        let mut address = Self::new(None, value);
        address.root = Some(Root::Field(module, field));
        address
    }

    pub fn object(
        instance: std::sync::Arc<crate::objects::Instance>,
        field: usize,
        value: Value,
    ) -> Self {
        let mut address = Self::new(None, value);
        address.root = Some(Root::Object(instance, field));
        address
    }

    pub fn in_environment(mut self) -> Access<Self> {
        let Some(Root::Object(instance, field)) = self.root.take() else {
            return Err(crate::checked::violation(
                "environment address requires an object root",
            ));
        };
        self.root = Some(Root::Environment(instance, field));
        Ok(self)
    }

    /// Whether [`Addresses::check_top_present`] would fail for this address.
    pub fn is_missing(&self) -> bool {
        self.missing && self.path_len != 0
    }

    /// Rejects a write whose path passes through a protected record. The
    /// reference reports such a write-back as an assignment.
    pub fn check_writable(&self) -> Result<()> {
        if self.protected.protected() {
            Err(self.protected.mutation_error("assignment"))
        } else {
            Ok(())
        }
    }
}

/// Restores the shared hop stack to a popped address's base on every exit path.
struct HopGuard<'a> {
    hops: &'a mut Vec<Hop>,
    base: usize,
}

impl Drop for HopGuard<'_> {
    fn drop(&mut self) {
        self.hops.truncate(self.base);
    }
}

/// The VM's pending write addresses together with their shared hop and selector
/// stacks. Each address owns `hops[path_base..path_base + path_len]`; the top
/// address owns `selectors[selector_base..]`.
pub(crate) struct Addresses {
    items: Buffer<Address>,
    hops: Buffer<Hop>,
    selectors: Buffer<Value>,
}

impl Addresses {
    pub fn empty() -> Self {
        Self {
            items: Buffer::empty(),
            hops: Buffer::empty(),
            selectors: Buffer::empty(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.items.data.len()
    }

    #[cfg(test)]
    pub(crate) fn stack_lengths(&self) -> (usize, usize, usize) {
        (
            self.items.data.len(),
            self.hops.data.len(),
            self.selectors.data.len(),
        )
    }

    #[inline]
    pub fn last(&self) -> Option<&Address> {
        self.items.data.last()
    }

    #[inline]
    pub fn top(&self) -> Access<&Address> {
        self.items.top()
    }

    #[inline]
    pub fn top_mut(&mut self) -> Access<&mut Address> {
        self.items.top_mut()
    }

    #[inline]
    pub fn top_selectors(&self) -> Access<&[Value]> {
        let base = self.items.top()?.selector_base as usize;
        self.selectors.tail(base)
    }

    #[inline(never)]
    pub fn push(&mut self, ctx: &mut CallContext, mut address: Address) -> Result<()> {
        address.path_base = crate::bytecode::narrow(self.hops.data.len())?;
        address.path_len = 0;
        address.selector_base = crate::bytecode::narrow(self.selectors.data.len())?;
        if self.items.data.len() < self.items.data.capacity() {
            self.items.data.push(address);
            return Ok(());
        }
        self.items.push(ctx, address)
    }

    #[inline]
    pub fn discard(&mut self) -> Access<()> {
        let address = self.items.pop()?;
        self.hops.data.truncate(address.path_base as usize);
        self.selectors.data.truncate(address.selector_base as usize);
        Ok(())
    }

    #[inline]
    pub fn pop_value(&mut self) -> Access<Value> {
        let address = self.items.pop()?;
        self.hops.data.truncate(address.path_base as usize);
        self.selectors.data.truncate(address.selector_base as usize);
        Ok(address.value)
    }

    pub fn pop_member_target(&mut self) -> Access<(Value, Value)> {
        let address = self.items.pop()?;
        let base = address.selector_base as usize;
        let result = self.selectors.at_mut(base).map(std::mem::take);
        self.hops.data.truncate(address.path_base as usize);
        self.selectors.data.truncate(base);
        Ok((address.value, result?))
    }

    pub fn replace_top(&mut self, mut address: Address) -> Access<()> {
        let top = self.items.top_mut()?;
        let path_base = top.path_base;
        let selector_base = top.selector_base;
        self.hops.data.truncate(path_base as usize);
        self.selectors.data.truncate(selector_base as usize);
        address.path_base = path_base;
        address.path_len = 0;
        address.selector_base = selector_base;
        *top = address;
        Ok(())
    }

    #[inline(always)]
    pub fn truncate(&mut self, len: usize) {
        if self.items.data.len() > len {
            self.truncate_slow(len);
        }
    }

    #[cold]
    #[inline(never)]
    fn truncate_slow(&mut self, len: usize) {
        if let Some(first) = self.items.data.get(len) {
            let path_base = first.path_base as usize;
            let selector_base = first.selector_base as usize;
            self.hops.data.truncate(path_base);
            self.selectors.data.truncate(selector_base);
            self.items.data.truncate(len);
        }
    }

    /// Fails when an index on the way to the top address found its element
    /// missing, which a write through the address cannot create.
    #[inline]
    pub fn check_top_present(&self, ctx: &mut CallContext) -> Result<()> {
        let top = self.items.top()?;
        if top.is_missing() {
            let last = top.path_base as usize + top.path_len as usize - 1;
            return Err(self.hops.at(last)?.missing(ctx)?);
        }
        Ok(())
    }

    pub fn index_top(&mut self, ctx: &mut CallContext, args: &[Value]) -> Result<()> {
        self.check_top_present(ctx)?;
        let top = self.items.top_mut()?;
        let single_arg = match args {
            [key] => Some(key),
            _ => None,
        };
        let value = if let Some(key) = single_arg {
            ops::index(ctx, &top.value, key)?
        } else {
            ops::index_many(ctx, &top.value, args)?
        };
        if let Kind::Hash(hash) = &top.value.0
            && hash.tag.protected()
        {
            top.protected = hash.tag;
        }
        let single = single_arg.is_some_and(|key| !matches!(key.0, Kind::Range(_)));
        let nil = matches!(value.0, Kind::Nil);
        // A non-nil read from an ordinary container already proved presence.
        // A match object can synthesize a capture that is not a stored field.
        let stored = if single
            && !nil
            && (matches!(top.value.0, Kind::Array(_))
                || matches!(&top.value.0, Kind::Hash(hash) if !hash.object))
        {
            true
        } else if let Some(key) = single_arg.filter(|_| top.root.is_some() || (nil && single)) {
            stored_child(ctx, &top.value, key)?.is_some()
        } else {
            false
        };
        let path_base = top.path_base as usize;
        if let Some(key) = single_arg.filter(|_| top.root.is_some() && stored) {
            let key = captured_key(&top.value, key)?;
            // Drop any dead nil hops left behind by an earlier refresh invalidation.
            self.hops.data.truncate(path_base + top.path_len as usize);
            let hop = Hop {
                container: top.value.clone(),
                key,
            };
            self.hops.push(ctx, hop)?;
            top.path_len = crate::bytecode::narrow(self.hops.data.len() - path_base)?;
        } else {
            top.root = None;
            self.hops.data.truncate(path_base);
            top.path_len = 0;
        }
        let missing =
            nil && single && !stored && matches!(top.value.0, Kind::Array(_) | Kind::Hash(_));
        if let Some(key) = single_arg.filter(|_| missing) {
            let container = std::mem::take(&mut top.value);
            self.hops.push(
                ctx,
                Hop {
                    container,
                    key: key.clone(),
                },
            )?;
            top.path_len = crate::bytecode::narrow(self.hops.data.len() - path_base)?;
            top.missing = true;
        }
        top.value = value;
        Ok(())
    }

    #[inline]
    fn ensure_selectors(&mut self, ctx: &mut CallContext, additional: usize) -> Result<()> {
        let needed = self
            .selectors
            .data
            .len()
            .checked_add(additional)
            .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?;
        if needed <= self.selectors.data.capacity() {
            return Ok(());
        }
        self.grow_selectors(ctx, needed)
    }

    #[cold]
    #[inline(never)]
    fn grow_selectors(&mut self, ctx: &mut CallContext, needed: usize) -> Result<()> {
        let cap = self.selectors.data.capacity();
        let next = if cap == 0 {
            needed
        } else {
            cap.checked_mul(2)
                .ok_or_else(|| Error::new(ErrorKind::Memory, "allocation size overflow"))?
                .max(needed)
        };
        self.selectors.ensure(ctx, next)
    }

    pub fn push_selector_top(&mut self, ctx: &mut CallContext, key: Value) -> Result<()> {
        self.ensure_selectors(ctx, 1)?;
        self.selectors.data.push(key);
        Ok(())
    }

    pub fn take_selectors_top(
        &mut self,
        ctx: &mut CallContext,
        stack: &mut Buffer<Value>,
        count: usize,
    ) -> Result<()> {
        if count == 1 {
            self.ensure_selectors(ctx, 1)?;
            ctx.charge(1)?;
            let key = stack.pop()?;
            self.selectors.data.push(key);
            return Ok(());
        }
        self.ensure_selectors(ctx, count)?;
        let base = stack.data.len() - count;
        for value in stack.data.drain(base..) {
            ctx.charge(1)?;
            self.selectors.data.push(value);
        }
        Ok(())
    }

    pub fn read_target_top(&mut self, ctx: &mut CallContext) -> Result<Value> {
        let top = self.items.top()?;
        let base = top.selector_base as usize;
        let end = self.selectors.data.len();
        let selectors = self.selectors.span_mut(base, end)?;
        if let [key] = selectors {
            let value = ops::index(ctx, &top.value, key)?;
            if let Some(captured) = captured_array_key(&top.value, key)? {
                *key = captured;
            }
            Ok(value)
        } else {
            ops::index_many(ctx, &top.value, selectors)
        }
    }

    pub fn assign_top(
        &mut self,
        ctx: &mut CallContext,
        bindings: Bindings<'_>,
        value: Value,
    ) -> Result<Value> {
        let address = self.items.pop()?;
        let single_key = self.pop_single_key(&address);
        let detach = large_receiver(&address.value);
        self.apply_popped_with(address, ctx, bindings, detach, |ctx, receiver| {
            write_single_index(ctx, receiver, single_key, value)
        })
    }

    /// Evaluates compound `target += right` in place when the addressed parent
    /// container and leaf buffer are uniquely owned, falling back to `+` and
    /// copy-on-write index assignment otherwise.
    pub fn add_top(
        &mut self,
        ctx: &mut CallContext,
        bindings: Bindings<'_>,
        left: Value,
        right: Value,
    ) -> Result<Value> {
        let address = self.items.pop()?;
        let detach = large_receiver(&address.value) || large_receiver(&left);
        let single_key = self.pop_single_key(&address);
        self.apply_popped_with(address, ctx, bindings, detach, |ctx, mut receiver| {
            let mut left = left;
            if let Some(ref key) = single_key {
                match &mut receiver.0 {
                    Kind::Hash(hash) if !hash.tag.protected() => {
                        if let Some(writable) = std::sync::Arc::get_mut(hash) {
                            match writable.try_add_value(ctx, key, left, &right)? {
                                Ok(updated) => return Ok((receiver, updated)),
                                Err(rejected) => left = rejected,
                            }
                        }
                    }
                    Kind::Array(_) => {
                        if !matches!(key.0, Kind::Range(_))
                            && let Ok(raw) = ops::index_selector(key)
                        {
                            match receiver.try_add_array_index(ctx, raw, left, &right)? {
                                Ok(updated) => return Ok((receiver, updated)),
                                Err(rejected) => left = rejected,
                            }
                        }
                    }
                    _ => {}
                }
            }
            let value = ops::binary(ctx, "+", left, right)?;
            write_single_index(ctx, receiver, single_key, value)
        })
    }

    fn pop_single_key(&mut self, address: &Address) -> Option<Value> {
        let selector_base = address.selector_base as usize;
        let single_key = if self.selectors.data.len() == selector_base + 1 {
            self.selectors.data.pop()
        } else {
            None
        };
        self.selectors.data.truncate(selector_base);
        single_key
    }

    pub fn apply_top(
        &mut self,
        ctx: &mut CallContext,
        bindings: Bindings<'_>,
        action: impl FnOnce(&mut CallContext, Value) -> Result<(Value, Value)>,
    ) -> Result<Value> {
        let address = self.items.pop()?;
        self.selectors.data.truncate(address.selector_base as usize);
        let detach = large_receiver(&address.value);
        self.apply_popped_with(address, ctx, bindings, detach, action)
    }

    fn apply_popped_with(
        &mut self,
        address: Address,
        ctx: &mut CallContext,
        mut bindings: Bindings<'_>,
        detach: bool,
        action: impl FnOnce(&mut CallContext, Value) -> Result<(Value, Value)>,
    ) -> Result<Value> {
        let path_base = address.path_base as usize;
        let path_len = address.path_len as usize;
        let hops = HopGuard {
            hops: &mut self.hops.data,
            base: path_base,
        };
        hops.hops.truncate(path_base + path_len);
        address.check_writable()?;
        let Address {
            root,
            value,
            target: _,
            path_base: _,
            path_len: _,
            selector_base: _,
            protected: _,
            member_target: _,
            missing: _,
            proven: _,
        } = address;
        let Some(root) = root else {
            return action(ctx, value).map(|(_, result)| result);
        };
        // A handler or type guard can observe a rejected update. Keep the binding
        // intact until publication; otherwise transfer ownership for in-place writes.
        let can_move = bindings.guard.is_none() && !bindings.recover.guards(&root);
        if can_move {
            if let Root::Local(slot) = root
                && path_len == 0
                && self.items.data.is_empty()
            {
                let binding = bindings.locals.at_mut(slot)?;
                *binding = None;
                let (updated, result) = action(ctx, value)?;
                *binding = Some(updated);
                return Ok(result);
            }
            bindings.set(ctx, &root, None)?;
        }
        let pending = &mut self.items.data;
        let forward = pending.iter().any(|a| a.root.as_ref() == Some(&root));
        let mut changes = Buffer::empty();
        if forward {
            changes.ensure(ctx, path_len + 1)?;
        }
        // Release parents from the root down. A shared ancestor keeps the
        // rest of the path live, even if only one binding points at the root.
        let mut detached_end = path_base;
        if path_len != 0 && can_move && !forward && detach {
            for hop in hops.hops.span_mut(path_base, path_base + path_len)? {
                if !hop.detach(ctx)? {
                    break;
                }
                detached_end += 1;
            }
        }
        let mut child_depth = value.depth();
        let old = forward.then(|| value.clone());
        let (mut updated, result) = action(ctx, value)?;
        if let Some(old) = old {
            changes.data.push((old, updated.clone()));
        }
        while hops.hops.len() > path_base {
            let hop = hops
                .hops
                .pop()
                .ok_or(crate::checked::violation("address hop must be present"))?;
            ctx.charge(1)?;
            let old = forward.then(|| hop.container.clone());
            let parent_depth = hop.container.depth();
            let detached = (hops.hops.len() < detached_end).then_some(child_depth);
            updated = ops::write_index(ctx, hop.container, hop.key, updated, detached)?;
            child_depth = parent_depth;
            if let Some(old) = old {
                changes.data.push((old, updated.clone()));
            }
        }
        if let Some(guard) = &bindings.guard {
            let name = match &root {
                Root::Object(instance, field) => {
                    Some(crate::objects::field_name(instance, *field)?)
                }
                _ => None,
            };
            let context = match &name {
                Some(name) => crate::types::Context::Ivar(name.as_bytes().ok_or(
                    crate::checked::violation("instance field name must be bytes"),
                )?),
                None => crate::types::Context::Value,
            };
            updated = guard.normalize_with(ctx, updated, context)?;
        }
        if !pending.is_empty() {
            refresh_slice(
                ctx,
                root.clone(),
                &updated,
                pending,
                hops.hops,
                &changes.data,
            )?;
        }
        bindings.set(ctx, &root, Some(updated))?;
        Ok(result)
    }

    #[inline(always)]
    pub fn refresh(
        &mut self,
        ctx: &mut CallContext,
        root: impl Into<Root>,
        updated: &Value,
        changes: &[(Value, Value)],
    ) -> Result<()> {
        if !self.items.data.is_empty() {
            self.refresh_slow(ctx, root.into(), updated, changes)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn refresh_slow(
        &mut self,
        ctx: &mut CallContext,
        root: Root,
        updated: &Value,
        changes: &[(Value, Value)],
    ) -> Result<()> {
        refresh_slice(
            ctx,
            root,
            updated,
            &mut self.items.data,
            &mut self.hops.data,
            changes,
        )
    }
}

// A selected array element keeps its position while arguments or blocks grow its parent.
fn captured_array_key(value: &Value, key: &Value) -> Result<Option<Value>> {
    if let Kind::Array(array) = &value.0
        && !matches!(key.0, Kind::Range(_))
    {
        let length = array.buffer.data.len();
        if let Some(index) =
            ops::normalized(crate::sequence::integer(key)?, length).filter(|&index| index < length)
        {
            return Ok(Some(Value::int(to_i64(index))));
        }
    }
    Ok(None)
}

fn captured_key(value: &Value, key: &Value) -> Result<Value> {
    Ok(match captured_array_key(value, key)? {
        Some(captured) => captured,
        None => key.clone(),
    })
}

fn stored_child(ctx: &mut CallContext, value: &Value, key: &Value) -> Result<Option<Value>> {
    match &value.0 {
        Kind::Array(h) if !matches!(key.0, Kind::Range(_)) => Ok(ops::normalized(
            crate::sequence::integer(key)?,
            h.buffer.data.len(),
        )
        .and_then(|i| h.buffer.data.get(i))
        .cloned()),
        Kind::Hash(h) => Ok(h
            .find_key_bytes(ctx, key.hash_key_storage(None::<&str>)?)?
            .map(|i| h.buffer.at(i).map(|pair| pair.1.clone()))
            .transpose()?),
        _ => Ok(None),
    }
}

pub(crate) fn same_storage(a: &Value, b: &Value) -> bool {
    use std::sync::Arc;
    match (&a.0, &b.0) {
        (Kind::Array(a), Kind::Array(b)) => Arc::ptr_eq(a, b),
        (Kind::Hash(a), Kind::Hash(b)) => Arc::ptr_eq(a, b),
        (Kind::Bytes(a), Kind::Bytes(b)) | (Kind::Symbol(a), Kind::Symbol(b)) => a.same_storage(b),
        (Kind::Range(a), Kind::Range(b)) => Arc::ptr_eq(a, b),
        (Kind::Big(a), Kind::Big(b)) => Arc::ptr_eq(a, b),
        (Kind::Nil, Kind::Nil) => true,
        (Kind::Bool(a), Kind::Bool(b)) => a == b,
        (Kind::Int(a), Kind::Int(b)) => a == b,
        (Kind::Float(a), Kind::Float(b)) => a.to_bits() == b.to_bits(),
        _ => false,
    }
}

fn write_single_index(
    ctx: &mut CallContext,
    receiver: Value,
    single_key: Option<Value>,
    value: Value,
) -> Result<(Value, Value)> {
    let Some(key) = single_key else {
        return Err(match &receiver.0 {
            Kind::Array(_) => Error::new(
                ErrorKind::Argument,
                "array index assignment expects a single index",
            ),
            Kind::Hash(_) => Error::new(
                ErrorKind::Argument,
                format!(
                    "{} index assignment expects a single key",
                    receiver.type_name()
                ),
            ),
            _ => ops::cannot_index(&receiver),
        });
    };
    if let Kind::Hash(hash) = &receiver.0
        && hash.tag.protected()
    {
        return Err(hash.tag.mutation_error("index assignment"));
    }
    let receiver = ops::set_index(ctx, receiver, key, value.clone())?;
    Ok((receiver, value))
}

#[inline(never)]
fn refresh_slice(
    ctx: &mut CallContext,
    root: Root,
    updated: &Value,
    pending: &mut [Address],
    hops: &mut [Hop],
    changes: &[(Value, Value)],
) -> Result<()> {
    for address in pending {
        ctx.charge(1)?;
        if address.root.as_ref() != Some(&root) {
            continue;
        }
        let unchanged = |ctx: &mut CallContext, old: &Value, new: &Value| -> Result<bool> {
            if same_storage(old, new) {
                return Ok(true);
            }
            for (from, to) in changes {
                ctx.charge(1)?;
                if same_storage(from, old) && same_storage(to, new) {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let mut current = updated.clone();
        let mut valid = true;
        let start = address.path_base as usize;
        let end = start + address.path_len as usize;
        for hop in hops.span_mut(start, end)? {
            ctx.charge(1)?;
            if !unchanged(ctx, &hop.container, &current)? {
                valid = false;
                break;
            }
            let Some(child) = stored_child(ctx, &current, &hop.key)? else {
                valid = false;
                break;
            };
            hop.container = current;
            current = child;
        }
        if valid && unchanged(ctx, &address.value, &current)? {
            address.value = current;
        } else {
            address.root = None;
            for hop in hops.span_mut(start, end)? {
                hop.container = Value::nil();
                hop.key = Value::nil();
            }
            address.path_len = 0;
        }
    }
    Ok(())
}
