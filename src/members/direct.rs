//! Builtin members the compiler binds to a call whose receiver has one static
//! base type, so that the call skips dynamic dispatch's search by name.
//!
//! [`call`] runs such a member exactly as dynamic dispatch would, with the
//! same result and the same charges, when the receiver has the runtime kind
//! the member serves; otherwise it declines and the call dispatches
//! dynamically. A test compares it with dynamic dispatch for every member it
//! serves.

use crate::{
    CallContext, Result, Value,
    bytecode::Method,
    hash::Tag,
    iteration::{Iteration, MethodKind, Pool},
    ops,
    value::Kind,
};

/// A receiver's static base type, as the checker proves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Base {
    Hash,
    Array,
    String,
    Int,
    Float,
}

/// Whether a call of `method` with `count` arguments, and no block or
/// keywords, on a receiver of `base` is served directly.
pub(crate) fn serves(base: Base, method: Method, count: usize) -> bool {
    use Method::*;
    match base {
        Base::String => matches!(
            (method, count),
            (Length | Empty | ByteSize, 0) | (StartWith | EndWith | Include, 1)
        ),
        Base::Array => matches!(
            (method, count),
            (Length | Empty | First | Last | Sum, 0) | (Fetch | Include, 1) | (Join, 0 | 1)
        ),
        Base::Hash => matches!(
            (method, count),
            (Length | Empty | Keys | Values, 0) | (Fetch | Key | HasValue, 1)
        ),
        Base::Int => matches!((method, count), (Abs | Even | Odd, 0)),
        Base::Float => matches!((method, count), (Abs, 0)),
    }
}

/// Whether [`call`] serves `method` with `count` arguments on `receiver`:
/// its runtime kind must be one the member serves, which excludes an
/// arbitrary-precision integer, a host object, whose fields come before
/// hash members, and a rescued error or match data.
pub(crate) fn accepts(method: Method, receiver: &Value, count: usize) -> bool {
    let base = match &receiver.0 {
        Kind::Bytes(_) => Base::String,
        Kind::Array(_) => Base::Array,
        Kind::Hash(hash) if !hash.is_object() && hash.tag == Tag::None => Base::Hash,
        Kind::Int(_) => Base::Int,
        Kind::Float(_) => Base::Float,
        _ => return false,
    };
    serves(base, method, count)
}

/// Calls `method` on `receiver` as dynamic dispatch would when [`accepts`]
/// does, or returns `None`, having charged nothing, to leave the call to
/// dynamic dispatch.
pub(crate) fn call(
    ctx: &mut CallContext,
    method: Method,
    name: &str,
    receiver: &Value,
    args: &[Value],
) -> Result<Option<Value>> {
    if !accepts(method, receiver, args.len()) {
        return Ok(None);
    }
    if matches!(method, Method::Fetch) {
        return crate::collections::fetch(ctx, receiver, args).map(Some);
    }
    ops::method(ctx, method, name, receiver.clone(), args).map(Some)
}

/// Updates an array by `method` as dynamic dispatch would, returning the
/// updated array and the call's result, or gives the receiver back to leave
/// the call to dynamic dispatch when it is not an array or the member is not
/// one of the array updates served here.
pub(crate) fn update(
    ctx: &mut CallContext,
    method: Option<Method>,
    name: &str,
    receiver: &mut Value,
    args: &[Value],
) -> Option<Result<Value>> {
    use Method::*;
    match method {
        Some(method @ (Push | Pop | Shift | Prepend | Insert))
            if matches!(receiver.0, Kind::Array(_)) =>
        {
            Some(crate::mutate::call(ctx, method, name, receiver, args))
        }
        _ => None,
    }
}

