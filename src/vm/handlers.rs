use super::*;
use crate::{ErrorClass, budget::Charge};
use std::{mem::size_of, num::NonZeroU32, sync::Arc};

pub(super) enum Event {
    Host,
    Control(Control),
    Error(Arc<SavedError>),
}

impl Control {
    pub fn exits(&self, storage: &Storage, floor: usize) -> bool {
        match self {
            Self::Return { target, .. }
            | Self::Break { target, .. }
            | Self::Next { target, .. } => *target < floor,
            Self::Invalid { frame, .. } => *frame < floor,
            Self::Retry { handler } => storage
                .handlers
                .data
                .get(*handler)
                .is_some_and(|h| h.frame < floor),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Jump {
    Break,
    Next,
    Return,
}

impl Jump {
    fn error(self) -> Error {
        Error::local_jump(match self {
            Self::Break => "break cannot cross call boundary",
            Self::Next => "next cannot cross call boundary",
            Self::Return => "unexpected return",
        })
    }
}

pub(super) enum Control {
    Invalid {
        frame: usize,
        jump: Jump,
        _value: Option<Value>,
    },
    Return {
        target: usize,
        value: Value,
        normalize: bool,
    },
    Break {
        target: usize,
        loop_index: usize,
        value: Option<Value>,
    },
    Next {
        target: usize,
        loop_index: usize,
    },
    Retry {
        handler: usize,
    },
}

pub(super) struct SavedError {
    pub error: Error,
    _charge: Option<Charge>,
}

impl SavedError {
    pub fn new(
        program: &Program,
        ctx: &mut CallContext,
        frames: &[Frame],
        entry: usize,
        mut error: Error,
    ) -> Result<Arc<Self>> {
        // The saved error assumes ownership of these allocations below.
        error.retained_charge = None;
        ctx.work_bytes(error.message_bytes().len())?;
        let mut charge =
            ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>() + error.allocation_bytes())?;
        if let Some(diagnostic) = &error.diagnostic {
            Charge::merge(
                &mut charge,
                ctx.reserve(
                    size_of::<crate::Diagnostic>()
                        + 2 * size_of::<usize>()
                        + diagnostic.code_frame.capacity()
                        + diagnostic.frames.capacity() * size_of::<crate::StackFrame>(),
                )?,
            );
            charge_filename(ctx, &mut charge, diagnostic.filename.as_ref(), [])?;
            for (index, frame) in diagnostic.frames.iter().enumerate() {
                ctx.charge(index as u64 + 1)?;
                if !diagnostic
                    .frames
                    .span(0, index)?
                    .iter()
                    .any(|prior| Arc::ptr_eq(&prior.function, &frame.function))
                {
                    ctx.work_bytes(frame.function.len())?;
                    Charge::merge(
                        &mut charge,
                        ctx.reserve(frame.function.len() + 2 * size_of::<usize>())?,
                    );
                }
                charge_filename(
                    ctx,
                    &mut charge,
                    frame.filename.as_ref(),
                    std::iter::once(diagnostic.filename.as_ref()).chain(
                        diagnostic
                            .frames
                            .span(0, index)?
                            .iter()
                            .map(|prior| prior.filename.as_ref()),
                    ),
                )?;
            }
        } else {
            ctx.charge(frames.len() as u64)?;
            let (program, frames, offset) = diagnostic_site(program, frames, entry);
            charge_filename(ctx, &mut charge, program.source.filename.as_ref(), [])?;
            let position = program.source.position_metered(ctx, offset)?;
            let (code_frame, snippet_charge) =
                program.source.frame_metered(ctx, offset, position)?;
            Charge::merge(&mut charge, snippet_charge);
            let mut trace: Buffer<crate::StackFrame> =
                Buffer::with_capacity(ctx, trace_entries(program, frames, offset).count())?;
            for (name, source, at) in trace_entries(program, frames, offset) {
                ctx.charge(trace.data.len() as u64 + 1)?;
                let seen = name.is_some_and(|name| {
                    trace
                        .data
                        .iter()
                        .any(|prior| Arc::ptr_eq(&prior.function, name))
                });
                if !seen {
                    let name = name.map_or("<script>", |name| &**name);
                    ctx.work_bytes(name.len())?;
                    Charge::merge(
                        &mut charge,
                        ctx.reserve(name.len() + 2 * size_of::<usize>())?,
                    );
                }
                charge_filename(
                    ctx,
                    &mut charge,
                    source.filename.as_ref(),
                    std::iter::once(program.source.filename.as_ref())
                        .chain(trace.data.iter().map(|prior| prior.filename.as_ref())),
                )?;
                trace.data.push(crate::StackFrame {
                    function: name.cloned().unwrap_or_else(|| "<script>".into()),
                    filename: source.filename.clone(),
                    position: source.position_metered(ctx, at)?,
                });
            }
            let (trace, trace_charge) = trace.into_parts();
            Charge::merge(&mut charge, trace_charge);
            Charge::merge(
                &mut charge,
                ctx.reserve(size_of::<crate::Diagnostic>() + 2 * size_of::<usize>())?,
            );
            error.offset = Some(offset as usize);
            error.diagnostic = Some(Arc::new(crate::Diagnostic {
                filename: program.source.filename.clone(),
                position,
                code_frame,
                frames: trace,
            }));
        }
        Ok(Arc::new(Self {
            error,
            _charge: charge,
        }))
    }

    pub fn into_error(self: Arc<Self>, ctx: &mut CallContext) -> Result<Error> {
        let header = size_of::<Self>() - size_of::<Charge>();
        match Arc::try_unwrap(self) {
            Ok(mut saved) => {
                if let Some(charge) = &mut saved._charge {
                    charge.release(header);
                }
                saved.error.retained_charge = saved._charge.map(Arc::new);
                Ok(saved.error)
            }
            Err(saved) => {
                ctx.work_bytes(saved.error.message.len())?;
                let charge = saved
                    ._charge
                    .as_ref()
                    .map(|charge| {
                        let bytes = if charge.is_tracked() {
                            charge.bytes() - header
                        } else {
                            0
                        };
                        ctx.reserve(bytes)
                    })
                    .transpose()?
                    .flatten();
                let mut error = saved.error.clone();
                error.retained_charge = charge.map(Arc::new);
                Ok(error)
            }
        }
    }

    fn value(&self, ctx: &mut CallContext) -> Result<Value> {
        let mut hash = Hash::empty();
        let class = ctx.bytes(
            self.error
                .class()
                .unwrap_or(ErrorClass::Runtime)
                .name()
                .as_bytes(),
        )?;
        let message = ctx.bytes(self.error.message_bytes())?;
        let code = ctx.bytes(
            self.error
                .diagnostic
                .as_ref()
                .map_or("", |d| d.code_frame.as_str())
                .as_bytes(),
        )?;
        let mut trace = Buffer::empty();
        if let Some(diagnostic) = &self.error.diagnostic {
            for frame in &diagnostic.frames {
                ctx.work_bytes(frame.filename.as_ref().map_or(0, |name| name.len()))?;
                let (text, _charge) = crate::source::formatted(
                    ctx,
                    format_args!(
                        "{}:in `{}`",
                        crate::source::Location {
                            filename: frame.filename.as_deref(),
                            position: frame.position,
                        },
                        frame.function
                    ),
                )?;
                let value = ctx.bytes(text.as_bytes())?;
                trace.push(ctx, value)?;
            }
        }
        let trace = Value::from_array(ctx, trace)?;
        // Fields are stored in sorted order, as Go exposes them to iteration.
        for (key, value) in [
            ("backtrace", trace),
            ("class", class.clone()),
            ("code_frame", code),
            ("message", message.clone()),
            ("to_s", message),
            ("type", class),
        ] {
            let key = ctx.bytes(key.as_bytes())?;
            hash.insert(ctx, key, value)?;
        }
        hash.set_object(true);
        hash.tag = crate::hash::Tag::Error;
        Ok(Value(Kind::Hash(hash.into_arc(ctx)?)))
    }
}

fn charge_filename<'a>(
    ctx: &mut CallContext,
    charge: &mut Option<Charge>,
    filename: Option<&Arc<[u8]>>,
    prior: impl IntoIterator<Item = Option<&'a Arc<[u8]>>>,
) -> Result<()> {
    let Some(filename) = filename else {
        return Ok(());
    };
    for previous in prior {
        ctx.charge(1)?;
        if previous.is_some_and(|previous| Arc::ptr_eq(previous, filename)) {
            return Ok(());
        }
    }
    ctx.work_bytes(filename.len())?;
    Charge::merge(
        charge,
        ctx.reserve(filename.len() + 2 * size_of::<usize>())?,
    );
    Ok(())
}

#[derive(Clone, Copy)]
struct Snapshot {
    stack: usize,
    addresses: usize,
    bypasses: usize,
    texts: usize,
    arguments: usize,
    loops: usize,
    iterations: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Body,
    Rescue,
    Else,
    Ensure,
}

pub(super) enum Pending {
    Value(Value),
    Control(Control),
    Error(Arc<SavedError>),
}

pub(super) struct Handler {
    frame: usize,
    spec: usize,
    /// Innermost error-observing handler's `frame + 1` across `0..=self_index`.
    observer: Option<NonZeroU32>,
    has_rescue: bool,
    has_ensure: bool,
    snapshot: Snapshot,
    phase: Phase,
    binding: Option<usize>,
    error: Option<Arc<SavedError>>,
    pending: Option<Pending>,
}

impl Handler {
    fn observes_error(&self) -> bool {
        match self.phase {
            Phase::Body => self.has_rescue || self.has_ensure,
            Phase::Rescue | Phase::Else => self.has_ensure,
            Phase::Ensure => false,
        }
    }
}

fn observer_tag(frame: usize) -> Access<NonZeroU32> {
    let child = frame
        .checked_add(1)
        .ok_or(violation("handler frame index overflowed"))?;
    NonZeroU32::new(crate::bytecode::narrow(child)?)
        .ok_or(violation("handler child frame index must be non-zero"))
}

fn set_phase(handlers: &mut [Handler], index: usize, phase: Phase) -> Access<()> {
    debug_assert_eq!(index + 1, handlers.len());
    let prior = index
        .checked_sub(1)
        .and_then(|prev| handlers.get(prev))
        .and_then(|handler| handler.observer);
    let handler = handlers.at_mut(index)?;
    handler.phase = phase;
    handler.observer = if handler.observes_error() {
        Some(observer_tag(handler.frame)?)
    } else {
        prior
    };
    Ok(())
}

fn declare(
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &mut Storage,
    frame: usize,
    slots: &[usize],
) -> Result<()> {
    for &slot in slots {
        ctx.charge(1)?;
        let resolved = resolve_slot(ctx, frames, storage, frame, slot, false)?;
        let owner = frames.at(frame)?;
        let program = &owner.program;
        if file_bindings::local(program, ctx, frames, storage, frame, slot, resolved)? {
            let name = program
                .functions
                .at(owner.required_function()?)?
                .local_names(program)?
                .at(slot)?;
            file_bindings::declare(program, ctx, storage, name)?;
        } else if !requires::local(ctx, frames, storage, frame, slot, resolved)? {
            storage
                .locals
                .at_mut(resolved)?
                .get_or_insert_with(Value::nil);
        }
    }
    Ok(())
}

fn restore(
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    handler: usize,
) -> Access<()> {
    let h = storage.handlers.at(handler)?;
    let (owner, state) = (h.frame, h.snapshot);
    if frames.data.len() > owner + 1 {
        unwind(frames, storage, stack, owner + 1)?;
    }
    stack.data.truncate(state.stack);
    storage.addresses.truncate(state.addresses);
    storage.bypasses.data.truncate(state.bypasses);
    storage.texts.truncate(state.texts);
    storage.iterations.data.truncate(state.iterations);
    storage.arguments.data.truncate(state.arguments);
    storage.loops.data.truncate(state.loops);
    Ok(())
}

fn clear_binding(storage: &mut Storage, handler: usize) -> Access<()> {
    if let Some(slot) = storage.handlers.at_mut(handler)?.binding.take() {
        *storage.locals.at_mut(slot)? = None;
    }
    storage.handlers.at_mut(handler)?.error = None;
    Ok(())
}

pub(super) fn begin(
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &mut Storage,
    stack: &Buffer<Value>,
    spec: usize,
) -> Result<()> {
    let owner = frames
        .data
        .len()
        .checked_sub(1)
        .ok_or(violation("active frame stack cannot be empty"))?;
    let try_spec = frames.at(owner)?.program.handlers.at(spec)?;
    let (has_rescue, has_ensure) = (!try_spec.rescues.is_empty(), try_spec.ensure.is_some());
    let prior = storage
        .handlers
        .data
        .last()
        .and_then(|handler| handler.observer);
    let observer = if has_rescue || has_ensure {
        Some(observer_tag(owner)?)
    } else {
        prior
    };
    let snapshot = Snapshot {
        stack: stack.data.len(),
        addresses: storage.addresses.len(),
        bypasses: storage.bypasses.data.len(),
        texts: storage.texts.len(),
        arguments: storage.arguments.data.len(),
        loops: storage.loops.data.len(),
        iterations: storage.iterations.data.len(),
    };
    storage.handlers.push(
        ctx,
        Handler {
            frame: owner,
            spec,
            observer,
            has_rescue,
            has_ensure,
            snapshot,
            phase: Phase::Body,
            binding: None,
            error: None,
            pending: None,
        },
    )
}

pub(super) fn current_error(storage: &Storage) -> Option<Arc<SavedError>> {
    storage.handlers.data.iter().rev().find_map(|h| {
        (h.phase == Phase::Rescue)
            .then(|| h.error.clone())
            .flatten()
    })
}

pub(super) fn retry(storage: &Storage) -> Result<Control> {
    let Some((handler, _)) = storage
        .handlers
        .data
        .iter()
        .enumerate()
        .rev()
        .find(|(_, h)| h.phase == Phase::Rescue)
    else {
        return Err(Error::new(
            ErrorKind::Runtime,
            "retry used outside of rescue",
        ));
    };
    Ok(Control::Retry { handler })
}

fn prepare_ensure(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    handler: usize,
    pending: Pending,
) -> Result<Option<Pending>> {
    let h = storage.handlers.at(handler)?;
    let (owner, index) = (h.frame, h.spec);
    let program = frames.at(owner)?.program.clone();
    let spec = program.handlers.at(index)?;
    declare(ctx, frames, storage, owner, &spec.body_locals)?;
    for clause in &spec.rescues {
        declare(ctx, frames, storage, owner, &clause.locals)?;
    }
    declare(ctx, frames, storage, owner, &spec.alternate_locals)?;
    clear_binding(storage, handler)?;
    restore(frames, storage, stack, handler)?;
    if let Some(ensure) = spec.ensure {
        set_phase(&mut storage.handlers.data, handler, Phase::Ensure)?;
        storage.handlers.at_mut(handler)?.pending = Some(pending);
        frames.at_mut(owner)?.ip = ensure;
        Ok(None)
    } else {
        storage.handlers.data.pop();
        frames.at_mut(owner)?.ip = spec.end;
        Ok(Some(pending))
    }
}

pub(super) fn normal(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    body: bool,
) -> Result<()> {
    let index = storage.handlers.data.len() - 1;
    let h = storage.handlers.at(index)?;
    let program = frames.at(h.frame)?.program.clone();
    let (owner, spec) = (h.frame, program.handlers.at(h.spec)?);
    let value = stack.pop()?;
    if body {
        declare(ctx, frames, storage, owner, &spec.body_locals)?;
        for clause in &spec.rescues {
            declare(ctx, frames, storage, owner, &clause.locals)?;
        }
        if let Some(alternate) = spec.alternate {
            set_phase(&mut storage.handlers.data, index, Phase::Else)?;
            frames.at_mut(owner)?.ip = alternate;
            return Ok(());
        }
    }
    if let Some(Pending::Value(value)) =
        prepare_ensure(ctx, frames, storage, stack, index, Pending::Value(value))?
    {
        stack.push(ctx, value)?;
    }
    Ok(())
}

pub(super) fn end_ensure(
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    ctx: &mut CallContext,
) -> Result<Option<Event>> {
    let mut h = storage.handlers.pop()?;
    frames.at_mut(h.frame)?.ip = frames.at(h.frame)?.program.handlers.at(h.spec)?.end;
    match h
        .pending
        .take()
        .ok_or(violation("ensure must have a pending outcome"))?
    {
        Pending::Value(value) => {
            stack.push(ctx, value)?;
            Ok(None)
        }
        Pending::Control(control) => Ok(Some(Event::Control(control))),
        Pending::Error(error) => Ok(Some(Event::Error(error))),
    }
}

pub(super) fn error(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    error: Arc<SavedError>,
    floor: usize,
) -> Result<()> {
    ctx.checkpoint()?;
    while let Some(index) = storage.handlers.data.len().checked_sub(1) {
        ctx.charge(1)?;
        let h = storage.handlers.at(index)?;
        if h.frame < floor {
            break;
        }
        let program = frames.at(h.frame)?.program.clone();
        let (owner, spec, phase) = (h.frame, program.handlers.at(h.spec)?, h.phase);
        if phase == Phase::Ensure {
            clear_binding(storage, index)?;
            storage.handlers.data.pop();
            continue;
        }
        restore(frames, storage, stack, index)?;
        declare(ctx, frames, storage, owner, &spec.body_locals)?;
        if phase == Phase::Body {
            for clause in &spec.rescues {
                ctx.charge(1)?;
                if error
                    .error
                    .class()
                    .is_some_and(|class| clause.classes.iter().any(|filter| filter.matches(class)))
                {
                    if clause.empty {
                        break;
                    }
                    set_phase(&mut storage.handlers.data, index, Phase::Rescue)?;
                    let h = storage.handlers.at_mut(index)?;
                    h.error = Some(error.clone());
                    frames.at_mut(owner)?.ip = clause.start;
                    if let Some(slot) = clause.binding {
                        let slot = frames.at(owner)?.local_base() + slot;
                        let value = error.value(ctx)?;
                        *storage.locals.at_mut(slot)? = Some(value);
                        storage.handlers.at_mut(index)?.binding = Some(slot);
                    }
                    return Ok(());
                }
                declare(ctx, frames, storage, owner, &clause.locals)?;
            }
        }
        if prepare_ensure(
            ctx,
            frames,
            storage,
            stack,
            index,
            Pending::Error(error.clone()),
        )?
        .is_none()
        {
            return Ok(());
        }
    }
    Err(error.into_error(ctx)?)
}

/// Reports whether a handler belongs to `frame` or a frame above it, so that
/// control leaving `frame` must pass through [`intercept`].
pub(super) fn guards(storage: &Storage, frame: usize) -> bool {
    storage
        .handlers
        .data
        .last()
        .is_some_and(|handler| handler.frame >= frame)
}

fn recover_with<'a>(
    handlers: &[Handler],
    frame_at: impl FnOnce(usize) -> Option<&'a Frame>,
) -> crate::address::Recover {
    let Some(observer) = handlers.last().and_then(|handler| handler.observer) else {
        return crate::address::Recover::None;
    };
    let locals_before = frame_at(observer.get() as usize).map_or(usize::MAX, Frame::local_base);
    crate::address::Recover::Active { locals_before }
}

