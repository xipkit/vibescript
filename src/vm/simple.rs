//! A tight loop for the instructions that need no scope lookup, frame change or
//! operator dispatch.
//!
//! Each instruction here advances, charges and behaves exactly as its arm in
//! [`Run::advance`], which runs every instruction this loop declines, including
//! these same ones whenever their conditions here do not hold.

use super::*;
use crate::bytecode::{Extended, Function, Method, Operator};

/// Runs the executing frame's simple instructions, stopping before the first
/// one it declines. A declined instruction is left unexecuted and uncharged.
#[inline(never)]
pub(super) fn run(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<()> {
    // A required file's own bindings live in its scope rather than in slots.
    if program.file {
        return Ok(());
    }
    let instructions = function.instructions(program)?;
    // Root bindings, such as a capability's name, and host globals take the
    // place of a local that no slot binds, which the general loop resolves.
    let shadowed = !storage.bindings.buffer.data.is_empty()
        || !ctx.options.globals.is_empty()
        || !ctx.options.capabilities.is_empty();
    loop {
        match *instructions.at(frame.ip)? {
            Op::Nil => {
                step(ctx, frame)?;
                push(ctx, stack, Value::nil())?;
            }
            Op::Pop => {
                step(ctx, frame)?;
                discard(stack.pop()?);
            }
            Op::Dup => {
                step(ctx, frame)?;
                let value = copy(stack.top()?);
                push(ctx, stack, value)?;
            }
            Op::Constant(n) => {
                step(ctx, frame)?;
                let value = program.constants.at(n as usize)?;
                let value = if matches!(
                    value.0,
                    Kind::Nil | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_)
                ) {
                    ctx.charge(1)?;
                    copy(value)
                } else {
                    import_constant(ctx, value)?
                };
                push(ctx, stack, value)?;
            }
            Op::Shared(slot) => {
                step(ctx, frame)?;
                let value = shared(ctx, program, storage, slot as usize)?;
                push(ctx, stack, value)?;
            }
            Op::Load(n) => {
                let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)?
                else {
                    return Ok(());
                };
                let mut value = storage
                    .locals
                    .at(slot)?
                    .as_ref()
                    .map_or_else(Value::nil, copy);
                if matches!(value.0, Kind::Offset(_) | Kind::Builtin(_)) {
                    value = special_value(ctx, &value)?;
                }
                push(ctx, stack, value)?;
            }
            Op::LoadOptional(n, _, _) => {
                let own = frame.local_base() + n as usize;
                let slot = if storage.locals.at(own)?.is_some() {
                    step(ctx, frame)?;
                    own
                } else {
                    match bound(ctx, outer, function, frame, storage, n as usize)? {
                        Some(slot) => slot,
                        None => return Ok(()),
                    }
                };
                let value = storage
                    .locals
                    .at(slot)?
                    .as_ref()
                    .ok_or(violation("local must be bound"))?;
                let value = if matches!(value.0, Kind::Offset(_) | Kind::Builtin(_)) {
                    special_value(ctx, value)?
                } else {
                    copy(value)
                };
                push(ctx, stack, value)?;
            }
            Op::ReceiverBound(n, next) => {
                let Some(value) = storage.locals.at(frame.local_base() + n as usize)?.as_ref()
                else {
                    return Ok(());
                };
                step(ctx, frame)?;
                let value = copy(value);
                push(ctx, stack, value)?;
                frame.ip = next as usize;
            }
            Op::Declare(n) => {
                let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)?
                else {
                    return Ok(());
                };
                storage.locals.at_mut(slot)?.get_or_insert_with(Value::nil);
            }
            Op::Store(n) => {
                let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)?
                else {
                    return Ok(());
                };
                let value = stack.top()?;
                storage.addresses.refresh(ctx, slot, value, &[])?;
                // A discarded assignment can transfer the operand directly.
                // The pop still has its own step and source location.
                if matches!(instructions.get(frame.ip), Some(Op::Pop)) {
                    store(storage, slot, stack.pop()?)?;
                    step(ctx, frame)?;
                } else {
                    store(storage, slot, copy(value))?;
                }
            }
            Op::AddStore(n, number) => {
                if !number && !plain_operand(stack) {
                    return Ok(());
                }
                let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)?
                else {
                    return Ok(());
                };
                let b = stack.pop()?;
                let a = stack.pop()?;
                let value = match ops::immediate(ctx, Operator::Add, &a, &b)? {
                    Some(value) => {
                        discard(a);
                        discard(b);
                        storage.addresses.refresh(ctx, slot, &value, &[])?;
                        store(storage, slot, copy(&value))?;
                        value
                    }
                    None => {
                        let result = add_local(ctx, storage, slot, a, b)?;
                        // Like Store, keep a discarded result in its slot. Two
                        // operands just came off the stack, so no growth is due.
                        if matches!(instructions.get(frame.ip), Some(Op::Pop)) {
                            step(ctx, frame)?;
                            continue;
                        }
                        copy(result)
                    }
                };
                push(ctx, stack, value)?;
            }
            Op::Binary(op, number) => {
                if !number && !plain_operand(stack) {
                    return Ok(());
                }
                step(ctx, frame)?;
                let b = stack.pop()?;
                let a = stack.pop()?;
                let value = match ops::immediate(ctx, op, &a, &b)? {
                    Some(value) => {
                        discard(a);
                        discard(b);
                        value
                    }
                    None => ops::binary(ctx, op.name(), a, b)?,
                };
                if let Kind::Bool(value) = value.0 {
                    match *instructions.at(frame.ip)? {
                        Op::Dup => {
                            if let [
                                Op::Dup,
                                branch @ (Op::JumpFalse(_) | Op::JumpTrue(_)),
                                Op::Pop,
                                ..,
                            ] = instructions.tail(frame.ip)?
                            {
                                let (target, taken) = match *branch {
                                    Op::JumpFalse(target) => (target, !value),
                                    Op::JumpTrue(target) => (target, value),
                                    _ => {
                                        return Err(crate::checked::internal(
                                            "fused boolean branch requires JumpFalse or JumpTrue",
                                        ));
                                    }
                                };
                                // Binary already freed two operand slots, so neither
                                // temporary boolean push could reserve storage.
                                step(ctx, frame)?;
                                step(ctx, frame)?;
                                if taken {
                                    push(ctx, stack, Value::boolean(value))?;
                                    frame.ip = target as usize;
                                } else {
                                    step(ctx, frame)?;
                                }
                                continue;
                            }
                        }
                        Op::JumpFalse(target) => {
                            step(ctx, frame)?;
                            if !value {
                                frame.ip = target as usize;
                            }
                            continue;
                        }
                        Op::JumpTrue(target) => {
                            step(ctx, frame)?;
                            if value {
                                frame.ip = target as usize;
                            }
                            continue;
                        }
                        Op::LoopTest => {
                            step(ctx, frame)?;
                            if !value {
                                frame.ip = storage.loops.top()?.end;
                            }
                            continue;
                        }
                        _ => (),
                    }
                }
                push(ctx, stack, value)?;
            }
            Op::InstanceField(slot) => {
                let Some(value) = field_element(ctx, program, function, frame, storage, slot)?
                else {
                    return Ok(());
                };
                push(ctx, stack, value)?;
            }
            Op::Index(n) => {
                // Exported values need their depth checked after indexing,
                // unless the checker proved the result plain.
                if matches!(
                    stack.at(stack.data.len() - n as usize - 1)?.0,
                    Kind::Instance(_)
                ) || (ctx.has_exports && !function.plain_value(program, frame.ip))
                {
                    return Ok(());
                }
                step(ctx, frame)?;
                index(ctx, instructions, frame, storage, stack, n as usize)?;
            }
            Op::IndexLiteral(slot) => {
                if !index_literal(ctx, program, function, frame, stack, slot as usize)? {
                    return Ok(());
                }
            }
            Op::Array(n) => {
                step(ctx, frame)?;
                array(ctx, stack, n as usize)?;
            }
            Op::ArgumentStep(check) => {
                if check && ctx.has_exports {
                    return Ok(());
                }
                step(ctx, frame)?;
            }
            Op::Direct(site, n) => {
                // Exported values need their arguments and result checked,
                // unless the checker proved them plain.
                let checked = ctx.has_exports
                    && !(function.plain_value(program, frame.ip)
                        && function.plain_input(program, frame.ip));
                if checked || !direct(ctx, program, frame, stack, site, n as usize)? {
                    return Ok(());
                }
            }
            Op::AddressBound(n, next) => {
                let own = frame.local_base() + n as usize;
                let slot = if storage.locals.at(own)?.is_some() {
                    step(ctx, frame)?;
                    own
                } else {
                    match bound(ctx, outer, function, frame, storage, n as usize)? {
                        Some(slot) => slot,
                        None => return Ok(()),
                    }
                };
                let value = storage
                    .locals
                    .at(slot)?
                    .as_ref()
                    .ok_or(violation("local must be bound"))?
                    .clone();
                storage
                    .addresses
                    .push(ctx, Address::new(Some(slot), value))?;
                frame.ip = next as usize;
            }
            Op::PrepareMember(_, preparation) => {
                let mutating = preparation == Preparation::Update;
                let receiver = if mutating {
                    storage.addresses.last().map(|address| &address.value)
                } else {
                    stack.data.last()
                };
                let receiver = receiver.ok_or(violation("member receiver must be present"))?;
                // Only an object's fields can shadow a known hash builtin.
                if let Kind::Hash(hash) = &receiver.0
                    && (preparation != Preparation::HashBuiltin || hash.is_object())
                {
                    return Ok(());
                }
                step(ctx, frame)?;
                if mutating {
                    storage.addresses.check_top_present(ctx)?;
                }
            }
            Op::Shadow(slot) => {
                step(ctx, frame)?;
                store(storage, frame.local_base() + slot as usize, Value::nil())?;
            }
            Op::BlockArg(index, autosplat, last) => {
                // Exported values need their depth checked when read, unless
                // the checker proved the block's parameters plain.
                if ctx.has_exports && !function.plain_value(program, frame.ip) {
                    return Ok(());
                }
                step(ctx, frame)?;
                let value = block_arg(frame, stack, index as usize, autosplat, last)?;
                // Plain block parameters already have their own shadowed slot.
                // Keep each instruction's charge and location, while avoiding
                // the temporary operand and the Store/Pop dispatches.
                if let [Op::Store(slot), Op::Pop, ..] = instructions.tail(frame.ip)? {
                    let slot = frame.local_base() + *slot as usize;
                    if storage.locals.at(slot)?.is_some() {
                        step(ctx, frame)?;
                        storage.addresses.refresh(ctx, slot, &value, &[])?;
                        store(storage, slot, value)?;
                        step(ctx, frame)?;
                        continue;
                    }
                }
                push(ctx, stack, value)?;
            }
            Op::IterNext => {
                let plain = !ctx.has_exports || function.plain_value(program, frame.ip);
                step(ctx, frame)?;
                iterate(ctx, frame, storage, stack, plain)?;
            }
            Op::Jump(target) => {
                step(ctx, frame)?;
                frame.ip = target as usize;
            }
            Op::JumpFalse(target) => {
                step(ctx, frame)?;
                if !truthy(stack.pop()?) {
                    frame.ip = target as usize;
                }
            }
            Op::JumpTrue(target) => {
                step(ctx, frame)?;
                if truthy(stack.pop()?) {
                    frame.ip = target as usize;
                }
            }
            Op::JumpNil(target) => {
                step(ctx, frame)?;
                if matches!(stack.top()?.0, Kind::Nil) {
                    frame.ip = target as usize;
                }
            }
            Op::LoopTest => {
                step(ctx, frame)?;
                if !truthy(stack.pop()?) {
                    frame.ip = storage.loops.top()?.end;
                }
            }
            Op::LoopBody => {
                step(ctx, frame)?;
                let state = storage.loops.top_mut()?;
                let value = stack.pop()?;
                if state.unused {
                    discard(value);
                } else {
                    discard(std::mem::replace(&mut state.last, value));
                }
                frame.ip = state.next;
                if stack.data.len() > state.base
                    || storage.addresses.len() > state.address_base
                    || storage.bypasses.data.len() > state.bypass_base
                    || storage.texts.len() > state.text_base
                    || storage.arguments.data.len() > state.argument_base
                {
                    clean_loop(storage, stack)?;
                }
            }
            Op::RootCall(_, expanded) => {
                // Without host bindings a resolved call needs no pending target.
                if expanded
                    || !ctx.options.capabilities.is_empty()
                    || !ctx.options.globals.is_empty()
                {
                    return Ok(());
                }
                step(ctx, frame)?;
            }
            Op::Extended(_) => {
                if !addressed(
                    ctx, program, function, outer, frame, storage, stack, shadowed,
                )? {
                    return Ok(());
                }
            }
            Op::Finish => {
                if !finish_pooled(ctx, function, outer, frame, storage, stack)? {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }
    }
}

