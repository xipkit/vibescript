//! Builtin members the compiler binds to a call whose receiver has one static
//! base type, so that the call skips dynamic dispatch's search by name.
//!
//! Each site guards the receiver before executing the same operation as
//! dynamic dispatch. A guard miss leaves the operands and budget untouched.

use crate::{
    CallContext, Result, Value,
    bytecode::{CallSite, Method},
    combinatorics, duration,
    hash::Tag,
    iteration::{Iteration, MethodKind, Pool},
    numeric, ops, regex, text,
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

/// A bound member carries the runtime guard and the operation to run. The
/// interned spelling is still needed for diagnostics and dynamic fallback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Site {
    pub name: u32,
    base: Base,
    builtin: Builtin,
    auto: bool,
}

#[derive(Clone, Copy, Debug)]
enum Builtin {
    Standard(Method),
    Numeric(numeric::Member),
    Duration(duration::Unit),
    Basic(text::basic::Member),
    Case(text::case::Member),
    Charset(text::charset::Operation),
    Transform(text::transform::Member),
    Inspect,
    Template,
    Match,
    MatchPredicate,
    Scan,
    Substitute,
    Union,
    Difference,
    Combinatorics(combinatorics::Member),
}

/// Binds a positional call without a block. Calls that run an iterator
/// still need its frame, even when no block was passed.
pub(crate) fn bind(base: Base, site: CallSite, name: &str, count: usize) -> Option<Site> {
    let builtin = match (site.method, name, count) {
        (Some(method), _, _) if serves(base, method, count) => Builtin::Standard(method),
        (_, "inspect", 0) => Builtin::Inspect,
        _ => match base {
            Base::Int | Base::Float => number(name, base == Base::Int, site.auto, count)?,
            Base::String => string(name, count)?,
            Base::Array => array(name, count)?,
            Base::Hash => return None,
        },
    };
    Some(Site {
        name: site.name,
        base,
        builtin,
        auto: site.auto,
    })
}

fn number(name: &str, integer: bool, auto: bool, count: usize) -> Option<Builtin> {
    use numeric::Member::*;
    if integer
        && auto
        && count == 0
        && let Some(unit) = duration::Unit::parse(name)
    {
        return Some(Builtin::Duration(unit));
    }
    let member = numeric::Member::parse(name, integer)?;
    let valid = match member {
        Zero | Positive | Negative | Nonzero | Nan | Infinite | Finite | Succ | Pred => count == 0,
        Round | Floor | Ceil => count <= 1,
        Div | Divmod | Fdiv | Remainder => count == 1,
        Clamp => matches!(count, 1 | 2),
        Between => count == 2,
    };
    valid.then_some(Builtin::Numeric(member))
}

fn array(name: &str, count: usize) -> Option<Builtin> {
    Some(match name {
        "union" => Builtin::Union,
        "difference" => Builtin::Difference,
        _ => {
            use combinatorics::Member::*;
            let member = combinatorics::Member::parse(name)?;
            let valid = match member {
                Sample | Rotate | Permutation => count <= 1,
                Shuffle => count == 0,
                Product => true,
                Combination | RepeatedCombination | RepeatedPermutation => count == 1,
            };
            valid.then_some(Builtin::Combinatorics(member))?
        }
    })
}

fn string(name: &str, count: usize) -> Option<Builtin> {
    if let Some(member) = text::basic::Member::parse(name) {
        use text::basic::Member::*;
        let valid = match member {
            Concat => true,
            Index | Rindex => matches!(count, 1 | 2),
            Hex | Oct | ToSymbol | ToString | ToInt | ToFloat => count == 0,
            Clamp | Between => count == 2,
        };
        return valid.then_some(Builtin::Basic(member));
    }
    if let Some(member) = text::case::Member::parse(name) {
        use text::case::Member::*;
        let valid = match member {
            Compare | Equal => count == 1,
            Upper | Lower | Capitalize | Swap => count <= 1,
        };
        return valid.then_some(Builtin::Case(member));
    }
    if let Some(operation) = text::charset::Operation::parse(name) {
        use text::charset::Operation::*;
        let valid = match operation {
            Count | Delete => count > 0,
            Translate => count == 2,
            Squeeze => true,
        };
        return valid.then_some(Builtin::Charset(operation));
    }
    if let Some(member) = text::transform::Member::parse(name) {
        use text::transform::Member::*;
        let valid = match member {
            Center | Left | Right => matches!(count, 1 | 2),
            Partition | Rpartition | DeletePrefix | DeleteSuffix => count == 1,
            Chomp => count <= 1,
            Strip | Lstrip | Rstrip | Squish | Chop | ReverseBang => count == 0,
        };
        return valid.then_some(Builtin::Transform(member));
    }
    Some(match (name, count) {
        ("template", 1) => Builtin::Template,
        ("match?", 1 | 2) => Builtin::MatchPredicate,
        ("match", 1 | 2) => Builtin::Match,
        ("scan", 1) => Builtin::Scan,
        (_, 2) if regex::substitute::method(name) => Builtin::Substitute,
        _ => return None,
    })
}