/// Computes which locals an active handler can still observe during execution
/// when all call frames reside in `frames`.
pub(super) fn recover(frames: &[Frame], handlers: &[Handler]) -> crate::address::Recover {
    recover_with(handlers, |index| frames.get(index))
}

/// Computes which locals an active handler can still observe while `current`
/// executes outside `outer` (as in the simple loop runner).
pub(super) fn recover_split(
    outer: &[Frame],
    current: &Frame,
    handlers: &[Handler],
) -> crate::address::Recover {
    recover_with(handlers, |index| {
        outer
            .get(index)
            .or_else(|| (index == outer.len()).then_some(current))
    })
}

pub(super) fn intercept(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    mut control: Control,
    floor: usize,
) -> Result<Option<Control>> {
    let current = frames.data.len() - 1;
    let cross_call_retry = matches!(&control, Control::Retry { handler } if storage.handlers.at(*handler)?.frame != current);
    while let Some(index) = storage.handlers.data.len().checked_sub(1) {
        let h = storage.handlers.at(index)?;
        if h.frame < floor {
            break;
        }
        if cross_call_retry && h.frame != current {
            break;
        }
        let exits = match &control {
            Control::Invalid { frame, .. } => h.frame >= *frame,
            Control::Return { target, .. } => h.frame >= *target,
            Control::Break {
                target, loop_index, ..
            }
            | Control::Next { target, loop_index } => {
                h.frame > *target || (h.frame == *target && h.snapshot.loops > *loop_index)
            }
            Control::Retry { handler } => index > *handler,
        };
        if !exits {
            break;
        }
        ctx.charge(1)?;
        if h.phase == Phase::Ensure {
            clear_binding(storage, index)?;
            storage.handlers.data.pop();
            continue;
        }
        match prepare_ensure(
            ctx,
            frames,
            storage,
            stack,
            index,
            Pending::Control(control),
        )? {
            None => return Ok(None),
            Some(Pending::Control(pending)) => control = pending,
            _ => {
                return Err(crate::checked::internal(
                    "control interception returned an error",
                ));
            }
        }
    }
    if cross_call_retry {
        unwind(frames, storage, stack, current)?;
        return Err(Error::local_jump("retry cannot cross call boundary"));
    }
    Ok(Some(control))
}