/// Finishes a block turn and starts the next element of an enclosing pooled
/// iterator in place, reusing the active block [`Frame`] and its local slots
/// while charging each boundary step identically to [`Run::advance`].
#[inline(never)]
fn finish_pooled(
    ctx: &mut CallContext,
    function: &Function,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    let Some(parent) = outer.last() else {
        return Ok(false);
    };
    if !parent.pooled_iteration()
        || !storage
            .iteration_pool
            .last()
            .is_some_and(|driver| driver.has_next())
        || frame.binding
        || !matches!(frame.return_to, ReturnTo::Stack)
        || frame.constructor
        || function.return_check.is_some()
        || function.initializer
        || storage.releasing
        || handlers::guards(storage, outer.len())
    {
        return Ok(false);
    }
    step(ctx, frame)?;
    let mut value = stack.pop()?;
    if function.returns_nil {
        discard(value);
        value = Value::nil();
    }
    if ctx.has_exports && !function.plain_value(&frame.program, frame.ip - 1) {
        crate::exports::check(ctx, &value)?;
    }
    while stack.data.len() > frame.base() {
        if let Some(arg) = stack.data.pop() {
            discard(arg);
        }
    }
    let local_len = storage.locals.data.len();
    for slot in storage.locals.span_mut(frame.local_base(), local_len)? {
        if let Some(previous) = slot.take() {
            discard(previous);
        }
    }
    if storage.loops.data.len() > frame.loop_base()
        || storage.arguments.data.len() > frame.argument_base()
        || storage.iterations.data.len() > frame.iteration_base()
        || storage.addresses.len() > frame.address_base()
        || storage.bypasses.data.len() > frame.bypass_base()
        || storage.texts.len() > frame.text_base()
    {
        clean_pooled_frame(frame, storage);
    }
    // While the parent driver advances and re-enters the block, the old block
    // frame has logically unwound; marking it `Iteration` hides it from any
    // error diagnostic and tells `Run::advance` to unwind it if a quota fails.
    let saved_function = frame.function;
    frame.function = FrameCode::Iteration;
    ctx.charge(1)?;
    let progress = storage
        .iteration_pool
        .last_mut()
        .ok_or(violation("pooled iteration must have a driver"))?
        .advance(ctx, Some(value))?;
    let Progress::Yield(args, count) = progress else {
        return Err(crate::checked::internal(
            "pooled iteration with remaining elements must yield",
        ));
    };
    if !parent.plain_yields {
        for value in args.span(0, count)? {
            crate::exports::check(ctx, value)?;
        }
    }
    for value in args.into_iter().take(count) {
        push(ctx, stack, value)?;
    }
    ctx.charge_each(1 + function.locals as u64)?;
    let base = frame.base();
    for chunk in stack
        .tail(base)?
        .chunks(crate::budget::CHUNK / std::mem::size_of::<Value>())
    {
        ctx.work_bytes(std::mem::size_of_val(chunk))?;
    }
    frame.function = saved_function;
    frame.ip = 0;
    frame.block_args = narrow(count)?;
    Ok(true)
}