fn serves(base: Base, method: Method, count: usize) -> bool {
    use Method::*;
    if matches!((method, count), (Dup, 0)) {
        return true;
    }
    match base {
        Base::String => matches!(
            (method, count),
            (
                Length
                    | Empty
                    | ByteSize
                    | Ord
                    | Chr
                    | Bytes
                    | Chars
                    | Lines
                    | Codepoints
                    | Reverse,
                0
            ) | (StartWith | EndWith, 1..)
                | (Include | GetByte, 1)
                | (Slice | ByteSlice, 1 | 2)
                | (Split, 0..=2)
        ),
        Base::Array => matches!(
            (method, count),
            (
                Length | Empty | Sum | Reverse | Compact | Uniq | Transpose | ToHash | ToString,
                0
            ) | (Drop | Chunk | Window | Include, 1)
                | (Fetch | Index | Rindex, 1 | 2)
                | (First | Last | Flatten | Join, 0 | 1)
                | (Dig, 1..)
                | (Zip | ValuesAt, _)
        ),
        Base::Hash => matches!(
            (method, count),
            (Length | Empty | Keys | Values | Compact | ToArray, 0)
                | (Key | HasValue | RemapKeys, 1)
                | (Fetch, 1 | 2)
                | (Flatten, 0 | 1)
                | (ValuesAt | Slice | Except, _)
                | (Dig, 1..)
        ),
        Base::Int | Base::Float => {
            matches!((method, count), (Abs | ToString | ToInt | ToFloat, 0))
                || (base == Base::Int && matches!((method, count), (Even | Odd, 0)))
        }
    }
}

impl Site {
    /// The original direct forms incur no argument-list steps, and only
    /// hash calls have a preparation step. Keep their metering unchanged.
    pub(crate) fn compact(self, count: usize) -> bool {
        use Method::*;
        let Builtin::Standard(method) = self.builtin else {
            return false;
        };
        matches!(
            (method, count),
            (
                Length | Empty | ByteSize | First | Last | Sum | Keys | Values | Abs | Even | Odd,
                0
            ) | (StartWith | EndWith | Include | Fetch | Key | HasValue, 1)
                | (Join, 0 | 1)
        )
    }

    /// Whether the receiver can safely bypass dispatch, including field
    /// overrides on host objects and protected records.
    pub(crate) fn accepts(self, receiver: &Value) -> bool {
        match (self.base, &receiver.0) {
            (Base::String, Kind::Bytes(_))
            | (Base::Array, Kind::Array(_))
            | (Base::Int, Kind::Int(_))
            | (Base::Float, Kind::Float(_)) => true,
            (Base::Hash, Kind::Hash(hash)) => !hash.is_object() && hash.tag == Tag::None,
            _ => false,
        }
    }

    /// Whether this call can be fused with an array field read.
    pub(crate) fn fetch(self) -> bool {
        matches!(self.builtin, Builtin::Standard(Method::Fetch))
    }

    /// Recovers the ordinary call site only when the runtime guard fails.
    pub(crate) fn dynamic(self, name: &str) -> CallSite {
        CallSite {
            name: self.name,
            method: Method::parse(name),
            iteration: MethodKind::parse(name),
            auto: self.auto,
            scope: false,
        }
    }

