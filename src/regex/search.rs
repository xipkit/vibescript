use super::{
    parse::Assertion,
    plan::{Literal, canonical},
    program::{Op, View},
    unicode,
};
use crate::checked::{Access, Checked, convert};
use crate::{
    CallContext, Result,
    budget::{Buffer, CHUNK},
    scan,
};
use std::ops::Deref;

pub(super) const ABSENT: usize = usize::MAX;

struct Thread {
    pc: usize,
    captures: Captures,
}

#[derive(Debug)]
pub(super) enum Captures {
    Span([usize; 2]),
    Groups(Buffer<usize>),
}

impl Captures {
    /// Makes a returned group buffer available for reuse or quota reclamation.
    pub(super) fn retain(self, ctx: &mut CallContext) {
        if let Self::Groups(groups) = self {
            ctx.regex_captures = groups;
        }
    }

    fn indices_mut(&mut self) -> &mut [usize] {
        match self {
            Self::Span(span) => span,
            Self::Groups(groups) => &mut groups.data,
        }
    }
}

impl Deref for Captures {
    type Target = [usize];

    fn deref(&self) -> &[usize] {
        match self {
            Self::Span(span) => span,
            Self::Groups(groups) => &groups.data,
        }
    }
}

enum Action {
    Visit(usize),
    Restore(usize, usize),
}

struct Boundary {
    position: usize,
    before: Option<u32>,
    after: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reuse {
    Private,
    Exact,
    Larger,
}

impl Reuse {
    fn fits(self, capacity: usize, needed: usize) -> bool {
        capacity == needed || (self == Self::Larger && capacity > needed)
    }

    /// Only pin oversized buffers if the remaining quota can cover a fresh
    /// search. Otherwise leave the excess on the context for reclamation.
    fn shared(ctx: &CallContext, instructions: usize, slots: usize) -> Self {
        let Some(limit) = ctx.options.limits.memory_bytes else {
            return Self::Larger;
        };
        // At most one thread per instruction in each queue, plus the best
        // match and the path being expanded. Each visit can leave one action
        // pending. Doubling may charge the old and new capacities together.
        let n = (instructions + 1).max(Buffer::<Thread>::initial_capacity());
        let mut bytes = instructions * size_of::<u32>()
            + 3 * n * (size_of::<Action>() + 2 * size_of::<Thread>());
        if slots > 2 {
            let groups = 2 * n;
            let per_group = slots * size_of::<usize>() + 3 * size_of::<Buffer<usize>>();
            bytes = bytes.saturating_add(groups.saturating_mul(per_group));
        }
        if bytes <= limit.saturating_sub(ctx.memory_used()) {
            Self::Larger
        } else {
            Self::Exact
        }
    }
}

pub(crate) struct Search {
    current: Buffer<Thread>,
    next: Buffer<Thread>,
    visited: Buffer<u32>,
    actions: Buffer<Action>,
    pool: Buffer<Buffer<usize>>,
    epoch: u32,
    slots: usize,
    reuse: Reuse,
}

/// Leave unused queues available for quota reclamation until the first push.
fn push_buffer<T>(
    ctx: &mut CallContext,
    buffer: &mut Buffer<T>,
    value: T,
    reuse: Reuse,
    select: impl FnOnce(&mut Search) -> &mut Buffer<T>,
) -> Result<()> {
    if reuse != Reuse::Private
        && buffer.data.capacity() == 0
        && let Some(idle) = ctx.regex_search.as_mut().map(select)
        && reuse.fits(idle.data.capacity(), Buffer::<T>::initial_capacity())
    {
        debug_assert!(idle.data.is_empty());
        std::mem::swap(buffer, idle);
        ctx.checkpoint()?;
    }
    buffer.push(ctx, value)
}

// Keep the byte loop independent of the fallible KMP scan's register pressure.
#[inline(never)]
fn idle_prefix(bytes: &[u8], first: u32, fold: bool) -> usize {
    bytes
        .iter()
        .position(|&byte| byte >= 128 || canonical(u32::from(byte), fold) == first)
        .unwrap_or(bytes.len())
}

impl Literal {
    /// Returns the byte range of the first occurrence starting at or after `from`.
    ///
    /// Decoding, table transitions and moving the start are each counted as
    /// one unit of byte work and charged in chunks.
    fn scan(
        &self,
        ctx: &mut CallContext,
        text: &[u8],
        from: usize,
    ) -> Result<Option<(usize, usize)>> {
        let runes = &self.runes;
        let first = *runes.at(0)?;
        // Folded ASCII letters have two ASCII forms; the byte search stops
        // at only one needle. It already stops before non-ASCII fold members.
        let ascii = first < 128
            && !(self.fold && u8::try_from(first).is_ok_and(|byte| byte.is_ascii_alphabetic()));
        let mut start = from;
        let mut position = from;
        let mut matched = 0;
        let mut work = 0;
        while position < text.len() {
            if work >= CHUNK {
                ctx.work_bytes(work)?;
                work = 0;
            }
            let Some(&byte) = text.get(position) else {
                break;
            };
            // An ASCII byte that cannot begin the literal.
            let idle = |byte: u8| byte < 128 && canonical(u32::from(byte), self.fold) != first;
            if matched == 0 && idle(byte) {
                // With nothing matched, a run of such bytes only moves the
                // start. Most of a scan is these runs, so they get a loop of
                // their own. It stops where the next charge falls due, which
                // leaves every charge where a byte at a time would put it.
                let window = text.span(position, text.len().min(position + (CHUNK - work)))?;
                let skipped = if ascii {
                    scan::ascii_mismatch(window, convert(first)?)
                } else {
                    idle_prefix(window, first, self.fold)
                };
                work += skipped;
                position += skipped;
                start = position;
                continue;
            }
            let (rune, width) = if byte < 128 {
                (u32::from(byte), 1)
            } else {
                scan::code_point(text.tail(position)?)
            };
            work += width;
            position += width;
            let rune = canonical(rune, self.fold);
            if matched > 0 && rune != *runes.at(matched)? {
                let partial = matched;
                while matched > 0 && rune != *runes.at(matched)? {
                    matched = *self.table.at(matched - 1)? as usize;
                }
                // The partial match loses its first `partial - matched` runes.
                for _ in matched..partial {
                    start += if *text.at(start)? < 128 {
                        1
                    } else {
                        scan::code_point(text.tail(start)?).1
                    };
                }
                work += 2 * (partial - matched);
            }
            if rune == *runes.at(matched)? {
                matched += 1;
                if matched == runes.len() {
                    ctx.work_bytes(work)?;
                    return Ok(Some((start, position)));
                }
            } else {
                start = position;
            }
        }
        ctx.work_bytes(work)?;
        Ok(None)
    }
}

impl Search {
    fn empty(program: View<'_>, captures: bool) -> Self {
        Self {
            current: Buffer::empty(),
            next: Buffer::empty(),
            visited: Buffer::empty(),
            actions: Buffer::empty(),
            pool: Buffer::empty(),
            epoch: 1,
            slots: if captures { 2 * program.names.len() } else { 2 },
            reuse: Reuse::Private,
        }
    }