pub(super) fn restart(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    index: usize,
) -> Result<()> {
    ctx.charge(1)?;
    clear_binding(storage, index)?;
    restore(frames, storage, stack, index)?;
    set_phase(&mut storage.handlers.data, index, Phase::Body)?;
    let h = storage.handlers.at_mut(index)?;
    h.pending = None;
    frames.at_mut(h.frame)?.ip = frames.at(h.frame)?.program.handlers.at(h.spec)?.body;
    Ok(())
}

pub(super) fn class(value: &Value) -> Option<ErrorClass> {
    let Kind::Namespace(namespace) = &value.0 else {
        return None;
    };
    ErrorClass::from_name(&namespace.definition.name)
}

pub(super) fn class_constant_bound(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    current: usize,
    name: &str,
) -> Result<bool> {
    let frame = frames.at(current)?;
    let program = &frame.program;
    let module = match frame.function() {
        Some(f) => program.functions.at(f)?.namespace(),
        None => None,
    };
    if let Some(module) = module {
        return namespaces::field(program, ctx, storage, module, name).map(|value| value.is_some());
    }
    Ok(false)
}

pub(super) fn raise(
    ctx: &mut CallContext,
    class: Option<ErrorClass>,
    message: Value,
    typed: bool,
) -> Result<Error> {
    let Kind::Bytes(bytes) = &message.0 else {
        return Ok(Error::new(
            ErrorKind::Type,
            if typed {
                "exception message must be string"
            } else if matches!(message.0, Kind::Nil) {
                "exception object expected"
            } else {
                "exception class/object expected"
            },
        )
        .with_class(ErrorClass::Type));
    };
    if typed && class.is_none() {
        return Ok(
            Error::new(ErrorKind::Type, "exception class/object expected")
                .with_class(ErrorClass::Type),
        );
    }
    Ok(Error::from_bytes(ctx, bytes.data())?
        .with_class(class.unwrap_or(ErrorClass::Runtime))
        .mark_explicit_raise())
}