    /// Replaces the guarded receiver with the result. Fetch needs no
    /// spelling, even to report an error.
    #[inline]
    pub(crate) fn call<'a>(
        self,
        ctx: &mut CallContext,
        operands: &mut [Value],
        name: impl FnOnce() -> crate::checked::Access<&'a str>,
    ) -> Result<()> {
        let (receiver, args) = operands
            .split_first_mut()
            .ok_or(crate::checked::violation("direct receiver expected"))?;
        *receiver = if self.fetch() {
            // Only the two-argument form used to go through the iterator's
            // index check, which rejects bad indexes before charging a lookup.
            if self.base == Base::Array && args.len() == 2 {
                crate::iteration::check_array_fetch(args)?;
            }
            crate::collections::fetch(ctx, receiver, args)?
        } else {
            self.invoke(ctx, name()?, receiver, args)?
        };
        Ok(())
    }

    #[inline(never)]
    fn invoke(
        self,
        ctx: &mut CallContext,
        name: &str,
        receiver: &mut Value,
        args: &[Value],
    ) -> Result<Value> {
        match self.builtin {
            Builtin::Duration(unit) => unit.duration(receiver),
            Builtin::Standard(method) => ops::method(ctx, method, name, receiver.clone(), args),
            Builtin::Numeric(member) => numeric::method(ctx, member, receiver, args),
            Builtin::Basic(member) => {
                text::basic::method(ctx, member, name, receiver, args, false, false)
            }
            Builtin::Case(member) => text::case::method(ctx, member, name, receiver, args),
            Builtin::Charset(operation) => {
                text::charset::method(ctx, operation, name, receiver, args, false, false)
            }
            Builtin::Transform(member) => {
                text::transform::method(ctx, member, name, receiver, args, false)
            }
            Builtin::Inspect if matches!(self.base, Base::Int | Base::Float) => {
                ops::to_string(ctx, receiver)
            }
            Builtin::Inspect => text::inspect::inspect(ctx, receiver),
            Builtin::Template => text::template::method(ctx, receiver, args, &[]),
            Builtin::MatchPredicate => regex::match_predicate(ctx, receiver, args, false),
            Builtin::Match | Builtin::Scan => regex::operations::search(
                ctx,
                matches!(self.builtin, Builtin::Match),
                receiver,
                args,
                false,
            ),
            Builtin::Substitute => regex::substitute::replace(ctx, name, receiver, args, &[]),
            Builtin::Union | Builtin::Difference | Builtin::Combinatorics(_) => {
                let array = receiver
                    .as_array()
                    .ok_or(crate::checked::violation("array receiver expected"))?;
                if let Builtin::Combinatorics(member) = self.builtin {
                    combinatorics::method(ctx, member, array, args, false, false)
                } else {
                    crate::sets::method(
                        ctx,
                        matches!(self.builtin, Builtin::Union),
                        array,
                        args,
                        false,
                    )
                }
            }
        }
    }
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
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.random_source = Some(std::sync::Arc::new(|_, output| {
            output.fill(0);
            Ok(output.len())
        }));
        ctx
    }

    fn outcome(ctx: &CallContext, result: Result<Value>) -> String {
        let stats = ctx.stats();
        let result = match result {
            Ok(value) => format!("{value:?}"),
            Err(error) => format!("{:?} {}", error.kind, error.message),
        };
        format!(
            "{result} steps={} peak={} retained={}",
            stats.steps, stats.peak_memory_bytes, stats.retained_memory_bytes
        )
    }

    /// Dispatches a call dynamically, as a member call without a block
    /// does: through iteration first for a member that can iterate.
    fn dynamic(
        ctx: &mut CallContext,
        site: CallSite,
        name: &str,
        receiver: &Value,
        args: &[Value],
    ) -> Result<Value> {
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
        use crate::members::names::candidates;
        let text = Value::bytes;
        let int = Value::int;
        let array = Value::array(vec![int(3), int(1), int(2)]);
        let hash = Value::hash(vec![(b"a".to_vec(), int(1)), (b"b".to_vec(), int(2))]);
        let arguments = [
            vec![],
            vec![int(0)],
            vec![int(1)],
            vec![int(-1)],
            vec![int(2)],
            vec![int(9)],
            vec![int(i64::MIN)],
            vec![Value::float(1.5)],
            vec![text("")],
            vec![text("hé")],
            vec![text("ld")],
            vec![text("a")],
            vec![Value::symbol("ascii")],
            vec![Value::symbol("fold")],
            vec![Value::range(Some(1), Some(3), false)],
            vec![Value::range(Some(1), Some(3), true)],
            vec![array.clone()],
            vec![hash.clone()],
            vec![int(0), int(2)],
            vec![int(-1), int(0)],
            vec![int(8), int(1)],
            vec![Value::nil(), int(0)],
            vec![Value::float(1.5), int(2)],
            vec![text("a"), int(9)],
            vec![text("z"), int(9)],
            vec![text("a"), text("z")],
            vec![text("a"), text("b"), text("c")],
        ];
        for (base, names, receivers) in [
            (
                Base::String,
                candidates::STRING,
                vec![text(""), text("héllo wörld"), text("abc")],
            ),
            (
                Base::Array,
                candidates::ARRAY,
                vec![
                    Value::array(vec![]),
                    array,
                    Value::array(vec![int(i64::MAX), int(1)]),
                    Value::array(vec![Value::float(0.5), int(2)]),
                    Value::array(vec![text("a"), text("bc")]),
                ],
            ),
            (
                Base::Hash,
                candidates::HASH,
                vec![Value::hash(vec![]), hash],
            ),
            (
                Base::Int,
                candidates::INT,
                vec![int(-7), int(i64::MIN), int(8), int(0)],
            ),
            (
                Base::Float,
                candidates::FLOAT,
                vec![
                    Value::float(-2.5),
                    Value::float(f64::NAN),
                    Value::float(f64::INFINITY),
                ],
            ),
        ] {
            for &name in names.iter().chain(["dup"].iter()) {
                if crate::bytecode::mutating_member(name) {
                    continue;
                }
                let site = CallSite {
                    name: 0,
                    method: Method::parse(name),
                    iteration: MethodKind::parse(name),
                    auto: duration::Unit::parse(name).is_some(),
                    scope: false,
                };
                let mut served = false;
                for args in &arguments {
                    let Some(bound) = bind(base, site, name, args.len()) else {
                        continue;
                    };
                    served = true;
                    for receiver in &receivers {
                        assert!(bound.accepts(receiver));
                        let mut operands = vec![receiver.clone()];
                        operands.extend_from_slice(args);
                        let mut direct = context();
                        let result = bound
                            .call(&mut direct, &mut operands, || Ok(name))
                            .map(|()| operands.into_iter().next().unwrap());
                        let mut dynamic_context = context();
                        // Single-argument fetch already used the lookup directly.
                        // On a bad array index it charges before reporting the error.
                        let expected = if base == Base::Array
                            && bound.fetch()
                            && args.len() == 1
                            && crate::iteration::check_array_fetch(args).is_err()
                        {
                            ops::method(
                                &mut dynamic_context,
                                Method::Fetch,
                                name,
                                receiver.clone(),
                                args,
                            )
                        } else {
                            dynamic(&mut dynamic_context, site, name, receiver, args)
                        };
                        assert_eq!(
                            outcome(&direct, result),
                            outcome(&dynamic_context, expected),
                            "{name} on {receiver:?} with {args:?}"
                        );
                    }
                }
                if site.iteration.is_none() {
                    assert!(served, "missing plain member {base:?}.{name}");
                }
            }
        }
    }

    #[test]
    fn compiled_direct_calls_keep_step_boundaries() {
        use crate::{Engine, ErrorKind, bytecode::Op};
        // Counts include entry and return on the original, by-name paths.
        for (returns, body, calls, steps) in [
            ("int", "xs = [10,20]\n xs.fetch(4, 3)", &["fetch"][..], 27),
            (
                "int",
                "xs = [10,20]\n xs.fetch(0, xs.fetch(3, 0))",
                &["fetch", "fetch"],
                36,
            ),
            (
                "int",
                "h: hash<string, int> = { a: 1 }\n h.fetch(\"a\", 0) + h.fetch(\"b\", 3)",
                &["fetch", "fetch"],
                40,
            ),
            (
                "string",
                "n = 17\n n.clamp(1, 9).divmod(3)\n n.to_s.upcase",
                &["clamp", "divmod", "to_s", "upcase"],
                32,
            ),
            (
                "bool",
                "n = 3\n n.between?(1, 9) && (n - 3).zero?",
                &["between?", "zero?"],
                24,
            ),
        ] {
            let script = Engine::new()
                .compile(&format!("def run -> {returns}\n {body}\nend"))
                .unwrap();
            let program = &script.inner.code.program;
            let function = program
                .functions
                .iter()
                .find(|f| f.name() == "run")
                .unwrap();
            let names = function
                .instructions(program)
                .unwrap()
                .iter()
                .filter_map(|op| {
                    if let Op::Direct(site, _) = op {
                        Some(program.members.at(site.name as usize).unwrap())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(names, calls, "{body}");
            for limit in 0..=steps {
                let mut options = CallOptions::default();
                options.limits.steps = Some(limit);
                let (result, stats) = script.call_with_stats("run", &[], options);
                assert_eq!(stats.steps, steps.min(limit + 1), "{body} at {limit}");
                if limit == steps {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.kind, ErrorKind::Steps);
                    assert_eq!(error.message, format!("step quota exceeded ({limit})"));
                }
            }
        }
    }

    #[test]
    fn direct_fetch_guards_receivers_and_arity() {
        let site = CallSite {
            name: 0,
            method: Some(Method::Fetch),
            iteration: Some(MethodKind::Fetch),
            auto: false,
            scope: false,
        };
        for base in [Base::Array, Base::Hash] {
            assert!(bind(base, site, "fetch", 0).is_none());
            assert!(bind(base, site, "fetch", 3).is_none());
            for count in [1, 2] {
                let bound = bind(base, site, "fetch", count).unwrap();
                assert!(!bound.accepts(&Value::object(vec![(b"fetch".to_vec(), Value::int(3))])));
                assert!(!bound.accepts(&Value::nil()));
                assert_eq!(bound.accepts(&Value::hash(vec![])), base == Base::Hash);
                assert_eq!(bound.accepts(&Value::array(vec![])), base == Base::Array);
            }
        }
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