    /// Prepares independent search state for a program.
    pub(super) fn new(ctx: &mut CallContext, program: View<'_>, captures: bool) -> Result<Self> {
        let mut search = Self::empty(program, captures);
        search.prepare(ctx, program)?;
        Ok(search)
    }

    /// Runs a single search using the invocation's idle workspace.
    pub(super) fn one<R>(
        ctx: &mut CallContext,
        program: View<'_>,
        captures: bool,
        text: &[u8],
        from: usize,
        finish: impl FnOnce(&mut CallContext, Option<&[usize]>) -> Result<R>,
    ) -> Result<R> {
        let mut search = Self::empty(program, captures);
        search.reuse = Reuse::shared(ctx, program.instructions.len(), search.slots);
        let found = search
            .prepare(ctx, program)
            .and_then(|()| search.find(ctx, program, text, from));
        let found = match found {
            Ok(found) => found,
            Err(err) => {
                ctx.regex_search = None;
                return Err(err);
            }
        };
        if !program.plan.literal.complete {
            search.keep_workspace(ctx);
        }
        let result = finish(ctx, found.as_deref());
        if result.is_err() {
            ctx.regex_search = None;
        } else if let Some(found) = found {
            found.retain(ctx);
        }
        result
    }

    fn keep_workspace(mut self, ctx: &mut CallContext) {
        if let Some(idle) = ctx.regex_search.take() {
            if self.actions.data.capacity() == 0 {
                self.actions = idle.actions;
            }
            for queue in [idle.current, idle.next] {
                if self.current.data.capacity() == 0 {
                    self.current = queue;
                } else if self.next.data.capacity() == 0 {
                    self.next = queue;
                }
            }
            if self.pool.data.capacity() == 0 {
                self.pool = idle.pool;
            }
        }
        ctx.regex_search = Some(self);
    }

    fn prepare(&mut self, ctx: &mut CallContext, program: View<'_>) -> Result<()> {
        ctx.checkpoint()?;
        if program.plan.literal.complete {
            return Ok(());
        }
        // Marks belong to the epoch, not the program. Keep the entire high-water
        // range initialized so wraparound clears even the currently unused tail.
        if self.reuse != Reuse::Private
            && let Some(idle) = &mut ctx.regex_search
            && self
                .reuse
                .fits(idle.visited.data.len(), program.instructions.len())
        {
            std::mem::swap(&mut self.visited, &mut idle.visited);
            self.epoch = idle.epoch;
            return Ok(());
        }
        self.visited.ensure(ctx, program.instructions.len())?;
        for chunk in program.instructions.chunks(CHUNK / size_of::<u32>()) {
            ctx.work_bytes(chunk.len() * size_of::<u32>())?;
            self.visited
                .data
                .resize(self.visited.data.len() + chunk.len(), 0);
        }
        Ok(())
    }

    /// Matches a pattern that is exactly its literal, filling captures at the
    /// rune offsets where the program saves them.
    fn find_literal(
        &mut self,
        literal: &Literal,
        ctx: &mut CallContext,
        text: &[u8],
        from: usize,
    ) -> Result<Option<Captures>> {
        let Some((start, end)) = literal.scan(ctx, text, from)? else {
            return Ok(None);
        };
        let mut captures = self.captures(ctx)?;
        *captures.indices_mut().at_mut(0)? = start;
        *captures.indices_mut().at_mut(1)? = end;
        if self.slots == 2 {
            return Ok(Some(captures));
        }
        let mut position = start;
        let mut offset = 0;
        for &(slot, runes) in &literal.saves {
            ctx.charge(1)?;
            while offset < runes {
                ctx.charge(1)?;
                position += scan::rune(text.tail(position)?).1;
                offset += 1;
            }
            if slot < self.slots {
                *captures.indices_mut().at_mut(slot)? = position;
            }
        }
        Ok(Some(captures))
    }

    fn advance_epoch(&mut self, ctx: &mut CallContext) -> Result<()> {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            for chunk in self.visited.data.chunks_mut(1024) {
                ctx.work_bytes(std::mem::size_of_val(chunk))?;
                chunk.fill(0);
            }
            self.epoch = 1;
        }
        Ok(())
    }

    fn captures(&mut self, ctx: &mut CallContext) -> Result<Captures> {
        if self.slots == 2 {
            ctx.work_bytes(2 * size_of::<usize>())?;
            return Ok(Captures::Span([ABSENT; 2]));
        }
        let mut captures = self.capture_buffer(ctx)?;
        captures.ensure(ctx, self.slots)?;
        captures.data.clear();
        for start in (0..self.slots).step_by(512) {
            let count = (self.slots - start).min(512);
            ctx.work_bytes(count * size_of::<usize>())?;
            captures.data.resize(start + count, ABSENT);
        }
        Ok(Captures::Groups(captures))
    }