#[cold]
#[inline(never)]
fn clean_pooled_frame(frame: &Frame, storage: &mut Storage) {
    storage.loops.data.truncate(frame.loop_base());
    storage.arguments.data.truncate(frame.argument_base());
    storage.iterations.data.truncate(frame.iteration_base());
    storage.addresses.truncate(frame.address_base());
    storage.bypasses.data.truncate(frame.bypass_base());
    storage.texts.truncate(frame.text_base());
}

#[inline(never)]
fn text_start(ctx: &mut CallContext, frame: &mut Frame, storage: &mut Storage) -> Result<bool> {
    step(ctx, frame)?;
    storage.texts.start(ctx)?;
    Ok(true)
}

#[inline(never)]
fn text_part(
    ctx: &mut CallContext,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    if matches!(stack.top()?.0, Kind::Instance(_)) {
        return Ok(false);
    }
    step(ctx, frame)?;
    let value = stack.pop()?;
    crate::text::append(ctx, &value, storage.texts.top_mut()?)?;
    Ok(true)
}

#[inline(never)]
fn text_end(
    ctx: &mut CallContext,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    symbol: bool,
) -> Result<bool> {
    step(ctx, frame)?;
    let value = storage.texts.finish(ctx, symbol)?;
    push(ctx, stack, value)?;
    Ok(true)
}

