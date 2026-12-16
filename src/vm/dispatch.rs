use super::*;
use crate::bytecode::CallSite;

pub(super) struct Call<'a> {
    pub site: CallSite,
    pub name: &'a str,
    pub mutating: bool,
    pub args: Arguments,
    pub access: namespaces::Access,
    /// Whether the checker proved plain what an iterating call yields to
    /// its block, and its result (see [`Frame::plain_yields`]).
    pub plain_yields: bool,
    pub plain_result: bool,
}

pub(super) fn member(
    program: &Program,
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    call: Call<'_>,
) -> Result<()> {
    if !call.mutating
        && !call.site.scope
        && let Some(block) = call.args.block
        && call.site.iteration.is_some()
    {
        let arity = frames
            .at(block.parent())?
            .program
            .functions
            .at(block.function())?
            .block_arity as usize;
        if let Some(iteration) = members::direct::start_block(
            ctx,
            call.site.iteration,
            call.name,
            stack.top()?,
            &call.args.positional.data,
            &call.args.keywords.buffer.data,
            arity,
            Some(&mut storage.iteration_pool),
        )? {
            stack.data.pop();
            enter_iteration(
                program,
                ctx,
                frames,
                storage,
                stack.data.len(),
                call.args,
                iteration,
            )?;
            let frame = frames.top_mut()?;
            frame.plain_yields = call.plain_yields;
            frame.plain_result = call.plain_result;
            return Ok(());
        }
    }
    let receiver = if call.mutating {
        &storage.addresses.top()?.value
    } else {
        stack.top()?
    };
    let selected = if matches!(receiver.0, Kind::Namespace(_) | Kind::Instance(_)) {
        let receiver = receiver.clone();
        let selected =
            namespaces::member(ctx, storage, &receiver, call.site, call.name, call.access)?;
        // `as` casts any value, so a namespace without its own `as` still answers it.
        if matches!(selected, namespaces::Member::Missing) && call.name != "as" {
            namespaces::fallback(ctx, storage, &receiver, call.name, call.access.implicit)?;
        }
        selected
    } else {
        namespaces::Member::Missing
    };
    invoke(program, ctx, frames, storage, stack, call, selected)
}