    fn idle_pool<'a>(&self, ctx: &'a mut CallContext) -> Option<&'a mut Buffer<Buffer<usize>>> {
        ctx.regex_search
            .as_mut()
            .filter(|_| self.reuse != Reuse::Private)
            .map(|idle| &mut idle.pool)
    }

    fn capture_buffer(&mut self, ctx: &mut CallContext) -> Result<Buffer<usize>> {
        if let Some(groups) = self.pool.data.pop() {
            return Ok(groups);
        }
        if let Some(pool) = self.idle_pool(ctx)
            && pool
                .data
                .last()
                .is_some_and(|groups| self.reuse.fits(groups.data.capacity(), self.slots))
            && let Some(groups) = pool.data.pop()
        {
            ctx.checkpoint()?;
            return Ok(groups);
        }
        if self
            .reuse
            .fits(ctx.regex_captures.data.capacity(), self.slots)
        {
            return Ok(std::mem::replace(&mut ctx.regex_captures, Buffer::empty()));
        }
        Ok(Buffer::empty())
    }

    /// Returns a consumed match to this search's capture pool.
    pub(super) fn recycle(&mut self, ctx: &mut CallContext, captures: Captures) -> Result<()> {
        if let Captures::Groups(groups) = captures {
            // Idle storage can take this buffer back without allocating.
            if let Some(pool) = self
                .idle_pool(ctx)
                .filter(|pool| pool.data.len() < pool.data.capacity())
            {
                pool.data.push(groups);
            } else {
                self.pool.push(ctx, groups)?;
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        ctx: &mut CallContext,
        program: View<'_>,
        pc: usize,
        mut captures: Option<Captures>,
        boundary: Boundary,
    ) -> Result<()> {
        let Boundary {
            position,
            before,
            after,
        } = boundary;
        push_buffer(
            ctx,
            &mut self.actions,
            Action::Visit(pc),
            self.reuse,
            |idle| &mut idle.actions,
        )?;
        while let Some(action) = self.actions.data.pop() {
            ctx.charge(1)?;
            let pc = match action {
                Action::Restore(slot, value) => {
                    if let Some(groups) = &mut captures {
                        *groups.indices_mut().at_mut(slot)? = value;
                    }
                    continue;
                }
                Action::Visit(pc) => pc,
            };
            if *self.visited.at(pc)? == self.epoch {
                continue;
            }
            *self.visited.at_mut(pc)? = self.epoch;
            let instruction = *program.instructions.at(pc)?;
            let accepts = match instruction.op {
                Op::Fail => false,
                Op::Split => {
                    self.actions
                        .push(ctx, Action::Visit(instruction.alternate))?;
                    self.actions.push(ctx, Action::Visit(instruction.next))?;
                    continue;
                }
                Op::Save(slot) => {
                    if slot < self.slots {
                        let prior = match &mut captures {
                            Some(groups) => {
                                std::mem::replace(groups.indices_mut().at_mut(slot)?, position)
                            }
                            None => ABSENT,
                        };
                        self.actions.push(ctx, Action::Restore(slot, prior))?;
                    }
                    self.actions.push(ctx, Action::Visit(instruction.next))?;
                    continue;
                }
                Op::Assert(assertion) => {
                    if assertion.matches(position, before, after) {
                        self.actions.push(ctx, Action::Visit(instruction.next))?;
                    }
                    continue;
                }
                Op::Rune(expected, fold) => {
                    after.is_some_and(|rune| unicode::folded(rune, fold, |point| point == expected))
                }
                Op::Class(class) => match after {
                    Some(rune) => class.matches(ctx, program.parts, rune)?,
                    None => false,
                },
                Op::Any(newline) => after.is_some_and(|rune| newline || rune != '\n' as u32),
                Op::Match => true,
            };
            if !accepts {
                continue;
            }
            let saved = if self.actions.data.is_empty() {
                match captures.take() {
                    Some(groups) => groups,
                    None => self.start_captures(ctx, position)?,
                }
            } else {
                let groups = match &mut captures {
                    Some(groups) => groups,
                    None => captures.insert(self.start_captures(ctx, position)?),
                };
                if let Captures::Span(span) = groups {
                    ctx.work_bytes(size_of_val(span))?;
                    Captures::Span(*span)
                } else {
                    let mut saved = self.capture_buffer(ctx)?;
                    saved.data.clear();
                    saved.extend(ctx, groups)?;
                    Captures::Groups(saved)
                }
            };
            push_buffer(
                ctx,
                &mut self.next,
                Thread {
                    pc,
                    captures: saved,
                },
                self.reuse,
                |idle| {
                    if idle.next.data.capacity() > 0 {
                        &mut idle.next
                    } else {
                        &mut idle.current
                    }
                },
            )?;
        }
        if let Some(groups) = captures {
            self.recycle(ctx, groups)?;
        }
        Ok(())
    }

    /// Until the first accepting instruction, the restore stack describes all
    /// open saves of a new start. They were all written at the same boundary.
    fn start_captures(&mut self, ctx: &mut CallContext, position: usize) -> Result<Captures> {
        let mut captures = self.captures(ctx)?;
        let indices = captures.indices_mut();
        *indices.at_mut(0)? = position;
        if self.slots > 2 {
            for action in &mut self.actions.data {
                ctx.charge(1)?;
                if let Action::Restore(slot, prior) = action {
                    *prior = std::mem::replace(indices.at_mut(*slot)?, position);
                }
            }
        }
        Ok(captures)
    }

    /// Finds the first match at or after `from`, with byte offsets for its captures.
    pub(super) fn find(
        &mut self,
        ctx: &mut CallContext,
        program: View<'_>,
        text: &[u8],
        from: usize,
    ) -> Result<Option<Captures>> {
        let literal = &program.plan.literal;
        let anchored = program.plan.anchored;
        self.current.data.clear();
        self.next.data.clear();
        if from > text.len() || (anchored && from > 0) {
            return Ok(None);
        }
        if !literal.runes.is_empty() && literal.complete {
            return self.find_literal(literal, ctx, text, from);
        }
        self.advance_epoch(ctx)?;
        let mut position = from;
        let mut before = if from == 0 {
            None
        } else {
            Some(previous(text, from)?)
        };
        let mut best = None;
        let (mut after, mut width) = decode(text, position)?;
        loop {
            ctx.checkpoint()?;
            debug_assert!(!anchored || position == 0 || !self.next.data.is_empty());
            if best.is_none() && self.next.data.is_empty() {
                let start = if !literal.runes.is_empty() {
                    let Some((start, _)) = literal.scan(ctx, text, position)? else {
                        return Ok(None);
                    };
                    start
                } else if let Some(mask) = program.plan.starts {
                    let start = skip_ascii(ctx, text, position, mask)?;
                    if start == text.len() {
                        return Ok(None);
                    }
                    start
                } else {
                    position
                };
                if start != position {
                    // Rejected threads can have left marks at the old boundary.
                    self.advance_epoch(ctx)?;
                    position = start;
                    before = Some(previous(text, start)?);
                    (after, width) = decode(text, position)?;
                }
            }
            if best.is_none()
                && (!anchored || position == 0)
                && program.plan.starts.is_none_or(|mask| {
                    after.is_some_and(|rune| rune >= 128 || mask & (1 << rune) != 0)
                })
            {
                self.add(
                    ctx,
                    program,
                    program.start,
                    None,
                    Boundary {
                        position,
                        before,
                        after,
                    },
                )?;
            }
            std::mem::swap(&mut self.current, &mut self.next);
            self.advance_epoch(ctx)?;
            let following = decode(text, position + width)?;
            let mut current = std::mem::replace(&mut self.current, Buffer::empty());
            let mut matched = false;
            for mut thread in current.data.drain(..) {
                ctx.charge(1)?;
                if matched {
                    self.recycle(ctx, thread.captures)?;
                    continue;
                }
                let instruction = *program.instructions.at(thread.pc)?;
                if matches!(instruction.op, Op::Match) {
                    *thread.captures.indices_mut().at_mut(1)? = position;
                    if let Some(old) = best.replace(thread.captures) {
                        self.recycle(ctx, old)?;
                    }
                    matched = true;
                    continue;
                }
                self.add(
                    ctx,
                    program,
                    instruction.next,
                    Some(thread.captures),
                    Boundary {
                        position: position + width,
                        before: after,
                        after: following.0,
                    },
                )?;
            }
            self.current = current;
            if position == text.len() || ((anchored || best.is_some()) && self.next.data.is_empty())
            {
                return Ok(best);
            }
            position += width;
            before = after;
            (after, width) = following;
        }
    }
}

fn decode(text: &[u8], position: usize) -> Access<(Option<u32>, usize)> {
    if position == text.len() {
        return Ok((None, 0));
    }
    let (rune, width) = scan::code_point(text.tail(position)?);
    Ok((Some(rune), width))
}

/// Skips only impossible ASCII starts, stopping before any non-ASCII byte.
fn skip_ascii(
    ctx: &mut CallContext,
    text: &[u8],
    mut position: usize,
    mask: u128,
) -> Result<usize> {
    for chunk in text.tail(position)?.chunks(CHUNK) {
        let skipped = chunk
            .iter()
            .position(|&b| b >= 128 || mask & (1 << b) != 0)
            .unwrap_or(chunk.len());
        if skipped != 0 {
            ctx.work_bytes(skipped)?;
            position += skipped;
        }
        if skipped < chunk.len() {
            break;
        }
    }
    Ok(position)
}

fn previous(bytes: &[u8], position: usize) -> Access<u32> {
    let mut start = position - 1;
    while start > position.saturating_sub(4) && bytes.at(start)? & 0xc0 == 0x80 {
        start -= 1;
    }
    let (rune, width, valid) = scan::rune(bytes.span(start, position)?);
    if valid && start + width == position {
        Ok(rune as u32)
    } else {
        Ok(0xfffd)
    }
}

impl Assertion {
    fn matches(self, position: usize, before: Option<u32>, after: Option<u32>) -> bool {
        let word = |rune: Option<u32>| {
            rune.is_some_and(|r| {
                u8::try_from(r).is_ok_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        };
        match self {
            Self::BeginText => position == 0,
            Self::EndText => after.is_none(),
            Self::BeginLine => before.is_none() || before == Some('\n' as u32),
            Self::EndLine => after.is_none() || after == Some('\n' as u32),
            Self::Word => word(before) != word(after),
            Self::NotWord => word(before) == word(after),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::plan::Plan;
    use crate::{CallOptions, ErrorKind, Limits, Value, regex::Program};

    fn context(steps: Option<u64>) -> CallContext {
        CallContext::new(CallOptions {
            limits: Limits {
                steps,
                ..Limits::default()
            },
            ..CallOptions::default()
        })
    }

    #[test]
    fn idle_workspace_releases_its_capacity_under_memory_pressure() {
        let mut ctx = context(None);
        let program =
            Program::compile(&mut ctx, Value::bytes(b"\\A(a+)(b)?\\z"), "Regex.match").unwrap();
        let program = program.view().unwrap();
        let before = ctx.stats().retained_memory_bytes;
        let run = |ctx: &mut CallContext| {
            Search::one(ctx, program, false, b"aaab", 0, |_, found| {
                assert_eq!(found, Some(&[0, 4][..]));
                Ok(())
            })
        };
        run(&mut ctx).unwrap();
        let search_bytes = ctx.stats().retained_memory_bytes - before;
        assert!(search_bytes > 0);
        ctx.options.limits.memory_bytes = Some(ctx.stats().peak_memory_bytes);
        run(&mut ctx).unwrap();
        assert_eq!(ctx.stats().retained_memory_bytes, before + search_bytes);

        let bytes = ctx.options.limits.memory_bytes.unwrap() - before;
        let charge = ctx.reserve(bytes).unwrap();
        assert!(ctx.regex_search.is_none());
        assert_eq!(ctx.stats().retained_memory_bytes, before + bytes);
        let error = ctx.reserve(1).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Memory);
        drop(charge);
        assert_eq!(ctx.checkpoint().unwrap_err(), error);
    }

    #[test]
    fn empty_matches_reuse_one_thread_queue_at_the_exact_memory_limit() {
        let mut ctx = context(None);
        let program = Program::compile(&mut ctx, Value::bytes(b""), "Regex.match").unwrap();
        let program = program.view().unwrap();
        let search = |ctx: &mut CallContext| {
            Search::one(ctx, program, false, b"", 0, |_, found| {
                assert_eq!(found, Some(&[0, 0][..]));
                Ok(())
            })
        };
        search(&mut ctx).unwrap();
        let warm = ctx.stats();
        ctx.options.limits.memory_bytes = Some(warm.retained_memory_bytes);
        search(&mut ctx).unwrap();
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            warm.retained_memory_bytes
        );
    }

    #[test]
    fn alternating_programs_keep_visited_marks_until_epoch_rollover() {
        let mut ctx = context(None);
        let large =
            Program::compile(&mut ctx, Value::bytes(br"\A[ab]{1000}"), "Regex.match").unwrap();
        let small = Program::compile(&mut ctx, Value::bytes(b"[ab]+"), "Regex.match").unwrap();
        let literal = Program::compile(&mut ctx, Value::bytes(b"xy"), "Regex.match").unwrap();
        let run = |ctx: &mut CallContext, program: &Program, hit| {
            let before = ctx.stats().steps;
            Search::one(ctx, program.view().unwrap(), false, b"ab", 0, |_, found| {
                assert_eq!(found.is_some(), hit);
                Ok(())
            })
            .unwrap();
            ctx.stats().steps - before
        };
        let cold = run(&mut ctx, &large, false);
        let marks = ctx.regex_search.as_ref().unwrap().visited.data.as_ptr();
        for _ in 0..4 {
            run(&mut ctx, &small, true);
            run(&mut ctx, &literal, false);
            assert!(run(&mut ctx, &large, false) + 50 < cold);
            assert_eq!(
                ctx.regex_search.as_ref().unwrap().visited.data.as_ptr(),
                marks
            );
        }
        let idle = ctx.regex_search.as_mut().unwrap();
        idle.epoch = u32::MAX;
        idle.visited.data.fill(1);
        run(&mut ctx, &small, true);
        assert_eq!(
            *ctx.regex_search
                .as_ref()
                .unwrap()
                .visited
                .data
                .last()
                .unwrap(),
            0
        );
        run(&mut ctx, &large, false);
    }

    #[test]
    fn oversized_marks_leave_room_for_captures_in_a_smaller_program() {
        let mut compiler = context(None);
        let large =
            Program::compile(&mut compiler, Value::bytes(br"\A[ab]{1000}"), "Regex.match").unwrap();
        let small =
            Program::compile(&mut compiler, Value::bytes(b"(a?){8}"), "Regex.match").unwrap();
        let run = |ctx: &mut CallContext, program: &Program, hit| {
            Search::one(ctx, program.view().unwrap(), true, b"a", 0, |_, found| {
                assert_eq!(found.is_some(), hit);
                Ok(())
            })
            .unwrap();
        };
        let mut separate = context(None);
        run(&mut separate, &large, false);
        separate.regex_search = None;
        run(&mut separate, &small, true);
        let mut reused = context(None);
        reused.options.limits.memory_bytes = Some(separate.stats().peak_memory_bytes);
        run(&mut reused, &large, false);
        run(&mut reused, &small, true);
    }

    #[test]
    fn different_searches_fit_the_quota_of_independent_searches() {
        let mut compiler = context(None);
        let groups = Program::compile(
            &mut compiler,
            Value::bytes(b"(a+)(b?)(c?)(d?)(e?)"),
            "Regex.match",
        )
        .unwrap();
        let text = b"x".repeat(512);
        let literal =
            Program::compile(&mut compiler, Value::bytes(text.as_slice()), "Regex.match").unwrap();
        let capture = |ctx: &mut CallContext| {
            Search::one(
                ctx,
                groups.view().unwrap(),
                true,
                b"aaabcde",
                0,
                |_, found| {
                    assert_eq!(found.unwrap().len(), 12);
                    Ok(())
                },
            )
        };
        let predicate = |ctx: &mut CallContext| {
            Search::one(ctx, literal.view().unwrap(), false, &text, 0, |_, found| {
                assert_eq!(found, Some(&[0, text.len()][..]));
                Ok(())
            })
        };

        let mut independent = context(None);
        capture(&mut independent).unwrap();
        independent.regex_search = None;
        independent.regex_captures = Buffer::empty();
        predicate(&mut independent).unwrap();
        let baseline = independent.stats();

        let mut reused = context(Some(baseline.steps));
        reused.options.limits.memory_bytes = Some(baseline.peak_memory_bytes);
        capture(&mut reused).unwrap();
        predicate(&mut reused).unwrap();
        assert_eq!(reused.stats().steps, baseline.steps);
    }

    #[test]
    fn returned_capture_storage_is_reclaimable_while_a_search_is_live() {
        let mut ctx = context(None);
        let program = Program::compile(&mut ctx, Value::bytes(b"(a)"), "Regex.match").unwrap();
        let program = program.view().unwrap();
        let mut search = Search::new(&mut ctx, program, true).unwrap();
        let found = search.find(&mut ctx, program, b"a", 0).unwrap().unwrap();
        let Captures::Groups(groups) = &found else {
            panic!("expected group offsets")
        };
        let bytes = groups.data.capacity() * size_of::<usize>();
        ctx.options.limits.memory_bytes = Some(ctx.stats().retained_memory_bytes);
        found.retain(&mut ctx);
        let charge = ctx.reserve(bytes).unwrap();
        assert_eq!(ctx.regex_captures.data.capacity(), 0);
        drop((search, charge));
    }

    /// Returns every match found by stepping through `text` like `scan`.
    fn matches(
        ctx: &mut CallContext,
        search: &mut Search,
        program: View<'_>,
        text: &[u8],
    ) -> Vec<Vec<usize>> {
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(indices) = search.find(ctx, program, text, from).unwrap() {
            let (start, end) = (indices[0], indices[1]);
            found.push(indices.to_vec());
            from = if start == end { end + 1 } else { end };
            if from > text.len() {
                break;
            }
        }
        found
    }

    #[test]
    fn invalid_program_and_literal_indices_return_internal_errors() {
        let mut ctx = context(None);
        let mut program = Program::compile(&mut ctx, Value::bytes(b"aab"), "Regex.match").unwrap();
        let error = Plan::compile(&mut ctx, &program.instructions.data, usize::MAX)
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("out of range"));

        let literal = &mut program.plan.literal;
        literal.table.fill(u32::MAX);
        let error = literal.scan(&mut ctx, b"aaac", 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("out of range"));
    }

    #[test]
    fn text_anchor_proof_checks_every_non_consuming_path() {
        for (pattern, expected) in [
            (r"\AID-[0-9]+\z", true),
            (r"^ID-[0-9]+$", true),
            (r"(\Aa)|(^b)", true),
            (r"(?:\Aa|\Ab)+", true),
            (r"\b(?:\Aa|^b)", true),
            (r"(?:\b)*\Aa", true),
            (r"(?:\A)+a", true),
            (r"\A", true),
            (r"\z\A", true),
            (r"(?m:^a)|\Ab", false),
            (r"(?m)^a", false),
            (r"\Aa|b", false),
            (r"a|\Ab", false),
            (r"\Aa|", false),
            (r"(?:\Aa)?", false),
            (r"(?:\Aa)*", false),
            (r"(?:\A)*a", false),
            (r"a?\Ab", false),
            (r"a\A", false),
            (r"\ba", false),
            (r"[ab]", false),
            (r"a", false),
            (r"", false),
        ] {
            let mut ctx = context(None);
            let program =
                Program::compile(&mut ctx, Value::bytes(pattern.as_bytes()), "Regex.match")
                    .unwrap();
            assert_eq!(program.plan.anchored, expected, "{pattern}");
        }
    }

    #[test]
    fn anchored_searches_agree_with_the_thread_machine() {
        let mut ctx = context(None);
        let patterns = [
            r"\AID-[0-9]+\z",
            r"^a+$",
            r"(\Aa+)|(\Ab+)",
            r"\A(a+|ab)",
            r"\A(ab|a+)",
            r"\A(a+?)",
            r"\A(a*)",
            r"\A(a*)(b?)",
            r"\A(?i:é+)",
            r"\A.",
            r"\A\x{fffd}",
            r"\b\Aa*",
            r"(?:\b)*\Aa*",
            r"(?:\A)+a*",
            r"\A|\Ab",
            r"\z\A",
            r"\Aa|b+",
            r"a+|\Ab",
            r"(?:\Aa)?",
            r"(?:\Aa)*",
            r"a?\Ab",
            r"(?m:^b)|\Aa",
        ];
        let texts: [&[u8]; 14] = [
            b"",
            b"x",
            b"a",
            b"aaab",
            b"ababa",
            b"bbb",
            b"ba",
            b"ID-123",
            b"xID-123",
            b"a\nb\n",
            "éÉa".as_bytes(),
            b"\xffa",
            b"\xc3\xa9\xff",
            b"\xe7\x95",
        ];
        for pattern in patterns {
            let program =
                Program::compile(&mut ctx, Value::bytes(pattern.as_bytes()), "Regex.match")
                    .unwrap();
            let view = program.view().unwrap();
            for captures in [false, true] {
                for text in texts {
                    let mut fast = Search::new(&mut ctx, view, captures).unwrap();
                    let plain_view = View {
                        plan: &Plan::default(),
                        ..view
                    };
                    let mut plain = Search::new(&mut ctx, plain_view, captures).unwrap();
                    for from in 0..=text.len() + 1 {
                        let fast = fast.find(&mut ctx, view, text, from).unwrap();
                        let plain = plain.find(&mut ctx, plain_view, text, from).unwrap();
                        assert_eq!(
                            fast.as_deref(),
                            plain.as_deref(),
                            "{pattern} from {from} in {text:?}"
                        );
                    }
                    assert_eq!(
                        matches(&mut ctx, &mut fast, view, text),
                        matches(&mut ctx, &mut plain, plain_view, text),
                        "{pattern} in {text:?}"
                    );
                }
            }
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn anchored_misses_do_not_walk_the_remaining_text() {
        for from in [0, 1] {
            let mut costs = Vec::new();
            for length in [1, 16384, 1 << 20] {
                let mut ctx = context(None);
                let program =
                    Program::compile(&mut ctx, Value::bytes(br"\AID-[0-9]+\z"), "Regex.match")
                        .unwrap();
                let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
                let before = ctx.stats().steps;
                assert!(
                    search
                        .find(&mut ctx, program.view().unwrap(), &vec![b'x'; length], from)
                        .unwrap()
                        .is_none()
                );
                costs.push(ctx.stats().steps - before);
            }
            assert!(costs.iter().all(|&cost| cost == costs[0]), "{costs:?}");
            assert!(costs[0] < 10, "{costs:?}");
        }
    }

    #[test]
    fn anchored_searches_do_not_restart_threads() {
        let text = vec![b'a'; 4096];
        for captures in [false, true] {
            let mut ctx = context(None);
            let program =
                Program::compile(&mut ctx, Value::bytes(br"\Aa+z"), "Regex.match").unwrap();
            let view = program.view().unwrap();
            let mut fast = Search::new(&mut ctx, view, captures).unwrap();
            let plain_view = View {
                plan: &Plan::default(),
                ..view
            };
            let mut plain = Search::new(&mut ctx, plain_view, captures).unwrap();
            let before = ctx.stats().steps;
            assert!(fast.find(&mut ctx, view, &text, 0).unwrap().is_none());
            let fast_steps = ctx.stats().steps - before;
            let before = ctx.stats().steps;
            assert!(
                plain
                    .find(&mut ctx, plain_view, &text, 0)
                    .unwrap()
                    .is_none()
            );
            let plain_steps = ctx.stats().steps - before;
            assert!(fast_steps < plain_steps, "{fast_steps} >= {plain_steps}");
        }
    }

    #[test]
    fn anchored_threads_still_observe_quotas_and_cancellation() {
        for kind in [ErrorKind::Steps, ErrorKind::Cancelled] {
            let mut ctx = context(None);
            let program =
                Program::compile(&mut ctx, Value::bytes(br"\Aa+z"), "Regex.match").unwrap();
            let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
            if kind == ErrorKind::Steps {
                ctx.options.limits.steps = Some(ctx.stats().steps + 1000);
            } else {
                ctx.cancellation().cancel();
            }
            let error = search
                .find(&mut ctx, program.view().unwrap(), &vec![b'a'; 16384], 0)
                .unwrap_err();
            assert_eq!(error.kind, kind);
        }
    }

    #[test]
    fn prefix_jumps_discard_marks_from_rejected_threads() {
        let mut ctx = context(None);
        for pattern in [r"a+b", r"[ac]+b", r"((a)+)b", r"([ac]+)b"] {
            let program =
                Program::compile(&mut ctx, Value::bytes(pattern.as_bytes()), "Regex.match")
                    .unwrap();
            let view = program.view().unwrap();
            let mut search = Search::new(&mut ctx, view, true).unwrap();
            let found = search.find(&mut ctx, view, b"aXaab", 0).unwrap().unwrap();
            assert_eq!(&found[..2], &[2, 5], "{pattern}");
        }
    }

    #[test]
    fn ascii_filter_skips_in_chunks_and_stops_for_unicode() {
        let mut ctx = context(None);
        let program =
            Program::compile(&mut ctx, Value::bytes(br"(?i)([ks]+)(\d)"), "Regex.match").unwrap();
        let view = program.view().unwrap();
        let mut search = Search::new(&mut ctx, view, true).unwrap();
        let mut text = vec![b' '; 100_000];
        text.extend_from_slice("KſK7".as_bytes());
        let before = ctx.stats().steps;
        let found = search.find(&mut ctx, view, &text, 0).unwrap().unwrap();
        assert_eq!(&*found, &[100000, 100007, 100000, 100006, 100006, 100007]);
        assert!(ctx.stats().steps - before < 2000);
        ctx.options.limits.steps = Some(ctx.stats().steps + 100);
        assert_eq!(
            search.find(&mut ctx, view, &text, 0).unwrap_err().kind,
            ErrorKind::Steps
        );
    }

    #[test]
    fn literal_scans_agree_with_the_thread_machine() {
        let mut ctx = context(None);
        let pieces: [&[u8]; 12] = [
            b"a",
            b"b",
            b"A",
            b"k",
            b"K",
            b"s",
            "\u{17f}".as_bytes(),
            "\u{212a}".as_bytes(),
            "\u{e9}".as_bytes(),
            "\u{c9}".as_bytes(),
            b"\xff",
            b"\xef\xbf\xbd",
        ];
        let patterns = [
            "a",
            "ab",
            "aab",
            "abab",
            "(a)(b)",
            "a(ab)?",
            "(?i)k",
            "(?i)ks",
            "(?i)\u{e9}a",
            "(?i)aa(b)",
            "(?i)a(?-i)b",
            "ab\\d",
            "a+b",
            "aa[ab]",
            "\u{fffd}a",
            "(a){2}b",
            "(?i)\u{17f}\u{212a}",
            "abc|abd",
            "(ab)(c)?",
            "([ab]|k)([sA]+)?",
            "(?i)(s|ka)+",
            "(?i)(?:Ka|ſA|é)",
            r"(?:a?|\b)+([bk])",
            r"(?m)^(ab|ka)|[A-Z]+$",
            r"(?:\A(a)|([Kb]))",
            r"([a-z]*)|([ka])",
            r"([^a-z]+)(\p{L}*)",
            r"((a?)*)b",
            r"(\x{fffd}|a)+",
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        for pattern in patterns {
            let program =
                Program::compile(&mut ctx, Value::bytes(pattern.as_bytes()), "Regex.match")
                    .unwrap();
            let view = program.view().unwrap();
            for captures in [false, true] {
                for _ in 0..60 {
                    let mut text = Vec::new();
                    for _ in 0..next(40) {
                        text.extend_from_slice(pieces[next(pieces.len())]);
                    }
                    let mut fast = Search::new(&mut ctx, view, captures).unwrap();
                    let plain_view = View {
                        plan: &Plan::default(),
                        ..view
                    };
                    let mut plain = Search::new(&mut ctx, plain_view, captures).unwrap();
                    assert_eq!(
                        matches(&mut ctx, &mut fast, view, &text),
                        matches(&mut ctx, &mut plain, plain_view, &text),
                        "{pattern} in {text:?}"
                    );
                }
            }
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    /// The rune-at-a-time scan `Literal::scan` must reproduce: what it finds,
    /// and the steps its chunked charges come to.
    fn reference_scan(
        literal: &Literal,
        text: &[u8],
        from: usize,
    ) -> (Option<(usize, usize)>, u64) {
        let runes = &literal.runes;
        let (mut start, mut position, mut matched) = (from, from, 0);
        let (mut work, mut steps) = (0usize, 0);
        while position < text.len() {
            if work >= CHUNK {
                steps += (work as u64).div_ceil(64);
                work = 0;
            }
            let (rune, width, _) = scan::rune(&text[position..]);
            let rune = canonical(rune as u32, literal.fold);
            work += width;
            while matched > 0 && rune != runes[matched] {
                let next = literal.table[matched - 1] as usize;
                for _ in next..matched {
                    start += scan::rune(&text[start..]).1;
                }
                work += 2 * (matched - next);
                matched = next;
            }
            position += width;
            if rune == runes[matched] {
                matched += 1;
                if matched == runes.len() {
                    return (Some((start, position)), steps + (work as u64).div_ceil(64));
                }
            } else {
                start = position;
            }
        }
        (None, steps + (work as u64).div_ceil(64))
    }

    #[test]
    fn literal_scans_charge_like_rune_at_a_time_matching() {
        // Mostly the literals' own runes, so partial matches and the failure
        // links they fall back along are frequent; and runs of a byte that
        // begins none of them, long enough to be cut by a charge.
        let pieces: [&[u8]; 14] = [
            &[b'x'; 1531],
            b"xx",
            b"a",
            b"a",
            b"a",
            b"b",
            b"b",
            b"A",
            b"k",
            "\u{212a}".as_bytes(),
            "\u{e9}".as_bytes(),
            "\u{754c}".as_bytes(),
            b"\xff",
            b"\xe7\x95",
        ];
        let patterns = [
            "c",
            "ab",
            "aabaaabab",
            "abababababc",
            "(?i)aabaak",
            "(?i)1ks",
            "(?i):ks",
            "(?i)k",
            "(?i)s",
            "(?i)\u{e9}aa\u{c9}ab",
            "\u{754c}aab\u{754c}b",
            "a\u{fffd}a\u{fffd}b",
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        for pattern in patterns {
            let mut ctx = context(None);
            let program =
                Program::compile(&mut ctx, Value::bytes(pattern.as_bytes()), "Regex.match")
                    .unwrap();
            let literal = &program.plan.literal;
            let mut texts = Vec::new();
            for case in 0..200 {
                // Some texts span several chunks, so charges fall mid-scan.
                let target = if case % 20 == 0 {
                    2 * CHUNK + next(2 * CHUNK)
                } else {
                    next(300)
                };
                let mut text = Vec::new();
                while text.len() < target {
                    text.extend_from_slice(pieces[next(pieces.len())]);
                }
                texts.push(text);
            }
            // Runs that end on a charge, just before one and just after.
            for run in [CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK] {
                let mut text = vec![b'x'; run];
                for _ in 0..40 {
                    text.extend_from_slice(pieces[next(pieces.len())]);
                }
                texts.push(text);
            }
            // Candidates and non-ASCII bytes in the vector lanes and tails,
            // including both ASCII forms and the K/S folding orbits.
            for run in [7, 8, 9, 15, 16, 17, 31, 32, 33, CHUNK - 1, CHUNK, CHUNK + 1] {
                for tail in [
                    b"ab".as_slice(),
                    b"1kS",
                    b":kS",
                    b"k",
                    b"K",
                    b"s",
                    b"S",
                    "1\u{212a}\u{17f}".as_bytes(),
                    "\u{212a}\u{17f}".as_bytes(),
                    b"\xffab",
                    b"\xe7\x95ab",
                ] {
                    let mut text = vec![b'x'; run];
                    text.extend_from_slice(tail);
                    texts.push(text);
                }
            }
            for text in &texts {
                for from in [0, text.len().min(1), text.len() / 3, text.len()] {
                    let before = ctx.stats().steps;
                    let found = literal.scan(&mut ctx, text, from).unwrap();
                    assert_eq!(
                        (found, ctx.stats().steps - before),
                        reference_scan(literal, text, from),
                        "{pattern} from {from} in {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn long_literals_scan_in_linear_work() {
        let cost = |length: usize| {
            let mut ctx = context(None);
            let pattern = format!("(?i){}", "a".repeat(length));
            let program = Program::compile_limit(
                &mut ctx,
                Value::bytes(pattern.as_bytes()),
                1 << 15,
                "Regex.match",
            )
            .unwrap();
            // Near misses restart the literal at every position of the text.
            let mut text = [vec![b'A'; length - 1], vec![b'b']].concat().repeat(2);
            text.extend(vec![b'A'; length]);
            let before = ctx.stats().steps;
            let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
            let found = search
                .find(&mut ctx, program.view().unwrap(), &text, 0)
                .unwrap()
                .unwrap();
            assert_eq!(found[..2], [2 * length, 3 * length]);
            ctx.stats().steps - before
        };
        let (small, large) = (cost(4096), cost(8192));
        assert!(large < small * 9 / 4, "{small} then {large}");
        // The reference's 16 KiB case-insensitive literal fits the default quota.
        assert!(cost(16384) < 1_000_000);
    }

    #[test]
    fn literal_scans_observe_quotas_and_cancellation() {
        let text = vec![b'a'; 1 << 20];
        let pattern = Value::bytes(format!("{}b", "a".repeat(64)).as_bytes());
        for kind in [ErrorKind::Steps, ErrorKind::Cancelled] {
            let mut ctx = context(None);
            let program = Program::compile(&mut ctx, pattern.clone(), "Regex.match").unwrap();
            let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
            let steps = ctx.stats().steps;
            if kind == ErrorKind::Steps {
                ctx.options.limits.steps = Some(steps + 1000);
            } else {
                ctx.cancellation().cancel();
            }
            let error = search
                .find(&mut ctx, program.view().unwrap(), &text, 0)
                .unwrap_err();
            assert_eq!(error.kind, kind);
            // A failing chunk charge can overshoot the quota by one chunk.
            assert!(ctx.stats().steps <= steps + 1000 + (CHUNK / 64) as u64);
            assert_eq!(ctx.checkpoint().unwrap_err(), error);
        }
        // A prefix skip stops the same way when no thread is running.
        let mut ctx = context(None);
        let program = Program::compile(&mut ctx, Value::bytes(b"ab\\d"), "Regex.match").unwrap();
        let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
        ctx.cancellation().cancel();
        let error = search
            .find(&mut ctx, program.view().unwrap(), &text, 0)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
    }
}