/// Whether frame `index` has an active loop. A frame's loops end where the
/// next frame's start, since only the executing frame starts or ends one.
pub(super) fn has_loops(frames: &Buffer<Frame>, storage: &Storage, index: usize) -> bool {
    loop_count(frames, storage, index) > 0
}

/// How many loops frame `index` has active.
fn loop_count(frames: &Buffer<Frame>, storage: &Storage, index: usize) -> usize {
    let end = frames
        .data
        .get(index + 1)
        .map_or(storage.loops.data.len(), |next| next.loop_base());
    let start = frames.data.get(index).map_or(end, Frame::loop_base);
    end.saturating_sub(start)
}

pub(super) fn guard_loop(
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &Storage,
    breaking: bool,
) -> Result<()> {
    for (index, frame) in frames.data.iter().enumerate().rev() {
        ctx.charge(1)?;
        let block = match frame.function() {
            Some(i) => frame.program.functions.at(i)?.name() == "<block>",
            None => true,
        };
        if has_loops(frames, storage, index) || block {
            return Ok(());
        }
    }
    Err(Error::new(
        ErrorKind::Argument,
        if breaking {
            "break used outside of loop"
        } else {
            "next used outside of loop"
        },
    ))
}

fn invalid_loop_control(
    frames: &Buffer<Frame>,
    storage: &Storage,
    breaking: bool,
    value: Option<Value>,
) -> Result<Control> {
    let frame = frames.data.len() - 1;
    let mut crosses_block = false;
    for (index, f) in frames.span(0, frame)?.iter().enumerate() {
        let block = match f.function() {
            Some(i) => f.program.functions.at(i)?.name() == "<block>",
            None => true,
        };
        if has_loops(frames, storage, index) || block {
            crosses_block = true;
            break;
        }
    }
    if crosses_block {
        Ok(Control::Invalid {
            frame,
            jump: if breaking { Jump::Break } else { Jump::Next },
            _value: value,
        })
    } else {
        Err(Error::new(
            ErrorKind::Argument,
            if breaking {
                "break used outside of loop"
            } else {
                "next used outside of loop"
            },
        ))
    }
}