fn invoke(
    program: &Program,
    ctx: &mut CallContext,
    frames: &mut Buffer<Frame>,
    storage: &mut Storage,
    stack: &mut Buffer<Value>,
    call: Call<'_>,
    selected: namespaces::Member,
) -> Result<()> {
    let Call {
        site,
        name,
        mutating,
        args,
        access: _,
        plain_yields,
        plain_result,
    } = call;
    if name == "as"
        && !site.scope
        && !mutating
        && args.target.is_none()
        && matches!(selected, namespaces::Member::Missing)
        && !members::introspection::field_named(ctx, name, stack.top()?)?
    {
        let receiver = stack.pop()?;
        let value = cast(program, ctx, frames, storage, receiver, &args)?;
        stack.push(ctx, value)?;
        return Ok(());
    }
    let receiver = if mutating {
        &storage.addresses.top()?.value
    } else {
        stack.top()?
    };
    let method = if mutating {
        match &storage.addresses.top()?.target {
            address::Target::Capability(method) => Some(method.clone()),
            _ => None,
        }
    } else {
        None
    };
    let method = match method {
        Some(method) => Some(method),
        None => capabilities::member(ctx, site, name, receiver)?.map(|method| {
            crate::capability::SelectedMethod {
                method,
                receiver: receiver.clone(),
            }
        }),
    };
    if let Some(method) = method {
        let value = capabilities::call_on(
            ctx,
            storage,
            &method.method,
            Some(&method.receiver),
            &args.positional.data,
            &args.keywords.buffer.data,
            args.block,
            site.auto,
        )?;
        if mutating {
            storage.addresses.discard()?;
        } else {
            stack.data.pop();
        }
        value.finish(program, ctx, frames, storage, stack, ReturnTo::Stack)?;
        return Ok(());
    }
    let retained = if mutating {
        match &storage.addresses.top()?.target {
            address::Target::Exported(function) => Some(function.clone()),
            _ => None,
        }
    } else {
        None
    };
    let function = if retained.is_some() {
        retained
    } else {
        crate::exports::member(ctx, site, name, receiver)?
    };
    if let Some(function) = function {
        if site.auto && site.scope {
            return Err(function.value_error());
        }
        if mutating {
            storage.addresses.discard()?;
        } else {
            stack.data.pop();
        }
        return requires::invoke(
            ctx,
            frames,
            storage,
            &function,
            args,
            site.auto,
            stack.data.len(),
        );
    }
    match selected {
        namespaces::Member::Function(function) => {
            if mutating {
                storage.addresses.discard()?;
            } else {
                stack.data.pop();
            }
            enter_arguments(
                program,
                ctx,
                frames,
                storage,
                function,
                args,
                stack.data.len(),
            )?;
            return Ok(());
        }
        namespaces::Member::Value(value) => {
            let receiver = receiver.clone();
            let value = capabilities::field_on(
                ctx,
                storage,
                site,
                Some(&receiver),
                value,
                &args.positional.data,
                &args.keywords.buffer.data,
                args.block,
            )?;
            if mutating {
                storage.addresses.discard()?;
            } else {
                stack.data.pop();
            }
            value.finish(program, ctx, frames, storage, stack, ReturnTo::Stack)?;
            return Ok(());
        }
        namespaces::Member::IsType(receiver) => {
            let value = type_predicate(program, ctx, frames, storage, &receiver, &args)?;
            if mutating {
                storage.addresses.discard()?;
            } else {
                stack.data.pop();
            }
            stack.push(ctx, value)?;
            return Ok(());
        }
        namespaces::Member::Missing => {}
    }
    if name == "is_type?" && members::introspection::applicable(ctx, site, name, stack.top()?)? {
        let receiver = stack.pop()?;
        let value = type_predicate(program, ctx, frames, storage, &receiver, &args)?;
        stack.push(ctx, value)?;
        return Ok(());
    }
    if !mutating
        && is_parse_as(ctx, site, name, stack.top()?)?
        && args.keywords.buffer.data.is_empty()
        && args.block.is_none()
    {
        let value = parse_as(program, ctx, frames, storage, &args.positional.data)?;
        stack.data.pop();
        stack.push(ctx, value)?;
        return Ok(());
    }
    let receiver = if mutating {
        &storage.addresses.top()?.value
    } else {
        stack.top()?
    };
    if mutating {
        storage.addresses.top()?.check_writable()?;
    }
    let arity = match args.block {
        Some(block) => Some(
            frames
                .at(block.parent())?
                .program
                .functions
                .at(block.function())?
                .block_arity as usize,
        ),
        None => None,
    };
    let driver = if members::exported(ctx, site, name, receiver)? {
        None
    } else {
        iteration::start_method(
            ctx,
            site.iteration,
            name,
            receiver,
            &args.positional.data,
            &args.keywords.buffer.data,
            arity,
            Some(&mut storage.iteration_pool),
        )?
    };
    if let Some(iteration) = driver {
        if !mutating {
            stack.data.pop();
        }
        enter_iteration(
            program,
            ctx,
            frames,
            storage,
            stack.data.len(),
            args,
            iteration,
        )?;
        let frame = frames.top_mut()?;
        frame.plain_yields = plain_yields;
        frame.plain_result = plain_result;
        if mutating {
            let frame = frames.top_mut()?;
            frame.mutating = true;
            // The native frame owns this address, including on nonlocal exits.
            frame.address_base -= 1;
        }
        return Ok(());
    }
    let value = if mutating {
        let binding = top_object_binding(storage)?;
        let guard_program =
            programs::address_object(ctx, storage, binding.as_ref().map(|(i, _, _)| i))?;
        let guard = address_guard(
            guard_program.as_deref(),
            ctx,
            frames,
            storage,
            binding.as_ref(),
        )?;
        storage.addresses.apply_top_with(
            ctx,
            address::Bindings {
                recover: handlers::recover(&frames.data, &storage.handlers.data),
                guard,
                locals: &mut storage.locals.data,
                globals: &mut storage.globals.data,
                bindings: &mut storage.bindings.buffer.data,
                namespaces: &mut storage.namespaces.data,
            },
            &args.positional.data,
            |ctx, receiver| members::call_keywords(ctx, site, name, receiver, &args),
        )?
    } else {
        let mut receiver = stack.pop()?;
        members::call_keywords(ctx, site, name, &mut receiver, &args)?
    };
    stack.push(ctx, value)?;
    Ok(())
}