#[inline(never)]
fn import_constant(ctx: &mut CallContext, value: &Value) -> Result<Value> {
    ctx.import(value)
}

#[cold]
#[inline(never)]
fn special_value(ctx: &mut CallContext, value: &Value) -> Result<Value> {
    match &value.0 {
        Kind::Offset(offset) => Err(offset.value_error()),
        Kind::Builtin(builtin) => builtin.read(ctx),
        _ => Err(crate::checked::internal(
            "ordinary values are copied inline",
        )),
    }
}

#[inline]
fn instruction(program: &Program, function: &Function, frame: &Frame) -> Access<Extended> {
    let Op::Extended(index) = *function.instructions(program)?.at(frame.ip)? else {
        return Err(violation("outlined instruction expected"));
    };
    Ok(*program.extended.at(index)?)
}

// Keep the selector small so another outlined instruction cannot rearrange
// the large update bodies or increase this dispatcher's stack reservation.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn addressed(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    shadowed: bool,
) -> Result<bool> {
    match instruction(program, function, frame)? {
        Extended::Mutate(..) => mutate(ctx, program, function, outer, frame, storage, stack),
        Extended::Shovel(..) => shovel(ctx, program, function, outer, frame, storage, stack),
        Extended::AddressTarget(n, read) => address_target(ctx, frame, storage, stack, n, read),
        Extended::AddressStore => address_store(ctx, outer, frame, storage, stack),
        Extended::AddressAdd => address_add(ctx, outer, frame, storage, stack),
        Extended::ConcatStore(n, _, count, _) => concat_store(
            ctx, outer, function, frame, storage, stack, n, count, shadowed,
        ),
        Extended::TextStart => text_start(ctx, frame, storage),
        Extended::TextPrefix => text_prefix(ctx, frame, storage, stack),
        Extended::TextPart => text_part(ctx, frame, storage, stack),
        Extended::TextEnd(symbol) => text_end(ctx, frame, storage, stack, symbol),
        Extended::TextStore(n) => {
            text_store(ctx, outer, function, frame, storage, stack, n, shadowed)
        }
        Extended::Hash(n, distinct) => hash(ctx, frame, stack, n, distinct),
    }
}

/// Executes an outlined hash literal instruction.
#[inline(never)]
fn hash(
    ctx: &mut CallContext,
    frame: &mut Frame,
    stack: &mut Buffer<Value>,
    n: u32,
    distinct: bool,
) -> Result<bool> {
    step(ctx, frame)?;
    build_hash(ctx, stack, n as usize, distinct)?;
    Ok(true)
}

/// Executes an outlined mutate instruction when its receiver is plain.
#[inline(never)]
fn mutate(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    let Extended::Mutate(site, n) = instruction(program, function, frame)? else {
        return Err(crate::checked::internal(
            "outlined opcode and handler agree",
        ));
    };
    // Only direct array updates, which need no scan of their
    // result, run here.
    let direct = !(ctx.has_exports && !function.plain_value(program, frame.ip))
        && updatable(storage.addresses.top()?, site, false);
    if !direct {
        return Ok(false);
    }
    step(ctx, frame)?;
    let base = stack.data.len() - n as usize;
    let name = program.members.at(site.name as usize)?;
    let recover = handlers::recover_split(outer, frame, &storage.handlers.data);
    let value = update(ctx, storage, recover, site, name, stack.tail(base)?)?;
    stack.data.truncate(base);
    push(ctx, stack, value)?;
    Ok(true)
}