pub(super) fn loop_control(
    frames: &Buffer<Frame>,
    storage: &Storage,
    breaking: bool,
    value: Option<Value>,
) -> Result<Control> {
    let current = frames.data.len() - 1;
    let frame = frames.at(current)?;
    // Loop indexes are positions in the shared loop stack.
    if has_loops(frames, storage, current) {
        let loop_index = storage.loops.data.len() - 1;
        return Ok(if breaking {
            Control::Break {
                target: current,
                loop_index,
                value,
            }
        } else {
            Control::Next {
                target: current,
                loop_index,
            }
        });
    }
    // A namespace body keeps its declaring frame as a parent, but it is not a block.
    let initializer = match frame.function() {
        Some(index) => frame.program.functions.at(index)?.initializer,
        None => false,
    };
    if frame.parent().is_none() || initializer {
        return invalid_loop_control(frames, storage, breaking, value);
    }
    if !breaking {
        return Ok(Control::Return {
            target: current,
            value: value.unwrap_or_default(),
            normalize: false,
        });
    }
    let target = (0..current)
        .rev()
        .find(|&i| {
            has_loops(frames, storage, i) || frames.data.get(i).is_none_or(|f| f.parent().is_none())
        })
        .ok_or(violation("loop control must have a target frame"))?;
    if has_loops(frames, storage, target) {
        let loop_index = frames.at(target)?.loop_base() + loop_count(frames, storage, target) - 1;
        return Ok(Control::Break {
            target,
            loop_index,
            value,
        });
    }
    if frames.at(target)?.block.is_none() {
        return invalid_loop_control(frames, storage, true, value);
    }
    Ok(Control::Return {
        target,
        value: value.unwrap_or_default(),
        // A break replaces a constructor's instance and skips its return type.
        normalize: !frames.at(target)?.constructor,
    })
}

