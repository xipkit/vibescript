use super::*;
use crate::checked::convert;
use crate::numeric::{to_i64, to_u64, to_usize};

pub(crate) struct Loop {
    pub(super) method: MethodKind,
    pub(super) receiver: Value,
    pub(super) position: i128,
    pub(super) length: i128,
    pub(super) start: i64,
    pub(super) stride: i64,
    width: usize,
    cycles: i64,
    pub(super) block: bool,
    collapse_pair: bool,
    pub waiting: bool,
    pub mutation: Option<Mutation>,
    pending: [Value; 2],
    pending_index: u64,
    // Aggregation state, or the pattern for grep/count/predicate methods.
    pub(super) accumulator: Option<Value>,
    count: i64,
    dropping: bool,
    pub(super) output: Buffer<Value>,
    other: Buffer<Value>,
    inputs: Buffer<Value>,
    hash: Hash,
    /// Block keys already seen by `uniq`, indexing `other`.
    keys: crate::sets::Index,
}

pub(crate) fn start_pooled(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: &[(Value, Value)],
    block_arity: Option<usize>,
    pool: Option<&mut Pool>,
) -> Result<Option<Iteration>> {
    start_method(
        ctx,
        MethodKind::parse(name),
        name,
        receiver,
        args,
        keywords,
        block_arity,
        pool,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_method(
    ctx: &mut CallContext,
    method: Option<MethodKind>,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: &[(Value, Value)],
    block_arity: Option<usize>,
    pool: Option<&mut Pool>,
) -> Result<Option<Iteration>> {
    use MethodKind::*;
    let chunk_by_block =
        name == "chunk" && block_arity.is_some() && matches!(receiver.0, Kind::Array(_));
    let Some(method) = method
        .filter(|&kind| kind != Chunk || chunk_by_block)
        .or(chunk_by_block.then_some(Chunk))
    else {
        return Ok(None);
    };
    if method == Substitute {
        return crate::regex::substitute::Driver::new(
            ctx,
            name,
            receiver,
            args,
            keywords,
            block_arity.is_some(),
        )
        .and_then(|state| {
            state
                .map(|state| boxed(ctx, state).map(Iteration::Substitute))
                .transpose()
        });
    }
    let keywords = !keywords.is_empty();
    match method {
        Regex => {
            return crate::regex::operations::Driver::new(
                ctx,
                name,
                receiver,
                args,
                keywords,
                block_arity.is_some(),
            )
            .and_then(|state| {
                state
                    .map(|state| boxed(ctx, state).map(Iteration::Regex))
                    .transpose()
            });
        }
        Text => {
            return crate::text::iteration::Driver::new(
                ctx,
                name,
                receiver,
                args,
                keywords,
                block_arity.is_some(),
            )
            .and_then(|state| {
                state
                    .map(|state| boxed(ctx, state).map(Iteration::Text))
                    .transpose()
            });
        }
        Order | Min | Max if !matches!(receiver.0, Kind::Range(_)) => {
            return ordering::Driver::new(ctx, name, receiver, args, block_arity.is_some())
                .and_then(|state| {
                    state
                        .map(|state| boxed(ctx, state).map(Iteration::Order))
                        .transpose()
                });
        }
        Order => return Ok(None),
        HashBlock => {
            return hash_blocks::Driver::new(
                ctx,
                name,
                receiver,
                args,
                keywords,
                block_arity.is_some(),
            )
            .and_then(|state| {
                state
                    .map(|state| boxed(ctx, state).map(Iteration::Hash))
                    .transpose()
            });
        }
        _ => {}
    }
    if matches!(&receiver.0, Kind::Hash(hash) if hash.tag.protected())
        && matches!(method, DeleteIf | KeepIf | Delete)
    {
        let Kind::Hash(hash) = &receiver.0 else {
            return Err(crate::checked::internal("protected receiver is not a hash"));
        };
        return Err(hash.tag.mutation_error(name));
    }
    if block_arity.is_some()
        && let Some(iteration) =
            common::Driver::start(ctx, name, method, receiver, args, keywords, pool)?
    {
        return Ok(Some(iteration));
    }
    let supported = match &receiver.0 {
        Kind::Array(_) => !matches!(
            method,
            EachKey
                | EachValue
                | FetchValues
                | TransformKeys
                | TransformValues
                | Times
                | Upto
                | Downto
                | Step
        ),
        Kind::Hash(_) => matches!(
            method,
            Each | EachIndex
                | EachKey
                | EachValue
                | Map
                | MapIndex
                | Select
                | Reject
                | Fetch
                | FetchValues
                | TransformKeys
                | TransformValues
                | DeleteIf
                | KeepIf
                | Delete
        ),
        Kind::Range(_) => matches!(
            method,
            Each | Map | Select | Reject | Find | Reduce | Count | Step | Sum | Min | Max
        ),
        Kind::Int(_) | Kind::Big(_) => matches!(method, Times | Upto | Downto | Step),
        _ => false,
    };
    if !supported {
        return Ok(None);
    }
    let has_block = block_arity.is_some();
    match receiver.0 {
        Kind::Array(_) => array::check(name, method, args, keywords, has_block)?,
        Kind::Hash(_) => hash::check(name, method, args, keywords, has_block)?,
        Kind::Range(_) => range::check(name, method, args, keywords, has_block)?,
        _ => {}
    }
    let is_range = matches!(receiver.0, Kind::Range(_));
    if is_range && matches!(method, Sum | Min | Max) {
        bounds::aggregate(name, method, args, keywords, has_block)?;
    }
    bounds::stepping(ctx, name, method, receiver, args, keywords, has_block)?;
    if method == Chunk {
        // Reference order: positional arguments, then keywords, before the
        // block runs or the receiver is read.
        if !args.is_empty() {
            return Err(argument(
                "array.chunk does not take arguments when a block is supplied",
            ));
        }
        if keywords {
            return Err(argument("array.chunk does not take keyword arguments"));
        }
    }
    if !has_block
        && matches!(
            method,
            Index | Rindex | Fetch | ToHash | Uniq | Fill | Delete
        )
    {
        return Ok(None);
    }
    if !has_block && method == Sum && args.is_empty() && !is_range {
        return Ok(None);
    }
    let is_hash = matches!(receiver.0, Kind::Hash(_));
    let is_int = matches!(receiver.0, Kind::Int(_) | Kind::Big(_));
    let rejects_keywords = is_range
        || (is_int && method != Times)
        || matches!(
            method,
            EachIndex
                | MapIndex
                | FlatMap
                | FilterMap
                | Find
                | Reduce
                | Any
                | All
                | NoneMatch
                | ToHash
                | Uniq
                | Sum
                | DeleteIf
                | KeepIf
                | Fill
                | Delete
                | SliceWhen
                | ChunkWhile
                | Chunk
        )
        || (is_hash && method == Map);
    if keywords && rejects_keywords {
        return Err(argument(&format!(
            "{name} does not accept keyword arguments"
        )));
    }
    let max_args = match method {
        Each | Map | Select if !is_hash && !is_range => usize::MAX,
        Cycle | Find | Count | Any | All | NoneMatch | Sum | Grep | GrepV | EachSlice
        | EachCons | Upto | Downto => 1,
        Fetch | Fill => 2,
        Delete => 1,
        FetchValues => usize::MAX,
        Reduce => 1,
        Step if is_int => 2,
        Step => 1,
        _ => 0,
    };
    if args.len() > max_args || (is_range && matches!(method, Count | Find) && !args.is_empty()) {
        return Err(argument(&format!("invalid arguments to {name}")));
    }
    if method == Find && args.first().is_some_and(|v| !matches!(v.0, Kind::Nil)) {
        return Err(argument("find takes no fallback; a miss returns nil"));
    }
    let mut state = Loop {
        method,
        receiver: receiver.clone(),
        position: 0,
        length: 0,
        start: 0,
        stride: 1,
        width: 1,
        cycles: 1,
        block: has_block,
        collapse_pair: block_arity == Some(1),
        waiting: false,
        mutation: None,
        pending: [Value::nil(), Value::nil()],
        pending_index: 0,
        accumulator: None,
        count: 0,
        dropping: method == DropWhile,
        output: Buffer::empty(),
        other: Buffer::empty(),
        inputs: Buffer::empty(),
        hash: Hash::empty(),
        keys: crate::sets::Index::new(),
    };
    if matches!(
        method,
        Grep | GrepV | EachSlice | EachCons | Upto | Downto | Step
    ) && args.is_empty()
    {
        return Err(argument(&format!("{name} requires an argument")));
    }
    if matches!(method, EachSlice | EachCons) {
        let width = args.at(0)?.require_int()?;
        if width <= 0 {
            return Err(argument("slice or window size must be positive"));
        }
        state.width = usize::try_from(width).unwrap_or(usize::MAX);
    }
    if method == Cycle {
        state.cycles = match args.first().filter(|v| !matches!(v.0, Kind::Nil)) {
            Some(value) => value.require_int()?.max(0),
            None => -1,
        };
    }
    if matches!(method, Grep | GrepV | Any | All | NoneMatch | Count) {
        state.accumulator = args.first().cloned();
        if state.accumulator.is_some() && !matches!(method, Grep | GrepV) {
            state.block = false;
        }
    }
    if method == Reduce {
        state.accumulator = args.first().cloned();
    }
    if method == Sum {
        state.accumulator = Some(args.first().cloned().unwrap_or_else(|| Value::int(0)));
    }
    let optional = matches!(
        method,
        Count | Any | All | NoneMatch | One | Tally | Grep | GrepV | Sum | Min | Max | FetchValues
    );
    if !has_block && !optional {
        return Err(argument(&format!("{name} requires a block")));
    }
    state.length = match &receiver.0 {
        Kind::Array(array) => array.buffer.data.len() as i128,
        Kind::Hash(hash) => hash.buffer.data.len() as i128,
        Kind::Range(range) => {
            state.start = range
                .start
                .ok_or_else(|| argument("cannot iterate a beginless range"))?;
            state.stride = if range.start > range.end { -1 } else { 1 };
            let length = range.length()?;
            if method == Step {
                let stride = args.at(0)?.require_int()?;
                state.stride *= stride;
                (length + i128::from(stride) - 1) / i128::from(stride)
            } else {
                length
            }
        }
        Kind::Int(n) => {
            if method == Times {
                i128::from((*n).max(0))
            } else {
                let limit = i128::from(args.at(0)?.require_int()?);
                state.start = *n;
                state.stride = if method == Downto { -1 } else { 1 };
                if let (Step, Some(stride)) = (method, args.get(1)) {
                    state.stride = stride.require_int()?;
                }
                let distance =
                    (limit - i128::from(state.start)) * i128::from(state.stride).signum();
                if distance < 0 {
                    0
                } else {
                    distance / i128::from(state.stride).abs() + 1
                }
            }
        }
        _ => {
            return Err(crate::checked::internal("iteration source is not iterable"));
        }
    };
    if method == EachCons {
        state.length = (state.length - state.width as i128 + 1).max(0);
    }
    if matches!(method, SliceWhen | ChunkWhile) && state.length != 0 {
        state.position = 1;
    }
    if method == Cycle && state.cycles == 0 {
        state.length = 0;
    }
    if method == Fetch {
        let first = args.at(0)?;
        let key = if matches!(receiver.0, Kind::Array(_)) {
            let n = crate::sequence::integer(first)?;
            if matches!(first.0, Kind::Float(n) if n.trunc() != n) {
                return Err(argument("fetch index must be integer"));
            }
            Value::int(n)
        } else {
            first.clone()
        };
        if let Some(value) = collections::lookup(
            ctx,
            receiver,
            &key,
            collections::Lookup::Fetch,
            Some("hash.fetch key is an"),
        )? {
            state.accumulator = Some(value.clone());
            state.length = 0;
        } else {
            state.inputs.push(ctx, key)?;
            state.length = 1;
        }
    }
    if method == FetchValues {
        state.inputs.extend(ctx, args)?;
        state.length = args.len() as i128;
    }
    if method == Fill {
        let original = receiver
            .as_array()
            .ok_or(crate::checked::violation(
                "iteration receiver must be an array",
            ))?
            .len();
        let (start, end, length) = mutate::fill_span(ctx, args, original)?;
        state.start = to_i64(start);
        state.width = end;
        state.length = length as i128;
        if start == end && length == original {
            state.accumulator = Some(receiver.clone());
            state.length = 0;
        }
    }
    if method == Delete {
        let mut updated = receiver.clone();
        let removed = mutate::call(ctx, Method::Delete, name, &mut updated, args)?;
        let changed = match (&receiver.0, &updated.0) {
            (Kind::Array(before), Kind::Array(after)) => {
                before.buffer.data.len() != after.buffer.data.len()
            }
            (Kind::Hash(before), Kind::Hash(after)) => {
                before.buffer.data.len() != after.buffer.data.len()
            }
            _ => {
                return Err(crate::checked::internal(
                    "deletion changed the container kind",
                ));
            }
        };
        if changed {
            state.mutation = Some(Mutation::Replace(updated));
            state.accumulator = Some(removed);
            state.length = 0;
        } else {
            state.inputs.push(ctx, args.at(0)?.clone())?;
            state.length = 1;
        }
    }
    Ok(Some(Iteration::Loop(boxed(ctx, state)?)))
}

impl Loop {
    pub fn advance(&mut self, ctx: &mut CallContext, returned: Option<Value>) -> Result<Progress> {
        if let Some(value) = returned {
            self.waiting = false;
            if self.accept(ctx, value)? {
                return self.finish(ctx).map(Progress::Done);
            }
        }
        loop {
            ctx.charge(1)?;
            if self.position >= self.length {
                if self.method != MethodKind::Cycle || self.length == 0 || self.cycles == 1 {
                    return self.finish(ctx).map(Progress::Done);
                }
                if self.cycles > 0 {
                    self.cycles -= 1;
                }
                self.position = 0;
            }
            if self.method == MethodKind::Fill
                && (self.position < i128::from(self.start) || self.position >= self.width as i128)
            {
                let value = self
                    .receiver
                    .as_array()
                    .ok_or(crate::checked::violation("fill receiver must be an array"))?
                    .get(to_usize(self.position))
                    .cloned()
                    .unwrap_or_default();
                self.output.push(ctx, value)?;
                self.position += 1;
                continue;
            }
            let (args, count) = self.arguments(ctx)?;
            use MethodKind::*;
            // These array methods consume only the block result; the receiver
            // already owns their inputs throughout the iteration.
            if !matches!(self.method, Each | Map | MapIndex)
                || !matches!(self.receiver.0, Kind::Array(_))
            {
                self.pending = args.clone();
            }
            if self.method == Reduce && self.accumulator.is_none() {
                self.accumulator = Some(args[0].clone());
                continue;
            }
            if self.method == FetchValues {
                if let Some(value) = collections::lookup(
                    ctx,
                    &self.receiver,
                    &args[0],
                    collections::Lookup::Fetch,
                    Some("hash.fetch_values key is an"),
                )? {
                    self.output.push(ctx, value.clone())?;
                    continue;
                }
                if !self.block {
                    return Err(collections::missing_key(
                        ctx,
                        "hash.fetch_values",
                        &args[0],
                    )?);
                }
            }
            if matches!(self.method, Grep | GrepV) {
                let matched = ops::case_matches(
                    ctx,
                    Some(&args[0]),
                    self.accumulator
                        .as_ref()
                        .ok_or(crate::checked::violation("iteration pattern expected"))?,
                    false,
                )?;
                if matched != (self.method == Grep) {
                    continue;
                }
            }
            if self.block && !(self.method == DropWhile && !self.dropping) {
                let (args, count) = if self.method == Reduce {
                    (
                        [
                            self.accumulator.take().ok_or(crate::checked::violation(
                                "iteration accumulator expected",
                            ))?,
                            args[0].clone(),
                        ],
                        2,
                    )
                } else {
                    (args, count)
                };
                self.waiting = true;
                let [first, second] = args;
                return Ok(Progress::Yield([first, second, Value::nil()], count));
            }
            let value = if let (Count, Some(pattern)) = (self.method, self.accumulator.as_ref()) {
                Value::boolean(ops::equal(ctx, &args[0], pattern, 0)?)
            } else if let (Any | All | NoneMatch, Some(pattern)) =
                (self.method, self.accumulator.as_ref())
            {
                Value::boolean(ops::case_matches(ctx, Some(&args[0]), pattern, false)?)
            } else {
                args[0].clone()
            };
            if self.accept(ctx, value)? {
                return self.finish(ctx).map(Progress::Done);
            }
        }
    }

    fn arguments(&mut self, ctx: &mut CallContext) -> Result<([Value; 2], usize)> {
        use MethodKind::*;
        let mut args = [Value::nil(), Value::nil()];
        let mut count = 1;
        let index = self.position;
        self.position += if self.method == EachSlice {
            self.width as i128
        } else {
            1
        };
        self.pending_index = to_u64(index);
        if matches!(self.method, SliceWhen | ChunkWhile) {
            let array = self.receiver.as_array().ok_or(crate::checked::violation(
                "iteration receiver must be an array",
            ))?;
            let previous = to_usize(index).checked_sub(1).ok_or_else(|| {
                crate::checked::violation("adjacent iteration has no previous element")
            })?;
            args = [
                array.at(previous)?.clone(),
                array.at(to_usize(index))?.clone(),
            ];
            count = 2;
        } else if self.method == Fill {
            args[0] = Value::int(convert(index)?);
        } else if matches!(self.method, Fetch | FetchValues | Delete) {
            args[0] = self.inputs.at(to_usize(index))?.clone();
        } else {
            match &self.receiver.0 {
                Kind::Array(array) => {
                    let index = if matches!(self.method, ReverseEach | Rindex) {
                        array
                            .buffer
                            .data
                            .len()
                            .checked_sub(to_usize(index))
                            .and_then(|length| length.checked_sub(1))
                            .ok_or_else(|| {
                                crate::checked::violation(
                                    "reverse iteration position is out of range",
                                )
                            })?
                    } else {
                        to_usize(index)
                    };
                    self.pending_index = index as u64;
                    args[0] = if matches!(self.method, EachSlice | EachCons) {
                        let end = array
                            .buffer
                            .data
                            .len()
                            .min(index.saturating_add(self.width));
                        array_copy(ctx, array.buffer.span(index, end)?)?
                    } else {
                        array.buffer.at(index)?.clone()
                    };
                    if matches!(self.method, EachIndex | MapIndex) {
                        args[1] = Value::int(to_i64(index));
                        count = 2;
                    }
                }
                Kind::Hash(hash) => {
                    let (key, value) = hash.buffer.at(to_usize(index))?;
                    match self.method {
                        EachKey | TransformKeys => args[0] = key.clone(),
                        EachValue | TransformValues => args[0] = value.clone(),
                        EachIndex | MapIndex => {
                            args[0] = array_copy(ctx, &[key.clone(), value.clone()])?;
                            args[1] = Value::int(convert(index)?);
                            count = 2;
                        }
                        Each | Map if self.collapse_pair => {
                            args[0] = array_copy(ctx, &[key.clone(), value.clone()])?;
                        }
                        _ => {
                            args = [key.clone(), value.clone()];
                            count = 2;
                        }
                    }
                }
                Kind::Range(_) | Kind::Int(_) => {
                    args[0] = Value::int(convert(
                        i128::from(self.start) + index * i128::from(self.stride),
                    )?)
                }
                _ => {
                    return Err(crate::checked::internal("iteration source is not iterable"));
                }
            }
        }
        Ok((args, count))
    }

    fn accept(&mut self, ctx: &mut CallContext, value: Value) -> Result<bool> {
        use MethodKind::*;
        let truthy = value.truthy();
        let depth = match self.method {
            Map | MapIndex | Grep | GrepV | FetchValues | Fill => value.depth() + 1,
            FlatMap if value.as_array().is_none() => value.depth() + 1,
            FilterMap if truthy => value.depth() + 1,
            Partition | GroupBy => self.pending[0].depth() + 2,
            GroupStable => self.pending[0].depth() + 3,
            _ => 0,
        };
        if depth > MAX_VALUE_DEPTH {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        match self.method {
            Each | EachIndex | EachKey | EachValue | EachSlice | EachCons | ReverseEach | Cycle
            | Times | Upto | Downto | Step => (),
            Fetch | Reduce | Delete => self.accumulator = Some(value),
            Map | MapIndex | Grep | GrepV | FetchValues | Fill => self.output.push(ctx, value)?,
            FlatMap => {
                if let Some(items) = value.as_array() {
                    self.output.extend(ctx, items)?;
                } else {
                    self.output.push(ctx, value)?;
                }
            }
            FilterMap if truthy => self.output.push(ctx, value)?,
            FilterMap => (),
            Select | Reject | DeleteIf | KeepIf => {
                let keep = truthy == matches!(self.method, Select | KeepIf);
                if matches!(self.receiver.0, Kind::Hash(_))
                    && matches!(self.method, DeleteIf | KeepIf)
                {
                    if !keep {
                        self.other.push(ctx, self.pending[0].clone())?;
                    }
                } else if keep {
                    if matches!(self.receiver.0, Kind::Hash(_)) {
                        self.hash
                            .insert(ctx, self.pending[0].clone(), self.pending[1].clone())?;
                    } else {
                        self.output.push(ctx, self.pending[0].clone())?;
                    }
                }
            }
            TakeWhile => {
                if !truthy {
                    return Ok(true);
                }
                self.output.push(ctx, self.pending[0].clone())?;
            }
            DropWhile => {
                if !truthy {
                    self.dropping = false;
                }
                if !self.dropping {
                    self.output.push(ctx, self.pending[0].clone())?;
                }
            }
            SliceWhen | ChunkWhile => {
                if truthy == (self.method == SliceWhen) {
                    self.flush_adjacent(ctx, convert(self.pending_index)?)?;
                }
            }
            Chunk => self.accept_chunk_key(ctx, value)?,
            Find | Index | Rindex if truthy => {
                self.accumulator = Some(if self.method == Find {
                    self.pending[0].clone()
                } else {
                    Value::int(to_i64(self.pending_index))
                });
                return Ok(true);
            }
            Find | Index | Rindex => (),
            Count | One => {
                if truthy {
                    self.count = self
                        .count
                        .checked_add(1)
                        .ok_or_else(|| argument("count overflow"))?;
                    if self.method == One && self.count == 2 {
                        return Ok(true);
                    }
                }
            }
            Any | All | NoneMatch => {
                if truthy != (self.method == All) {
                    self.count = 1;
                    return Ok(true);
                }
            }
            Partition => {
                if truthy {
                    &mut self.output
                } else {
                    &mut self.other
                }
                .push(ctx, self.pending[0].clone())?;
            }
            ToHash => {
                let pair = value
                    .as_array()
                    .ok_or_else(|| argument("array.to_h expects an array of two-element pairs"))?;
                let [key, value] = pair else {
                    return Err(argument("array.to_h pair must have exactly two elements"));
                };
                let key = ctx.bytes(key.key_name_for("array.to_h pair key is an")?)?;
                self.hash.insert(ctx, key, value.clone())?;
            }
            TransformKeys | TransformValues => {
                let (key, original) = self
                    .receiver
                    .as_hash()
                    .ok_or(crate::checked::violation(
                        "iteration receiver must be a hash",
                    ))?
                    .at(convert(self.pending_index)?)?;
                let (key, value) = if self.method == TransformKeys {
                    let key = value.key_name_for("hash.transform_keys block returned an")?;
                    (ctx.bytes(key)?, original.clone())
                } else {
                    (key.clone(), value)
                };
                self.hash.insert(ctx, key, value)?;
            }
            GroupBy | GroupStable | Tally => {
                let site = match self.method {
                    GroupBy => "array.group_by block returned an",
                    GroupStable => "array.group_by_stable block returned an",
                    _ => "array.tally value is an",
                };
                let existing = self.hash.find(ctx, value.key_name_for(site)?)?;
                let (key, group) = if let Some(index) = existing {
                    let (key, group) = self.hash.buffer.at_mut(index)?;
                    (key.clone(), std::mem::take(group))
                } else {
                    if self.method == GroupStable {
                        self.other.push(ctx, value.clone())?;
                    }
                    (
                        ctx.bytes(value.key_name_for(site)?)?,
                        if self.method == Tally {
                            Value::int(0)
                        } else {
                            Value::from_array(ctx, Buffer::empty())?
                        },
                    )
                };
                let next = if self.method == Tally {
                    Value::int(
                        group
                            .require_int()?
                            .checked_add(1)
                            .ok_or_else(|| argument("tally overflow"))?,
                    )
                } else {
                    group.push(ctx, &self.pending[..1])?
                };
                self.hash.insert(ctx, key, next)?;
            }
            Uniq => {
                let hash = crate::sets::key_hash(ctx, &value)?;
                if let crate::sets::Entry::Vacant(slot) =
                    self.keys.entry(ctx, &self.other.data, &value, hash)?
                {
                    self.other.push(ctx, value)?;
                    self.keys.fill(slot, hash, self.other.data.len() - 1)?;
                    self.output.push(ctx, self.pending[0].clone())?;
                }
            }
            Sum => {
                let previous = self
                    .accumulator
                    .take()
                    .ok_or(crate::checked::violation("iteration accumulator expected"))?;
                let array = matches!(self.receiver.0, Kind::Array(_));
                if matches!(previous.0, Kind::Bytes(_)) != matches!(value.0, Kind::Bytes(_)) {
                    return Err(argument(if array {
                        ops::SUM_INCOMPATIBLE
                    } else {
                        "sum cannot add incompatible values"
                    }));
                }
                let sum = ops::binary(ctx, "+", previous, value);
                self.accumulator = Some(if array {
                    sum.map_err(ops::sum_incompatible)?
                } else {
                    sum?
                });
            }
            Min | Max => {
                let next = value.require_int()?;
                let replace = match &self.accumulator {
                    None => true,
                    Some(best) => {
                        let best = best.require_int()?;
                        if self.method == Min {
                            next < best
                        } else {
                            next > best
                        }
                    }
                };
                if replace {
                    self.accumulator = Some(value);
                }
            }
            Substitute | Regex | Text | Order | HashBlock => {
                return Err(crate::checked::internal(
                    "specialized iteration driver routed to Loop",
                ));
            }
        }
        Ok(false)
    }

    /// Applies one `chunk` block result. `accumulator` holds the active
    /// group's key (`None` when no group is open) and `other` its members;
    /// finished rows are `[key, group]` pairs in `output`.
    fn accept_chunk_key(&mut self, ctx: &mut CallContext, key: Value) -> Result<()> {
        enum Control {
            Normal,
            Separator,
            Alone,
        }
        let control = match &key.0 {
            Kind::Nil => Control::Separator,
            Kind::Symbol(_) => {
                let name = key
                    .as_bytes()
                    .ok_or(crate::checked::violation("iteration key must be bytes"))?;
                ctx.work_bytes(name.len())?;
                match name {
                    b"_separator" => Control::Separator,
                    b"_alone" => Control::Alone,
                    _ if name.first() == Some(&b'_') => {
                        let mut message = Buffer::empty();
                        message.extend(ctx, b"array.chunk reserved key :")?;
                        message.extend(ctx, name)?;
                        let mut error = Error::from_bytes(ctx, &message.data)?;
                        error.kind = ErrorKind::Argument;
                        return Err(error);
                    }
                    _ => Control::Normal,
                }
            }
            _ => Control::Normal,
        };
        match control {
            Control::Separator => self.flush_chunk(ctx),
            Control::Alone => {
                self.flush_chunk(ctx)?;
                self.chunk_depth_guard(ctx, &key)?;
                self.accumulator = Some(key);
                self.other.push(ctx, self.pending[0].clone())?;
                self.flush_chunk(ctx)
            }
            Control::Normal => {
                self.chunk_depth_guard(ctx, &key)?;
                let same = match &self.accumulator {
                    Some(current) => ops::equal(ctx, &key, current, 0)?,
                    None => false,
                };
                if !same {
                    self.flush_chunk(ctx)?;
                    self.accumulator = Some(key);
                }
                self.other.push(ctx, self.pending[0].clone())
            }
        }
    }

    // The result nests keys two levels and items three levels deep.
    fn chunk_depth_guard(&self, ctx: &mut CallContext, key: &Value) -> Result<()> {
        let depth = key.depth().max(self.pending[0].depth() + 1) + 2;
        if depth > MAX_VALUE_DEPTH {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        Ok(())
    }

    fn flush_chunk(&mut self, ctx: &mut CallContext) -> Result<()> {
        let Some(key) = self.accumulator.take() else {
            return Ok(());
        };
        let group = Value::from_array(ctx, std::mem::replace(&mut self.other, Buffer::empty()))?;
        let row = array_copy(ctx, &[key, group])?;
        self.output.push(ctx, row)
    }

    fn flush_adjacent(&mut self, ctx: &mut CallContext, end: usize) -> Result<()> {
        let array = self.receiver.as_array().ok_or(crate::checked::violation(
            "iteration receiver must be an array",
        ))?;
        let part = array_copy(ctx, array.span(to_usize(self.start), end)?)?;
        if part.depth() + 1 > MAX_VALUE_DEPTH {
            return ctx.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        self.output.push(ctx, part)?;
        self.start = to_i64(end);
        Ok(())
    }

    fn finish(&mut self, ctx: &mut CallContext) -> Result<Value> {
        use MethodKind::*;
        if matches!(self.method, SliceWhen | ChunkWhile) && self.length != 0 {
            self.flush_adjacent(ctx, to_usize(self.length))?;
        }
        if self.method == Chunk {
            self.flush_chunk(ctx)?;
        }
        match self.method {
            Each | EachIndex | EachKey | EachValue | ReverseEach | Times | Upto | Downto | Step => {
                Ok(self.receiver.clone())
            }
            EachSlice | EachCons | Cycle => Ok(Value::nil()),
            Fetch | Reduce | Find | Index | Rindex | Sum | Min | Max | Delete => {
                Ok(self.accumulator.take().unwrap_or_default())
            }
            DeleteIf | KeepIf | Fill => {
                if let Some(value) = self.accumulator.take() {
                    return Ok(value);
                }
                if matches!(self.receiver.0, Kind::Hash(_)) {
                    if !self.other.data.is_empty() {
                        self.mutation = Some(Mutation::DeleteKeys(std::mem::replace(
                            &mut self.other,
                            Buffer::empty(),
                        )));
                    }
                    return Ok(self.receiver.clone());
                }
                if self.method != Fill
                    && self.output.data.len()
                        == self
                            .receiver
                            .as_array()
                            .ok_or(crate::checked::violation(
                                "iteration receiver must be an array",
                            ))?
                            .len()
                {
                    return Ok(self.receiver.clone());
                }
                let value =
                    Value::from_array(ctx, std::mem::replace(&mut self.output, Buffer::empty()))?;
                self.mutation = Some(Mutation::Replace(value.clone()));
                Ok(value)
            }
            Count => Ok(Value::int(self.count)),
            Any => Ok(Value::boolean(self.count != 0)),
            All | NoneMatch => Ok(Value::boolean(self.count == 0)),
            One => Ok(Value::boolean(self.count == 1)),
            ToHash | TransformKeys | TransformValues | GroupBy | Tally => {
                Value::from_hash(ctx, std::mem::replace(&mut self.hash, Hash::empty()))
            }
            Select | Reject if matches!(self.receiver.0, Kind::Hash(_)) => {
                Value::from_hash(ctx, std::mem::replace(&mut self.hash, Hash::empty()))
            }
            GroupStable => {
                for (index, (_, group)) in self.hash.buffer.data.iter().enumerate() {
                    ctx.charge(1)?;
                    let pair = array_copy(ctx, &[self.other.at(index)?.clone(), group.clone()])?;
                    self.output.push(ctx, pair)?;
                }
                Value::from_array(ctx, std::mem::replace(&mut self.output, Buffer::empty()))
            }
            Partition => {
                let yes =
                    Value::from_array(ctx, std::mem::replace(&mut self.output, Buffer::empty()))?;
                let no =
                    Value::from_array(ctx, std::mem::replace(&mut self.other, Buffer::empty()))?;
                array_copy(ctx, &[yes, no])
            }
            _ => Value::from_array(ctx, std::mem::replace(&mut self.output, Buffer::empty())),
        }
    }
}

fn array_copy(ctx: &mut CallContext, values: &[Value]) -> Result<Value> {
    let mut output = Buffer::empty();
    output.extend(ctx, values)?;
    Value::from_array(ctx, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn invalid_array_positions_and_windows_return_internal_errors() {
        for (name, position) in [
            ("cycle", 5),
            ("each_slice", 5),
            ("each_cons", 5),
            ("slice_when", 5),
            ("slice_when", 0),
            ("reverse_each", 5),
        ] {
            let mut ctx = CallContext::new(CallOptions::default());
            let receiver = ctx.array(&[Value::int(1), Value::int(2)]).unwrap();
            let args = if matches!(name, "each_slice" | "each_cons") {
                vec![Value::int(2)]
            } else {
                vec![]
            };
            let Iteration::Loop(mut state) = start(&mut ctx, name, &receiver, &args, &[], Some(1))
                .unwrap()
                .unwrap()
            else {
                panic!("expected general array driver");
            };
            state.position = position;
            state.length = 6;
            let Err(error) = state.advance(&mut ctx, None) else {
                panic!("invalid position accepted by {name}");
            };
            assert_eq!(error.kind, ErrorKind::Internal, "{name}: {error}");
            assert!(error.message.contains("src/iteration/driver.rs:"));
        }
    }
}