/// Executes an outlined shovel instruction when its receiver is plain.
#[inline(never)]
fn shovel(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    let Extended::Shovel(site, last) = instruction(program, function, frame)? else {
        return Err(crate::checked::internal(
            "outlined opcode and handler agree",
        ));
    };
    if !updatable(storage.addresses.top()?, site, true) {
        return Ok(false);
    }
    step(ctx, frame)?;
    let value = stack.pop()?;
    let args = std::slice::from_ref(&value);
    let recover = handlers::recover_split(outer, frame, &storage.handlers.data);
    let result = if last {
        append_loop_tail(ctx, storage, recover, args)?
    } else {
        update(ctx, storage, recover, site, "push", args)?
    };
    push(ctx, stack, result)?;
    Ok(true)
}

/// Executes an outlined address target instruction when its receiver is plain.
#[inline(never)]
fn address_target(
    ctx: &mut CallContext,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    n: u32,
    read: bool,
) -> Result<bool> {
    // An instance reads its element through its own `[]`.
    if read && matches!(storage.addresses.top()?.value.0, Kind::Instance(_)) {
        return Ok(false);
    }
    step(ctx, frame)?;
    storage.addresses.check_top_present(ctx)?;
    storage
        .addresses
        .take_selectors_top(ctx, stack, n as usize)?;
    if read {
        let value = storage.addresses.read_target_top(ctx)?;
        push(ctx, stack, value)?;
    }
    Ok(true)
}

/// Executes an outlined address store instruction when its receiver is plain.
#[inline(never)]
fn address_store(
    ctx: &mut CallContext,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    // Members, instances and typed instance variables are stored
    // through setters and guards.
    let address = storage.addresses.top()?;
    if address.member_target
        || matches!(address.value.0, Kind::Instance(_))
        || address.object_binding().is_some()
    {
        return Ok(false);
    }
    step(ctx, frame)?;
    let value = stack.pop()?;
    let recover = handlers::recover_split(outer, frame, &storage.handlers.data);
    let value = assign(ctx, storage, recover, value)?;
    push(ctx, stack, value)?;
    Ok(true)
}

/// Executes an outlined compound `+=` assignment through an address when no
/// setter, instance indexing, type guard or custom `+` is needed.
#[inline(never)]
fn address_add(
    ctx: &mut CallContext,
    outer: &[Frame],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    let address = storage.addresses.top()?;
    if (address.member_target && !matches!(&address.value.0, Kind::Hash(hash) if hash.is_object()))
        || (!address.member_target && matches!(address.value.0, Kind::Instance(_)))
        || address.object_binding().is_some()
        || !plain_operand(stack)
    {
        return Ok(false);
    }
    step(ctx, frame)?;
    let right = stack.pop()?;
    let left = stack.pop()?;
    let recover = handlers::recover_split(outer, frame, &storage.handlers.data);
    let value = storage.addresses.add_top(
        ctx,
        address::Bindings {
            recover,
            guard: None,
            locals: &mut storage.locals.data,
            globals: &mut storage.globals.data,
            bindings: &mut storage.bindings.buffer.data,
            namespaces: &mut storage.namespaces.data,
        },
        left,
        right,
    )?;
    push(ctx, stack, value)?;
    Ok(true)
}

/// Appends string arguments in place for `s = s.concat(...)` on an unshadowed
/// local string.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn concat_store(
    ctx: &mut CallContext,
    outer: &[Frame],
    function: &Function,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    n: u32,
    count: u32,
    shadowed: bool,
) -> Result<bool> {
    let base = stack.data.len() - count as usize - 1;
    if !matches!(stack.at(base)?.0, Kind::Bytes(_)) {
        return Ok(false);
    }
    let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)? else {
        return Ok(false);
    };
    let (head, tail) = stack
        .data
        .get_mut(base..)
        .and_then(<[_]>::split_first_mut)
        .ok_or(violation("concat operands must remain on the stack"))?;
    let a = std::mem::take(head);
    let updated = concat_local(ctx, storage, slot, a, tail)?;
    stack.data.truncate(base);
    push(ctx, stack, updated)?;
    Ok(true)
}

/// Starts a template builder with an existing leading value, keeping string
/// values out of the scratch buffer until final publication.
#[inline(never)]
fn text_prefix(
    ctx: &mut CallContext,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
) -> Result<bool> {
    if matches!(stack.top()?.0, Kind::Instance(_)) {
        return Ok(false);
    }
    step(ctx, frame)?;
    storage.texts.start(ctx)?;
    if !matches!(stack.top()?.0, Kind::Bytes(_)) {
        let value = std::mem::take(stack.top_mut()?);
        crate::text::append(ctx, &value, storage.texts.top_mut()?)?;
    }
    Ok(true)
}

/// Stores a leading self-interpolation result `s = "#{s}..."` into `n`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn text_store(
    ctx: &mut CallContext,
    outer: &[Frame],
    function: &Function,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    n: u32,
    shadowed: bool,
) -> Result<bool> {
    let Some(slot) = local(ctx, outer, function, frame, storage, n as usize, shadowed)? else {
        return Ok(false);
    };
    let suffix = stack.pop()?;
    let prefix = stack.pop()?;
    let value = if matches!(prefix.0, Kind::Nil) {
        storage.addresses.refresh(ctx, slot, &suffix, &[])?;
        store(storage, slot, copy(&suffix))?;
        suffix
    } else {
        add_local(ctx, storage, slot, prefix, suffix)?.clone()
    };
    push(ctx, stack, value)?;
    Ok(true)
}