pub(super) fn apply_control(
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    pending_entry: bool,
    control: Control,
) -> Result<Option<Value>> {
    match control {
        Control::Invalid { frame, jump, .. } => {
            unwind(frames, storage, stack, frame)?;
            return Err(jump.error());
        }
        Control::Retry { handler } => restart(ctx, frames, storage, stack, handler)?,
        Control::Break {
            target,
            loop_index,
            value,
        } => {
            if frames.data.len() > target + 1 {
                unwind(frames, storage, stack, target + 1)?;
            }
            let frame = frames.at_mut(target)?;
            storage.loops.data.truncate(loop_index + 1);
            let state = storage.loops.at_mut(loop_index)?;
            state.broken = true;
            state.break_value = value;
            stack.data.truncate(state.base);
            storage.addresses.truncate(state.address_base);
            storage.bypasses.data.truncate(state.bypass_base);
            storage.texts.truncate(state.text_base);
            storage.arguments.data.truncate(state.argument_base);
            frame.ip = state.end;
        }
        Control::Next { target, loop_index } => {
            if frames.data.len() > target + 1 {
                unwind(frames, storage, stack, target + 1)?;
            }
            let frame = frames.at_mut(target)?;
            storage.loops.data.truncate(loop_index + 1);
            let state = storage.loops.at(loop_index)?;
            stack.data.truncate(state.base);
            storage.addresses.truncate(state.address_base);
            storage.bypasses.data.truncate(state.bypass_base);
            storage.texts.truncate(state.text_base);
            storage.arguments.data.truncate(state.argument_base);
            frame.ip = state.next;
        }
        Control::Return {
            target,
            value,
            normalize,
        } => {
            let value = if normalize {
                normalize_return(ctx, frames, storage, target, value)?
            } else {
                value
            };
            let return_to = std::mem::take(&mut frames.at_mut(target)?.return_to);
            let initialized = match frames.at(target)?.function() {
                Some(function) => {
                    let function = frames.at(target)?.program.functions.at(function)?;
                    if function.initializer {
                        Some(
                            function
                                .namespace()
                                .ok_or(violation("initializer must have a namespace"))?,
                        )
                    } else {
                        None
                    }
                }
                None => None,
            };
            if let Some(module) = initialized {
                let program = frames.at(target)?.program.clone();
                let state = namespaces::state(&program, ctx, storage, module)?;
                namespaces::initialized(ctx, storage, state)?;
            }
            if target == 0 && !pending_entry && storage.root_locals.is_some() {
                execution::capture_root_locals(ctx, frames.at(0)?, storage)?;
            }
            unwind(frames, storage, stack, target)?;
            if frames.data.is_empty() {
                if pending_entry {
                    return Ok(None);
                }
                ctx.checkpoint()?;
                return Ok(Some(value));
            }
            if initialized.is_some() {
                return Ok(None);
            }
            match return_to {
                ReturnTo::Require(index) => {
                    let value = requires::complete(ctx, frames, storage, index)?;
                    stack.push(ctx, value)?;
                }
                ReturnTo::Output => {
                    let program = frames.top()?.program.clone();
                    output::resume(&program, ctx, frames, storage, stack, Some(value))?
                }
                ReturnTo::Format => {
                    let program = frames.top()?.program.clone();
                    format::resume(&program, ctx, frames, storage, stack, Some(value))?
                }
                ReturnTo::Stack => stack.push(ctx, value)?,
                ReturnTo::Address => storage.addresses.push(ctx, Address::new(None, value))?,
                ReturnTo::Assigned(value) => stack.push(ctx, value)?,
                ReturnTo::Negate => stack.push(ctx, Value::boolean(!value.truthy()))?,
                ReturnTo::Local(slot) => {
                    storage.addresses.refresh(ctx, slot, &value, &[])?;
                    *storage.locals.at_mut(slot)? = Some(value.clone());
                    stack.push(ctx, value)?;
                }
                ReturnTo::FileBinding(name) => {
                    let program = frames.top()?.program.clone();
                    file_bindings::set(
                        &program,
                        ctx,
                        storage,
                        requires::binding_name(&name)?,
                        &value,
                    )?;
                    stack.push(ctx, value)?;
                }
                ReturnTo::RootBinding(name) => {
                    requires::set(ctx, storage, requires::binding_name(&name)?, &value)?;
                    stack.push(ctx, value)?;
                }
                ReturnTo::Global(index) => {
                    let program = frames.top()?.program.clone();
                    super::store_global(&program, ctx, storage, index, &value)?;
                    stack.push(ctx, value)?;
                }
                ReturnTo::InstanceSlot(instance, slot, proven) => {
                    let value = if proven {
                        value
                    } else {
                        let name = instance
                            .class()
                            .field_layout()
                            .ok_or(violation("field assignment must have a declared layout"))?
                            .at(slot as usize)?;
                        super::normalize_ivar(ctx, frames, storage, &instance, name, value)?
                    };
                    storage.addresses.refresh(
                        ctx,
                        address::Root::Object(instance.clone(), slot as usize),
                        &value,
                        &[],
                    )?;
                    crate::objects::set_slot(ctx, &instance, slot as usize, value.clone())?;
                    stack.push(ctx, value)?;
                }
                ReturnTo::NamespaceField(name_idx) => {
                    let frame = frames.top()?;
                    let program = frame.program.clone();
                    let function = program.functions.at(frame.required_function()?)?;
                    let namespace = function.namespace();
                    let raw = program.members.at(name_idx as usize)?;
                    if raw.starts_with('@') && !raw.starts_with("@@") {
                        let Some(Value(Kind::Instance(instance))) = frame.receiver.clone() else {
                            return Err(Error::new(
                                ErrorKind::Name,
                                "no instance context for ivar",
                            ));
                        };
                        let field = raw
                            .strip_prefix('@')
                            .ok_or(violation("instance variable must start with @"))?;
                        let value = if function.proven_ivar(&program, frame.ip - 1) {
                            value
                        } else {
                            super::normalize_ivar(ctx, frames, storage, &instance, field, value)?
                        };
                        super::set_ivar(ctx, storage, &instance, field, &value)?;
                        stack.push(ctx, value)?;
                    } else {
                        let (module, var_name) = namespaces::variable_name(namespace, raw, true)?;
                        namespaces::set(&program, ctx, storage, module, var_name, value.clone())?;
                        stack.push(ctx, value)?;
                    }
                }
                ReturnTo::AddressStore => {
                    let frame = frames.top()?;
                    let program = frame.program.clone();
                    let function = program.functions.at(frame.required_function()?)?;
                    let namespace = function.namespace();
                    let caller_instance = matches!(frame.receiver, Some(Value(Kind::Instance(_))));
                    super::address_store_value(
                        &program,
                        ctx,
                        frames,
                        stack,
                        storage,
                        namespace,
                        caller_instance,
                        value,
                    )?;
                }
                ReturnTo::Text(original) => {
                    let rendered = if matches!(value.0, Kind::Bytes(_)) {
                        value
                    } else {
                        original
                    };
                    crate::text::append(ctx, &rendered, storage.texts.top_mut()?)?;
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Engine};

    #[test]
    fn cached_observer_tracks_bare_and_handling_transitions_in_constant_time() {
        let bare = |frame: usize| Handler {
            frame,
            spec: 0,
            observer: None,
            has_rescue: false,
            has_ensure: false,
            snapshot: Snapshot {
                stack: 0,
                addresses: 0,
                bypasses: 0,
                texts: 0,
                arguments: 0,
                loops: 0,
                iterations: 0,
            },
            phase: Phase::Body,
            binding: None,
            error: None,
            pending: None,
        };
        let push = |stack: &mut Vec<Handler>, frame: usize, has_rescue: bool, has_ensure: bool| {
            let mut handler = bare(frame);
            handler.has_rescue = has_rescue;
            handler.has_ensure = has_ensure;
            let prior = stack.last().and_then(|top| top.observer);
            handler.observer = if has_rescue || has_ensure {
                Some(observer_tag(frame).unwrap())
            } else {
                prior
            };
            stack.push(handler);
        };
        let expected_scan = |stack: &[Handler]| -> Option<NonZeroU32> {
            stack
                .iter()
                .rev()
                .find(|h| h.observes_error())
                .map(|h| observer_tag(h.frame).unwrap())
        };

        let mut stack = Vec::new();
        push(&mut stack, 0, false, false);
        assert_eq!(stack.last().unwrap().observer, None);

        push(&mut stack, 1, true, false);
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));

        // Nested bare begin blocks inherit frame 1's observer in O(1).
        for depth in 0..64 {
            push(&mut stack, 2 + depth, false, false);
            assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        }
        // Truncate/unwind restores frame 1 cleanly.
        stack.truncate(2);
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));

        // Frame 1 enters Rescue (no ensure): observer falls back to None (frame 0 is bare).
        set_phase(&mut stack, 1, Phase::Rescue).unwrap();
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        assert_eq!(stack.last().unwrap().observer, None);

        // Retry returns frame 1 back to Body: observer returns to frame 1.
        set_phase(&mut stack, 1, Phase::Body).unwrap();
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));

        // Handler with both rescue and ensure observes in Else, Rescue, and drops in Ensure.
        push(&mut stack, 2, true, true);
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        set_phase(&mut stack, 2, Phase::Else).unwrap();
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        set_phase(&mut stack, 2, Phase::Rescue).unwrap();
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        set_phase(&mut stack, 2, Phase::Ensure).unwrap();
        assert_eq!(stack.last().unwrap().observer, expected_scan(&stack));
        assert_eq!(
            stack.last().unwrap().observer,
            NonZeroU32::new(2) // frame 1 + 1
        );

        // End-to-end CoW execution nested inside bare begin blocks under an outer rescue frame.
        let mut source = String::from("def build(n: int) -> array<int>\n  out: array<int> = []\n");
        for _ in 0..48 {
            source.push_str("begin\n");
        }
        source.push_str("for i in 1..n\n  out << i\nend\n");
        for _ in 0..48 {
            source.push_str("end\n");
        }
        source.push_str(
            "out\nend\ndef run(n: int) -> int\n  begin\n    build(n).sum\n  rescue\n    0\n  end\nend\n",
        );
        let script = Engine::new().compile(&source).unwrap();
        let out_1024 = script
            .call("run", &[Value::int(1024)], CallOptions::default())
            .unwrap();
        let out_2048 = script
            .call("run", &[Value::int(2048)], CallOptions::default())
            .unwrap();
        assert_eq!(out_1024.value.as_int(), Some(1024 * 1025 / 2));
        assert_eq!(out_2048.value.as_int(), Some(2048 * 2049 / 2));
        assert!(out_2048.stats.peak_memory_bytes <= 3 * out_1024.stats.peak_memory_bytes);
        assert!(out_2048.stats.steps <= 3 * out_1024.stats.steps);
    }
}