/// Starts a block-driven iterator on `receiver` as dynamic dispatch would when
/// `receiver`'s runtime kind has no dynamic namespace, capability or export
/// overrides, or returns `None`, having charged nothing, to leave the call to
/// dynamic dispatch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_block(
    ctx: &mut CallContext,
    method: Option<MethodKind>,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: &[(Value, Value)],
    block_arity: usize,
    pool: Option<&mut Pool>,
) -> Result<Option<Iteration>> {
    let Some(method) = method else {
        return Ok(None);
    };
    let direct_receiver = match &receiver.0 {
        Kind::Array(_)
        | Kind::Range(_)
        | Kind::Int(_)
        | Kind::Big(_)
        | Kind::Bytes(_)
        | Kind::Regex(_) => true,
        Kind::Hash(hash) => !hash.is_object() && !hash.tag.protected() && !ctx.has_exports,
        _ => false,
    };
    if !direct_receiver {
        return Ok(None);
    }
    crate::iteration::start_method(
        ctx,
        Some(method),
        name,
        receiver,
        args,
        keywords,
        Some(block_arity),
        pool,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, bytecode::CallSite, iteration::Progress};

    fn context() -> CallContext {
        CallContext::new(CallOptions::default())
    }

    fn outcome(ctx: &CallContext, result: Result<Value>) -> String {
        let stats = ctx.stats();
        let result = match result {
            Ok(value) => format!("{value:?}"),
            Err(error) => format!("{:?} {}", error.kind, error.message),
        };
        format!(
            "{result} steps={} peak={}",
            stats.steps, stats.peak_memory_bytes
        )
    }

    /// Dispatches a call dynamically, as a member call without a block
    /// does: through iteration first for a member that can iterate.
    fn dynamic(
        ctx: &mut CallContext,
        method: Method,
        name: &str,
        receiver: &Value,
        args: &[Value],
    ) -> Result<Value> {
        let site = CallSite {
            name: 0,
            method: Some(method),
            iteration: MethodKind::parse(name),
            auto: false,
            scope: false,
        };
        if !crate::iteration::method(name) {
            let mut receiver = receiver.clone();
            return crate::members::call(ctx, site, name, &mut receiver, args);
        }
        assert!(crate::iteration::start(ctx, name, receiver, args, &[], None)?.is_none());
        // The arguments' own storage belongs to the calling instructions.
        let mut arguments = crate::arguments::Arguments::empty();
        arguments.positional = crate::budget::Buffer::untracked(args.to_vec());
        let mut receiver = receiver.clone();
        crate::members::call_keywords(ctx, site, name, &mut receiver, &arguments)
    }

    #[test]
    fn direct_members_match_dynamic_dispatch() {
        let text = |text: &str| Value::bytes(text);
        let texts = [text(""), text("héllo wörld"), text("abc")];
        let arrays = [
            Value::array(vec![]),
            Value::array(vec![Value::int(3), Value::int(1), Value::int(2)]),
            Value::array(vec![Value::int(i64::MAX), Value::int(1)]),
            Value::array(vec![Value::float(0.5), Value::int(2)]),
            Value::array(vec![text("a"), text("bc")]),
        ];
        let hashes = [
            Value::hash(vec![]),
            Value::hash(vec![
                (b"a".to_vec(), Value::int(1)),
                (b"b".to_vec(), Value::int(2)),
            ]),
        ];
        let numbers = [
            Value::int(-7),
            Value::int(i64::MIN),
            Value::int(8),
            Value::float(-2.5),
            Value::float(f64::NAN),
        ];
        let strings = || {
            vec![
                vec![text("")],
                vec![text("hé")],
                vec![text("ld")],
                vec![text("a")],
            ]
        };
        let ints = || {
            [0, 1, -1, 2, 9, i64::MIN]
                .into_iter()
                .map(|n| vec![Value::int(n)])
                .collect::<Vec<_>>()
        };
        let none = || vec![vec![]];
        let mut cases: Vec<(&Value, &str, Method, Vec<Vec<Value>>)> = Vec::new();
        for receiver in &texts {
            cases.push((receiver, "length", Method::Length, none()));
            cases.push((receiver, "empty?", Method::Empty, none()));
            cases.push((receiver, "bytesize", Method::ByteSize, none()));
            cases.push((receiver, "start_with?", Method::StartWith, strings()));
            cases.push((receiver, "end_with?", Method::EndWith, strings()));
            cases.push((receiver, "include?", Method::Include, strings()));
        }
        for receiver in &arrays {
            cases.push((receiver, "length", Method::Length, none()));
            cases.push((receiver, "empty?", Method::Empty, none()));
            cases.push((receiver, "first", Method::First, none()));
            cases.push((receiver, "last", Method::Last, none()));
            cases.push((receiver, "fetch", Method::Fetch, ints()));
            let mut members = ints();
            members.extend(strings());
            cases.push((receiver, "include?", Method::Include, members));
            let mut separators = strings();
            separators.push(vec![]);
            cases.push((receiver, "join", Method::Join, separators));
            if receiver
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item.as_float().is_some())
            {
                cases.push((receiver, "sum", Method::Sum, none()));
            }
        }
        for receiver in &hashes {
            cases.push((receiver, "length", Method::Length, none()));
            cases.push((receiver, "empty?", Method::Empty, none()));
            cases.push((receiver, "keys", Method::Keys, none()));
            cases.push((receiver, "values", Method::Values, none()));
            cases.push((receiver, "fetch", Method::Fetch, strings()));
            cases.push((receiver, "key?", Method::Key, strings()));
            cases.push((receiver, "value?", Method::HasValue, ints()));
        }
        for receiver in &numbers {
            cases.push((receiver, "abs", Method::Abs, none()));
            if receiver.is_integer() {
                cases.push((receiver, "even?", Method::Even, none()));
                cases.push((receiver, "odd?", Method::Odd, none()));
            }
        }
        let mut served = 0;
        for (receiver, name, method, arguments) in cases {
            for args in &arguments {
                let mut direct = context();
                let Some(result) = call(&mut direct, method, name, receiver, args).transpose()
                else {
                    continue;
                };
                served += 1;
                let mut dynamic_context = context();
                let expected = dynamic(&mut dynamic_context, method, name, receiver, args);
                assert_eq!(
                    outcome(&direct, result),
                    outcome(&dynamic_context, expected),
                    "{name} on {receiver:?} with {args:?}"
                );
            }
        }
        assert!(served > 100, "served {served}");
    }

    #[test]
    fn direct_updates_match_dynamic_dispatch() {
        let arrays = [
            Value::array(vec![]),
            Value::array(vec![Value::int(3), Value::int(1)]),
            Value::array(vec![Value::bytes("a"), Value::array(vec![])]),
        ];
        let arguments = [
            vec![],
            vec![Value::int(7)],
            vec![Value::int(1), Value::int(2)],
            vec![Value::int(0), Value::bytes("x")],
            vec![Value::int(-1), Value::int(4)],
            vec![Value::int(9), Value::int(4)],
            vec![Value::bytes("x")],
        ];
        let describe = |ctx: &CallContext, updated: Value, result: Result<Value>| {
            outcome(
                ctx,
                result.map(|result| Value::array(vec![updated, result])),
            )
        };
        for receiver in &arrays {
            for (name, method) in [
                ("push", Method::Push),
                ("pop", Method::Pop),
                ("shift", Method::Shift),
                ("prepend", Method::Prepend),
                ("insert", Method::Insert),
            ] {
                for args in &arguments {
                    let mut direct = context();
                    let mut direct_receiver = receiver.clone();
                    let Some(result) =
                        update(&mut direct, Some(method), name, &mut direct_receiver, args)
                    else {
                        panic!("{name} on an array is served");
                    };
                    let site = CallSite {
                        name: 0,
                        method: Some(method),
                        iteration: None,
                        auto: false,
                        scope: false,
                    };
                    let mut dynamic = context();
                    let mut dynamic_receiver = receiver.clone();
                    let expected =
                        crate::members::call(&mut dynamic, site, name, &mut dynamic_receiver, args);
                    assert_eq!(
                        describe(&direct, direct_receiver, result),
                        describe(&dynamic, dynamic_receiver, expected),
                        "{name} on {receiver:?} with {args:?}"
                    );
                }
            }
        }
        let mut ctx = context();
        let mut bytes = Value::bytes("a");
        assert!(update(&mut ctx, Some(Method::Push), "push", &mut bytes, &[]).is_none());
        let mut empty = Value::array(vec![]);
        assert!(update(&mut ctx, Some(Method::Clear), "clear", &mut empty, &[]).is_none());
    }

    fn drain_iteration(
        ctx: &mut CallContext,
        pool: &mut Pool,
        mut iteration: Iteration,
    ) -> Result<Value> {
        let mut returned = None;
        loop {
            let progress = match &mut iteration {
                Iteration::Pooled => pool.last_mut().unwrap().advance(ctx, returned)?,
                other => other.advance(ctx, returned)?,
            };
            match progress {
                Progress::Yield(args, count) => {
                    returned = Some(if count == 2 {
                        Value::array(vec![args[0].clone(), args[1].clone()])
                    } else {
                        args[0].clone()
                    });
                }
                Progress::Done(value) => return Ok(value),
            }
        }
    }

    #[test]
    fn direct_block_iterators_match_dynamic_dispatch() {
        let receivers = [
            Value::array(vec![]),
            Value::array(vec![Value::int(3), Value::int(0), Value::boolean(false)]),
            Value::range(Some(1), Some(4), false),
            Value::range(Some(4), Some(1), true),
            Value::range(None, Some(3), false),
            Value::int(0),
            Value::int(3),
            Value::int(-2),
            Value::bytes("a\nb"),
            Value::regex(b"a", "").unwrap(),
            Value::hash(vec![
                (b"a".to_vec(), Value::int(1)),
                (b"b".to_vec(), Value::int(2)),
            ]),
        ];
        let arg_sets = [
            vec![],
            vec![Value::int(2)],
            vec![Value::int(0)],
            vec![Value::int(-1)],
            vec![Value::int(5), Value::int(2)],
            vec![Value::int(5), Value::int(0)],
            vec![Value::bytes("a")],
            vec![Value::hash(vec![(b"a".to_vec(), Value::int(9))])],
        ];
        let methods = [
            "each",
            "each_with_index",
            "map",
            "map_with_index",
            "select",
            "reject",
            "reduce",
            "times",
            "upto",
            "downto",
            "step",
            "flat_map",
            "filter_map",
            "partition",
            "each_slice",
            "chunk",
            "sort_by",
            "min_by",
            "each_char",
            "each_line",
            "scan",
            "sub",
            "gsub",
            "merge",
            "deep_transform_keys",
        ];
        let mut served = 0;
        for pooled in [true, false] {
            for receiver in &receivers {
                for name in methods {
                    let kind = MethodKind::parse(name)
                        .or_else(|| (name == "chunk").then_some(MethodKind::Chunk));
                    for args in &arg_sets {
                        for keywords in [false, true] {
                            let kw = if keywords {
                                vec![(Value::symbol("k"), Value::int(1))]
                            } else {
                                vec![]
                            };
                            let mut direct_ctx = context();
                            let mut direct_pool = Pool::empty();
                            let direct_started = start_block(
                                &mut direct_ctx,
                                kind,
                                name,
                                receiver,
                                args,
                                &kw,
                                1,
                                pooled.then_some(&mut direct_pool),
                            );
                            let direct_result = match direct_started {
                                Ok(Some(iteration)) => {
                                    served += 1;
                                    drain_iteration(&mut direct_ctx, &mut direct_pool, iteration)
                                }
                                Ok(None) => {
                                    assert_eq!(direct_ctx.stats().steps, 0);
                                    assert_eq!(direct_ctx.stats().peak_memory_bytes, 0);
                                    continue;
                                }
                                Err(error) => {
                                    served += 1;
                                    Err(error)
                                }
                            };
                            direct_pool.truncate(0);

                            let mut dynamic_ctx = context();
                            let mut dynamic_pool = Pool::empty();
                            let dynamic_result = crate::iteration::start_pooled(
                                &mut dynamic_ctx,
                                name,
                                receiver,
                                args,
                                &kw,
                                Some(1),
                                pooled.then_some(&mut dynamic_pool),
                            )
                            .and_then(|opt| {
                                drain_iteration(
                                    &mut dynamic_ctx,
                                    &mut dynamic_pool,
                                    opt.expect("dynamic dispatch must start served iterator"),
                                )
                            });
                            dynamic_pool.truncate(0);

                            assert_eq!(
                                outcome(&direct_ctx, direct_result),
                                outcome(&dynamic_ctx, dynamic_result),
                                "{name} pooled={pooled} keywords={keywords} on {receiver:?} with {args:?}"
                            );
                        }
                    }
                }
            }
        }
        assert!(served > 500, "served {served}");
    }
}