// A completed body normally leaves only its result. Destruction of abandoned
// builders and addresses must not inflate every iteration's stack frame.
#[cold]
#[inline(never)]
fn clean_loop(storage: &mut Storage, stack: &mut Buffer<Value>) -> Access<()> {
    let state = storage.loops.top()?;
    stack.data.truncate(state.base);
    storage.addresses.truncate(state.address_base);
    storage.bypasses.data.truncate(state.bypass_base);
    storage.texts.truncate(state.text_base);
    storage.arguments.data.truncate(state.argument_base);
    Ok(())
}

/// Borrows a compiled literal for a plain hash, leaving other receivers to
/// the general loop. Keep hashing and value drops outside instruction dispatch.
#[inline(never)]
fn index_literal(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    frame: &mut Frame,
    stack: &mut Buffer<Value>,
    slot: usize,
) -> Result<bool> {
    let Some(Value(Kind::Hash(hash))) = stack.data.last() else {
        return Ok(false);
    };
    if hash.is_object()
        || hash.tag != crate::hash::Tag::None
        || (ctx.has_exports && !function.plain_value(program, frame.ip))
    {
        return Ok(false);
    }
    step(ctx, frame)?;
    let Kind::Bytes(key) = &program.constants.at(*program.shared.at(slot)?)?.0 else {
        return Err(violation("literal key must be bytes").into());
    };
    let value = match hash.find_key_bytes(ctx, key)? {
        Some(index) => hash.buffer.at(index)?.1.clone(),
        None => Value::default(),
    };
    *stack.top_mut()? = value;
    Ok(true)
}

/// Only an immediate integer or an already bound integer in this frame
/// can be read ahead without running code between the field and the lookup.
/// The next instruction must consume the receiver without exposing it.
#[inline(never)]
fn field_element(
    ctx: &mut CallContext,
    program: &Program,
    function: &Function,
    frame: &mut Frame,
    storage: &Storage,
    slot: u32,
) -> Result<Option<Value>> {
    use crate::objects::ArrayElement;
    let instructions = function.instructions(program)?;
    let [selector, lookup, ..] = instructions.tail(frame.ip + 1)? else {
        return Ok(None);
    };
    let fetch = match lookup {
        Op::Index(1) => false,
        Op::Direct(site, 1) if site.fetch() => true,
        _ => return Ok(None),
    };
    if ctx.has_exports && !function.plain_value(program, frame.ip + 2) {
        return Ok(None);
    }
    let operand = match *selector {
        Op::Constant(n) => program.constants.get(n as usize),
        Op::Load(n) | Op::LoadOptional(n, ..) => storage
            .locals
            .data
            .get(frame.local_base() + n as usize)
            .and_then(Option::as_ref),
        _ => None,
    };
    let Some(Value(Kind::Int(index))) = operand else {
        return Ok(None);
    };
    step(ctx, frame)?;
    let Some(Value(Kind::Instance(instance))) = &frame.receiver else {
        return Err(instance_context_error());
    };
    let Some(element) = crate::objects::slot_element(ctx, instance, slot as usize, *index)? else {
        return crate::objects::get_slot(ctx, instance, slot as usize).map(Some);
    };
    // Charge the selector and lookup at their own source positions.
    step(ctx, frame)?;
    if matches!(selector, Op::Constant(_)) {
        ctx.charge(1)?;
    }
    step(ctx, frame)?;
    if fetch {
        ctx.charge(1)?;
    }
    Ok(Some(match element {
        ArrayElement::Found(value) => value,
        ArrayElement::Missing(len) if fetch => {
            return Err(crate::collections::fetch_bounds(*index, len));
        }
        ArrayElement::Missing(_) => Value::nil(),
    }))
}

/// Indexes a value other than an instance by the `count` values above it.
#[inline(never)]
fn index(
    ctx: &mut CallContext,
    instructions: &[Op],
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    count: usize,
) -> Result<()> {
    let base = stack.data.len() - count - 1;
    let root = stack.at(base)?;
    let args = stack.tail(base + 1)?;
    let value = if count == 1 {
        ops::index(ctx, root, args.at(0)?)?
    } else {
        ops::index_many(ctx, root, args)?
    };
    if matches!(value.0, Kind::Host(_))
        && matches!(root.0, Kind::Hash(_))
        && matches!(instructions.get(frame.ip), Some(Op::CallValue))
    {
        // `receiver[:name](...)` keeps its root for the host method.
        let receiver = root.clone();
        if storage.arguments.data.len() > frame.argument_base() {
            storage.arguments.top_mut()?.receiver = Some(receiver);
        }
    }
    stack.data.truncate(base);
    stack.push(ctx, value)
}