/// `value.as(T)`: checks the value against a type literal as a typed
/// parameter does, raising the same boundary error on a mismatch.
fn cast(
    program: &Program,
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &mut Storage,
    receiver: Value,
    args: &Arguments,
) -> Result<Value> {
    if !args.keywords.buffer.data.is_empty() || args.block.is_some() {
        let shape = if args.block.is_some() {
            "a block"
        } else {
            "keyword arguments"
        };
        return Err(Error::argument(format!("as does not take {shape}")));
    }
    let [literal] = args.positional.data.as_slice() else {
        return Err(Error::argument("as expects exactly one type"));
    };
    // A class or enum names its own type.
    let nominal = match &literal.0 {
        Kind::Enum(enumeration) => Some(enumeration.definition.name.clone()),
        Kind::Namespace(class) => Some(class.definition.name.clone()),
        _ => None,
    };
    if let Some(name) = nominal {
        let ty = crate::types::Type {
            name: name.to_string(),
            kind: crate::types::TypeKind::Named,
            nullable: false,
        };
        let literal = literal.clone();
        return crate::types::prepare(ctx, &ty, |_, _| Ok(literal.clone()))?.normalize_with(
            ctx,
            receiver,
            crate::types::Context::Cast,
        );
    }
    let Kind::Shape(shape) = &literal.0 else {
        return Err(Error::new(
            ErrorKind::Type,
            "as expects a type, as in value.as(int)",
        ));
    };
    let lexical = lexical_scope(ctx, frames)?;
    let mut failed = None;
    let prepared = crate::types::prepare(ctx, &shape.definition.ty, |ctx, name| {
        resolve_type(program, ctx, frames, storage, lexical, name, false).inspect_err(|_| {
            failed = Some(name.to_owned());
        })
    });
    let prepared = match (prepared, failed) {
        (Err(error), Some(name)) => {
            return Err(crate::types::host_resolution(
                ctx,
                crate::types::Context::Cast,
                &name,
                error,
            )?);
        }
        (prepared, _) => prepared?,
    };
    prepared.normalize_with(ctx, receiver, crate::types::Context::Cast)
}

/// Whether `receiver.name(...)` calls `JSON.parse_as`.
pub(super) fn is_parse_as(
    ctx: &mut CallContext,
    site: CallSite,
    name: &str,
    receiver: &Value,
) -> Result<bool> {
    if name != "parse_as" || site.auto || !matches!(receiver.0, Kind::Hash(_)) {
        return Ok(false);
    }
    Ok(matches!(
        members::field(ctx, site, name, receiver)?,
        Some(Value(Kind::Builtin(crate::builtin::Builtin::JsonParseAs)))
    ))
}

/// `JSON.parse_as(text, T)`, resolving the classes and enums a type literal
/// names in the caller's scope, as `as` does.
pub(super) fn parse_as(
    program: &Program,
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &mut Storage,
    args: &[Value],
) -> Result<Value> {
    let lexical = lexical_scope(ctx, frames)?;
    let mut failed = None;
    let result = crate::builtin::parse_as(ctx, args, |ctx, name| {
        resolve_type(program, ctx, frames, storage, lexical, name, false).inspect_err(|_| {
            failed = Some(name.to_owned());
        })
    });
    match (result, failed) {
        (Err(error), Some(name)) => Err(crate::types::host_resolution(
            ctx,
            crate::types::Context::Json,
            &name,
            error,
        )?),
        (result, _) => result,
    }
}

pub(super) fn type_predicate(
    program: &Program,
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
    storage: &mut Storage,
    receiver: &Value,
    args: &Arguments,
) -> Result<Value> {
    let atom = members::introspection::type_atom(
        ctx,
        &args.positional.data,
        !args.keywords.buffer.data.is_empty(),
        args.block.is_some(),
    )?;
    let resolved = if atom.nominal {
        let lexical = lexical_scope(ctx, frames)?;
        match resolve_type(program, ctx, frames, storage, lexical, atom.name, true) {
            Ok(value) => Some(value),
            Err(error) if error.kind == ErrorKind::Type => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    atom.matches(ctx, receiver, resolved.as_ref())
        .map(Value::boolean)
}

pub(super) fn lexical_scope(
    ctx: &mut CallContext,
    frames: &Buffer<Frame>,
) -> Result<Option<usize>> {
    for (index, frame) in frames.data.iter().enumerate().rev() {
        ctx.charge(1)?;
        if frame.function().is_some() {
            return Ok(Some(index));
        }
    }
    Ok(None)
}