/// Calls a direct builtin member on the receiver under its `count`
/// arguments, reporting whether it could; one it declines is left for the
/// general loop, uncharged.
#[inline(never)]
fn direct(
    ctx: &mut CallContext,
    program: &Program,
    frame: &mut Frame,
    stack: &mut Buffer<Value>,
    site: members::direct::Site,
    count: usize,
) -> Result<bool> {
    let end = stack.data.len();
    let base = end - count - 1;
    if !site.accepts(stack.at(base)?) {
        return Ok(false);
    }
    step(ctx, frame)?;
    site.call(ctx, stack.data.span_mut(base, end)?, || {
        program.members.at(site.name as usize)
    })?;
    stack.data.truncate(base + 1);
    Ok(true)
}

/// Whether an update through `address` is a direct array update the simple
/// loop runs: of an array reached by a present path whose root needs no
/// type guard, by a member [`members::direct::update`] serves, or by `<<`
/// when `shovel`.
fn updatable(address: &Address, site: crate::bytecode::CallSite, shovel: bool) -> bool {
    matches!(address.value.0, Kind::Array(_))
        && matches!(address.target, address::Target::None)
        && address.object_binding().is_none()
        && !address.is_missing()
        && (shovel
            || matches!(
                site.method,
                Some(Method::Push | Method::Pop | Method::Shift | Method::Prepend | Method::Insert)
            ))
}

/// Updates the array the top address reaches by `name` with `args`, as the general
/// loop's update does, returning the call's result.
#[inline(never)]
fn update(
    ctx: &mut CallContext,
    storage: &mut Storage,
    recover: address::Recover,
    site: crate::bytecode::CallSite,
    name: &str,
    args: &[Value],
) -> Result<Value> {
    storage.addresses.apply_top_with(
        ctx,
        address::Bindings {
            recover,
            guard: None,
            locals: &mut storage.locals.data,
            globals: &mut storage.globals.data,
            bindings: &mut storage.bindings.buffer.data,
            namespaces: &mut storage.namespaces.data,
        },
        args,
        |ctx, receiver| match members::direct::update(ctx, site.method, name, receiver, args) {
            Some(result) => result,
            None => Err(crate::checked::internal(
                "the simple loop updates only arrays it serves",
            )),
        },
    )
}

/// Keeps loop-tail update machinery out of instruction dispatch, like `update`.
#[inline(never)]
fn append_loop_tail(
    ctx: &mut CallContext,
    storage: &mut Storage,
    recover: address::Recover,
    args: &[Value],
) -> Result<Value> {
    let remaining = storage.loops.top()?.remaining();
    storage.addresses.apply_top_with(
        ctx,
        address::Bindings {
            recover,
            guard: None,
            locals: &mut storage.locals.data,
            globals: &mut storage.globals.data,
            bindings: &mut storage.bindings.buffer.data,
            namespaces: &mut storage.namespaces.data,
        },
        args,
        |ctx, receiver| {
            receiver.push_loop(ctx, args, remaining)?;
            Ok(receiver.clone())
        },
    )
}

/// Assigns `value` through the top address, as the general loop's store does for
/// a root that needs no type guard.
#[inline(never)]
fn assign(
    ctx: &mut CallContext,
    storage: &mut Storage,
    recover: address::Recover,
    value: Value,
) -> Result<Value> {
    storage.addresses.assign_top(
        ctx,
        address::Bindings {
            recover,
            guard: None,
            locals: &mut storage.locals.data,
            globals: &mut storage.globals.data,
            bindings: &mut storage.bindings.buffer.data,
            namespaces: &mut storage.namespaces.data,
        },
        value,
    )
}

/// Collects the `count` topmost values into an array literal.
#[inline(never)]
fn array(ctx: &mut CallContext, stack: &mut Buffer<Value>, count: usize) -> Result<()> {
    let base = stack.data.len() - count;
    let mut values = Buffer::with_capacity(ctx, count)?;
    for value in stack.data.drain(base..) {
        ctx.charge(1)?;
        values.data.push(value);
    }
    let value = Value::from_array(ctx, values)?;
    stack.push(ctx, value)
}

/// Pushes the innermost loop's next element, or leaves the loop. Unless the
/// checker proved the elements `plain`, each is scanned for host methods.
#[inline(never)]
fn iterate(
    ctx: &mut CallContext,
    frame: &mut Frame,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    plain: bool,
) -> Result<()> {
    let state = storage.loops.top_mut()?;
    if let Some(value) = state.next_value(ctx)? {
        if !plain {
            crate::exports::check(ctx, &value)?;
        }
        stack.push(ctx, value)?;
    } else {
        frame.ip = state.end;
    }
    Ok(())
}

/// Pushes onto the operand stack, growing it out of line only when full.
#[inline(always)]
fn push(ctx: &mut CallContext, stack: &mut Buffer<Value>, value: Value) -> Result<()> {
    if stack.data.len() < stack.data.capacity() {
        stack.data.push(value);
        return Ok(());
    }
    stack.push(ctx, value)
}

/// Moves past the current instruction and charges its step, as dispatch does.
#[inline(always)]
fn step(ctx: &mut CallContext, frame: &mut Frame) -> Result<()> {
    frame.ip += 1;
    ctx.charge(1)
}

/// Moves past a local instruction and charges it, then charges each
/// enclosing frame its lookup walked through, as [`resolve_slot`] does,
/// returning the slot the local names; none, uncharged, when the lookup
/// needs more than slots, as in a namespace initializer.
#[inline(always)]
fn local(
    ctx: &mut CallContext,
    outer: &[Frame],
    function: &Function,
    frame: &mut Frame,
    storage: &Storage,
    local: usize,
    shadowed: bool,
) -> Result<Option<usize>> {
    let own = frame.local_base() + local;
    if storage.locals.at(own)?.is_some() {
        step(ctx, frame)?;
        return Ok(Some(own));
    }
    unbound(ctx, outer, function, frame, storage, local, shadowed)
}

/// [`local`] for a local its own slot does not bind yet. When root bindings
/// or host globals can take its place, only a capturing frame's bound slot
/// is found here.
#[inline(never)]
fn unbound(
    ctx: &mut CallContext,
    outer: &[Frame],
    function: &Function,
    frame: &mut Frame,
    storage: &Storage,
    local: usize,
    shadowed: bool,
) -> Result<Option<usize>> {
    let Some((slot, hops)) = target(outer, function, frame, storage, local)? else {
        return Ok(None);
    };
    if shadowed && storage.locals.at(slot)?.is_none() {
        return Ok(None);
    }
    step(ctx, frame)?;
    ctx.charge_each(hops)?;
    Ok(Some(slot))
}

/// [`local`] for a read that falls back to other names when no slot binds
/// the local: declines, uncharged, unless a capturing frame's slot does.
#[inline(never)]
fn bound(
    ctx: &mut CallContext,
    outer: &[Frame],
    function: &Function,
    frame: &mut Frame,
    storage: &Storage,
    local: usize,
) -> Result<Option<usize>> {
    let Some((slot, hops)) = target(outer, function, frame, storage, local)? else {
        return Ok(None);
    };
    if storage.locals.at(slot)?.is_none() {
        return Ok(None);
    }
    step(ctx, frame)?;
    ctx.charge_each(hops)?;
    Ok(Some(slot))
}

/// Finds the slot a local of the executing frame names, and how many
/// enclosing frames [`resolve_slot`] walks through to reach it: its own slot
/// once bound or when nothing captures it, or else the capturing frame's.
/// Returns none in a namespace initializer, whose unbound locals can name
/// the declaring frame's.
#[inline(always)]
fn target(
    outer: &[Frame],
    function: &Function,
    frame: &Frame,
    storage: &Storage,
    local: usize,
) -> Access<Option<(usize, u64)>> {
    let own = frame.local_base() + local;
    if storage.locals.at(own)?.is_some() {
        return Ok(Some((own, 0)));
    }
    if function.initializer {
        return Ok(None);
    }
    Ok(match function.capture(&frame.program, local) {
        None => Some((own, 0)),
        Some(capture) => Some(captured(outer, frame, storage, own, capture)?),
    })
}

/// Follows a captured local out through the frames that enclose the
/// executing one, as [`resolve_slot`] does: to the first binding slot, or
/// back to the executing frame's own slot when none binds it.
#[inline(never)]
fn captured(
    outer: &[Frame],
    frame: &Frame,
    storage: &Storage,
    own: usize,
    mut capture: crate::bytecode::Capture,
) -> Access<(usize, u64)> {
    let mut hops = 0;
    let mut current = frame;
    loop {
        for _ in 0..capture.hops() {
            hops += 1;
            current = outer.at(current
                .parent()
                .ok_or(violation("capture must have a parent frame"))?)?;
        }
        let slot = current.local_base() + capture.slot();
        if storage.locals.at(slot)?.is_some() {
            return Ok((slot, hops));
        }
        let function = current.program.functions.at(current.required_function()?)?;
        match function.capture(&current.program, capture.slot()) {
            Some(next) => capture = next,
            None => return Ok((own, hops)),
        }
    }
}

/// Clones a value, copying nil, booleans and numbers inline rather than
/// through the general clone.
#[inline(always)]
pub(super) fn copy(value: &Value) -> Value {
    match value.0 {
        Kind::Nil => Value::nil(),
        Kind::Bool(value) => Value::boolean(value),
        Kind::Int(value) => Value::int(value),
        Kind::Float(value) => Value::float(value),
        _ => value.clone(),
    }
}

/// Drops a value. Nil, booleans and numbers own no storage, so they are
/// forgotten rather than run through the general drop.
#[allow(
    clippy::mem_forget,
    clippy::disallowed_methods,
    reason = "the drop fast path: only kinds that own no storage are forgotten, so nothing leaks"
)]
#[inline(always)]
pub(super) fn discard(value: Value) {
    if matches!(
        value.0,
        Kind::Nil | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_)
    ) {
        std::mem::forget(value);
    }
}

/// Reports whether a popped condition is truthy, discarding it.
#[inline(always)]
fn truthy(value: Value) -> bool {
    let truthy = value.truthy();
    discard(value);
    truthy
}

/// Writes a local's slot, discarding the value it held.
#[inline(always)]
fn store(storage: &mut Storage, slot: usize, value: Value) -> Access<()> {
    if let Some(previous) = storage.locals.at_mut(slot)?.replace(value) {
        discard(previous);
    }
    Ok(())
}

/// Reports whether the left operand under the top of the stack is something
/// other than an instance, the only receiver whose class can define an
/// operator.
fn plain_operand(stack: &Buffer<Value>) -> bool {
    let [.., a, _] = stack.data.as_slice() else {
        return false;
    };
    !matches!(a.0, Kind::Instance(_))
}
