use super::{
    parse::Assertion,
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

pub(crate) struct Search {
    current: Buffer<Thread>,
    next: Buffer<Thread>,
    visited: Buffer<u32>,
    actions: Buffer<Action>,
    pool: Buffer<Buffer<usize>>,
    epoch: u32,
    slots: usize,
    literal: Literal,
    anchored: bool,
    reuse_workspace: bool,
}

/// Takes idle storage only at an allocation the fresh search would make.
/// Every other buffer remains on the context for quota reclamation.
fn reuse_buffer<T>(
    ctx: &mut CallContext,
    buffer: &mut Buffer<T>,
    capacity: usize,
    select: impl FnOnce(&mut Search) -> &mut Buffer<T>,
) -> Result<()> {
    if buffer.data.capacity() == 0
        && capacity != 0
        && let Some(idle) = ctx.regex_search.as_mut().map(select)
        && idle.data.capacity() == capacity
    {
        *buffer = std::mem::replace(idle, Buffer::empty());
        buffer.data.clear();
        ctx.checkpoint()?;
    }
    Ok(())
}

fn push_buffer<T>(
    ctx: &mut CallContext,
    buffer: &mut Buffer<T>,
    value: T,
    reuse: bool,
    select: impl FnOnce(&mut Search) -> &mut Buffer<T>,
) -> Result<()> {
    if reuse {
        reuse_buffer(ctx, buffer, Buffer::<T>::initial_capacity(), select)?;
    }
    buffer.push(ctx, value)
}

/// Proves that every path to a rune or a match passes BeginText first. Other
/// assertions may fail, so following them unconditionally is conservative.
/// The search reuses these visited marks by starting with a later epoch.
fn anchored(
    ctx: &mut CallContext,
    program: View<'_>,
    start: usize,
    visited: &mut [u32],
) -> Result<bool> {
    let mut pending = Buffer::empty();
    let mut pc = start;
    loop {
        let next = if *visited.at(pc)? == 0 {
            *visited.at_mut(pc)? = 1;
            let instruction = *program.instructions.at(pc)?;
            match instruction.op {
                Op::Fail | Op::Assert(Assertion::BeginText) => None,
                Op::Split => {
                    pending.push(ctx, instruction.alternate)?;
                    Some(instruction.next)
                }
                Op::Save(_) | Op::Assert(_) => Some(instruction.next),
                _ => return Ok(false),
            }
        } else {
            None
        };
        let Some(next) = next.or_else(|| pending.data.pop()) else {
            return Ok(true);
        };
        pc = next;
        ctx.charge(1)?;
    }
}

/// The runes every match starts with, found by following the program's
/// straight-line prefix. A pattern that is only this literal is matched by
/// scanning for it alone; otherwise the scan skips positions where no match
/// can start while no thread is running. Either way the text is read in
/// linear time, like RE2's literal prefix search.
struct Literal {
    /// Canonical runes: under case folding, the least member of each orbit.
    runes: Buffer<u32>,
    /// Knuth-Morris-Pratt failure links over `runes`.
    table: Buffer<u32>,
    fold: bool,
    /// Whether a match is exactly the literal, with these capture slots
    /// recorded at these rune offsets, in program order.
    complete: bool,
    saves: Buffer<(usize, usize)>,
}

/// Returns the least member of a rune's case-folding orbit, or the rune itself
/// without folding. Two runes match under folding exactly when these agree.
fn canonical(rune: u32, fold: bool) -> u32 {
    if rune < 128 {
        // An ASCII letter's orbit starts at its upper case, one bit away; the
        // non-ASCII members of the K and S orbits are larger than both
        // letters. Arithmetic rather than a test of `fold`, since the scan
        // does this for every ASCII byte.
        let lower = (u32::from(b'a')..=u32::from(b'z')).contains(&rune);
        rune ^ (u32::from(lower & fold) << 5)
    } else if fold {
        least(rune)
    } else {
        rune
    }
}

/// Walks a non-ASCII rune's case-folding orbit for its least member. Out of
/// line, so that `canonical` stays a few instructions wherever it is inlined.
#[inline(never)]
fn least(rune: u32) -> u32 {
    let mut least = rune;
    let mut current = unicode::fold(rune);
    while current != rune {
        least = least.min(current);
        current = unicode::fold(current);
    }
    least
}

/// Finds the shared literal prefix or proves a text anchor. The anchor proof
/// starts at the already charged instruction where the literal prefix ends.
fn prefix(
    ctx: &mut CallContext,
    program: View<'_>,
    visited: &mut [u32],
    literal: &mut Literal,
    reuse_workspace: bool,
) -> Result<bool> {
    // Many prefixes end at the first capture's body. Keep its save inline
    // until another save or a complete literal makes the table necessary.
    let mut last_save = None;
    let mut pc = program.start;
    loop {
        ctx.charge(1)?;
        let instruction = *program.instructions.at(pc)?;
        match instruction.op {
            Op::Save(slot) => {
                if let Some(save) = last_save.replace((slot, literal.runes.data.len())) {
                    push_buffer(ctx, &mut literal.saves, save, reuse_workspace, |idle| {
                        &mut idle.literal.saves
                    })?;
                }
            }
            Op::Rune(rune, fold) if literal.runes.data.is_empty() || fold == literal.fold => {
                literal.fold = fold;
                push_buffer(
                    ctx,
                    &mut literal.runes,
                    canonical(rune, fold),
                    reuse_workspace,
                    |idle| &mut idle.literal.runes,
                )?;
            }
            Op::Match => {
                literal.complete = true;
                break;
            }
            _ => break,
        }
        pc = instruction.next;
    }
    if literal.runes.data.is_empty() {
        literal.saves = Buffer::empty();
        return anchored(ctx, program, pc, visited);
    }
    if literal.complete {
        if let Some(save) = last_save {
            push_buffer(ctx, &mut literal.saves, save, reuse_workspace, |idle| {
                &mut idle.literal.saves
            })?;
        }
    } else {
        literal.saves = Buffer::empty();
    }
    let runes = &literal.runes.data;
    if reuse_workspace {
        reuse_buffer(ctx, &mut literal.table, runes.len(), |idle| {
            &mut idle.literal.table
        })?;
    }
    literal.table.ensure(ctx, runes.len())?;
    literal.table.data.push(0);
    let mut matched = 0;
    for rune in runes.iter().skip(1) {
        ctx.charge(1)?;
        while matched > 0 && rune != runes.at(matched)? {
            ctx.charge(1)?;
            matched = *literal.table.at(matched - 1)? as usize;
        }
        if rune == runes.at(matched)? {
            matched += 1;
        }
        literal.table.data.push(convert(matched)?);
    }
    Ok(false)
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
        let runes = &self.runes.data;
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
    fn empty() -> Self {
        Self {
            current: Buffer::empty(),
            next: Buffer::empty(),
            visited: Buffer::empty(),
            actions: Buffer::empty(),
            pool: Buffer::empty(),
            epoch: 1,
            slots: 2,
            literal: Literal {
                runes: Buffer::empty(),
                table: Buffer::empty(),
                fold: false,
                complete: false,
                saves: Buffer::empty(),
            },
            anchored: false,
            reuse_workspace: false,
        }
    }

    /// Prepares independent search state for a program.
    pub(super) fn new(ctx: &mut CallContext, program: View<'_>, captures: bool) -> Result<Self> {
        let mut search = Self::empty();
        search.prepare(ctx, program, captures)?;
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
        let mut search = Self::empty();
        search.reuse_workspace = true;
        let found = search
            .prepare(ctx, program, captures)
            .and_then(|()| search.find(ctx, program, text, from));
        let found = match found {
            Ok(found) => found,
            Err(err) => {
                ctx.regex_search = None;
                return Err(err);
            }
        };
        if search.pool.data.capacity() == 0
            && let Some(pool) = search.idle_pool(ctx)
        {
            search.pool = std::mem::replace(pool, Buffer::empty());
        }
        ctx.regex_search = Some(search);
        let result = finish(ctx, found.as_deref());
        if result.is_err() {
            ctx.regex_search = None;
        } else if let Some(found) = found {
            found.retain(ctx);
        }
        result
    }

    fn prepare(&mut self, ctx: &mut CallContext, program: View<'_>, captures: bool) -> Result<()> {
        self.slots = if captures { 2 * program.names.len() } else { 2 };
        if self.reuse_workspace {
            reuse_buffer(ctx, &mut self.visited, program.instructions.len(), |idle| {
                &mut idle.visited
            })?;
        }
        self.visited.ensure(ctx, program.instructions.len())?;
        for chunk in program.instructions.chunks(4096 / size_of::<u32>()) {
            ctx.work_bytes(chunk.len() * size_of::<u32>())?;
            self.visited
                .data
                .resize(self.visited.data.len() + chunk.len(), 0);
        }
        self.anchored = prefix(
            ctx,
            program,
            &mut self.visited.data,
            &mut self.literal,
            self.reuse_workspace,
        )?;
        Ok(())
    }

    /// Matches a pattern that is exactly its literal, filling captures at the
    /// rune offsets where the program saves them.
    fn find_literal(
        &mut self,
        ctx: &mut CallContext,
        text: &[u8],
        from: usize,
    ) -> Result<Option<Captures>> {
        let Some((start, end)) = self.literal.scan(ctx, text, from)? else {
            return Ok(None);
        };
        let mut captures = self.captures(ctx)?;
        *captures.indices_mut().at_mut(0)? = start;
        *captures.indices_mut().at_mut(1)? = end;
        let mut position = start;
        let mut offset = 0;
        for &(slot, runes) in &self.literal.saves.data {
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
            .filter(|idle| self.reuse_workspace && idle.slots == self.slots)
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
                .is_some_and(|groups| groups.data.capacity() == self.slots)
            && let Some(groups) = pool.data.pop()
        {
            ctx.checkpoint()?;
            return Ok(groups);
        }
        // Take the spare only where a fresh buffer would need this capacity.
        if ctx.regex_captures.data.capacity() == self.slots {
            return Ok(std::mem::replace(&mut ctx.regex_captures, Buffer::empty()));
        }
        Ok(Buffer::empty())
    }

    fn recycle(&mut self, ctx: &mut CallContext, captures: Captures) -> Result<()> {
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
        mut captures: Captures,
        boundary: Boundary,
    ) -> Result<()> {
        let Boundary {
            position,
            before,
            after,
        } = boundary;
        let indices = captures.indices_mut();
        push_buffer(
            ctx,
            &mut self.actions,
            Action::Visit(pc),
            self.reuse_workspace,
            |idle| &mut idle.actions,
        )?;
        while let Some(action) = self.actions.data.pop() {
            ctx.charge(1)?;
            match action {
                Action::Restore(slot, value) => *indices.at_mut(slot)? = value,
                Action::Visit(pc) => {
                    if *self.visited.at(pc)? == self.epoch {
                        continue;
                    }
                    *self.visited.at_mut(pc)? = self.epoch;
                    let instruction = *program.instructions.at(pc)?;
                    match instruction.op {
                        Op::Fail => (),
                        Op::Split => {
                            self.actions
                                .push(ctx, Action::Visit(instruction.alternate))?;
                            self.actions.push(ctx, Action::Visit(instruction.next))?;
                        }
                        Op::Save(slot) => {
                            if slot < self.slots {
                                self.actions
                                    .push(ctx, Action::Restore(slot, *indices.at(slot)?))?;
                                *indices.at_mut(slot)? = position;
                            }
                            self.actions.push(ctx, Action::Visit(instruction.next))?;
                        }
                        Op::Assert(assertion) => {
                            if assertion.matches(position, before, after) {
                                self.actions.push(ctx, Action::Visit(instruction.next))?;
                            }
                        }
                        _ => {
                            let saved = if let &[start, end] = &*indices {
                                ctx.work_bytes(size_of_val(indices))?;
                                Captures::Span([start, end])
                            } else {
                                let mut saved = self.capture_buffer(ctx)?;
                                saved.data.clear();
                                saved.extend(ctx, indices)?;
                                Captures::Groups(saved)
                            };
                            push_buffer(
                                ctx,
                                &mut self.next,
                                Thread {
                                    pc,
                                    captures: saved,
                                },
                                self.reuse_workspace,
                                |idle| {
                                    if idle.next.data.capacity()
                                        == Buffer::<Thread>::initial_capacity()
                                    {
                                        &mut idle.next
                                    } else {
                                        &mut idle.current
                                    }
                                },
                            )?;
                        }
                    }
                }
            }
        }
        self.recycle(ctx, captures)
    }

    /// Finds the first match at or after `from`, with byte offsets for its captures.
    pub(super) fn find(
        &mut self,
        ctx: &mut CallContext,
        program: View<'_>,
        text: &[u8],
        from: usize,
    ) -> Result<Option<Captures>> {
        self.current.data.clear();
        self.next.data.clear();
        if from > text.len() || (self.anchored && from > 0) {
            return Ok(None);
        }
        if !self.literal.runes.data.is_empty() && self.literal.complete {
            return self.find_literal(ctx, text, from);
        }
        self.advance_epoch(ctx)?;
        let mut position = from;
        let mut before = if from == 0 {
            None
        } else {
            Some(previous(text, from)?)
        };
        let mut best = None;
        loop {
            ctx.checkpoint()?;
            debug_assert!(!self.anchored || position == 0 || !self.next.data.is_empty());
            if best.is_none() && self.next.data.is_empty() && !self.literal.runes.data.is_empty() {
                // With no thread running, a match can only start where the literal does.
                let Some((start, _)) = self.literal.scan(ctx, text, position)? else {
                    return Ok(None);
                };
                if start != position {
                    position = start;
                    before = Some(previous(text, start)?);
                }
            }
            let (after, width) = if position < text.len() {
                let (rune, width, _) = scan::rune(text.tail(position)?);
                (Some(rune as u32), width)
            } else {
                (None, 0)
            };
            if best.is_none() && (!self.anchored || position == 0) {
                let mut captures = self.captures(ctx)?;
                *captures.indices_mut().at_mut(0)? = position;
                self.add(
                    ctx,
                    program,
                    program.start,
                    captures,
                    Boundary {
                        position,
                        before,
                        after,
                    },
                )?;
            }
            std::mem::swap(&mut self.current, &mut self.next);
            self.advance_epoch(ctx)?;
            let following = if position + width < text.len() {
                Some(scan::rune(text.tail(position + width)?).0 as u32)
            } else {
                None
            };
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
                let accepts = match (after, instruction.op) {
                    (Some(rune), Op::Rune(expected, fold)) => {
                        unicode::folded(rune, fold, |point| point == expected)
                    }
                    (Some(rune), Op::Class(class)) => class.matches(ctx, program.parts, rune)?,
                    (Some(rune), Op::Any(newline)) => newline || rune != '\n' as u32,
                    _ => false,
                };
                if accepts {
                    self.add(
                        ctx,
                        program,
                        instruction.next,
                        thread.captures,
                        Boundary {
                            position: position + width,
                            before: after,
                            after: following,
                        },
                    )?;
                } else {
                    self.recycle(ctx, thread.captures)?;
                }
            }
            self.current = current;
            if position == text.len()
                || ((self.anchored || best.is_some()) && self.next.data.is_empty())
            {
                return Ok(best);
            }
            position += width;
            before = after;
        }
    }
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
        program.start = usize::MAX;
        let error = Search::new(&mut ctx, program.view().unwrap(), false)
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("out of range"));

        let program = Program::compile(&mut ctx, Value::bytes(b"aab"), "Regex.match").unwrap();
        let mut search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
        let literal = &mut search.literal;
        literal.table.data.fill(u32::MAX);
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
            let search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
            assert_eq!(search.anchored, expected, "{pattern}");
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
                    let mut plain = Search::new(&mut ctx, view, captures).unwrap();
                    plain.anchored = false;
                    plain.literal.runes.data.clear();
                    for from in 0..=text.len() + 1 {
                        let fast = fast.find(&mut ctx, view, text, from).unwrap();
                        let plain = plain.find(&mut ctx, view, text, from).unwrap();
                        assert_eq!(
                            fast.as_deref(),
                            plain.as_deref(),
                            "{pattern} from {from} in {text:?}"
                        );
                    }
                    assert_eq!(
                        matches(&mut ctx, &mut fast, view, text),
                        matches(&mut ctx, &mut plain, view, text),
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
            let mut plain = Search::new(&mut ctx, view, captures).unwrap();
            plain.anchored = false;
            let before = ctx.stats().steps;
            assert!(fast.find(&mut ctx, view, &text, 0).unwrap().is_none());
            let fast_steps = ctx.stats().steps - before;
            let before = ctx.stats().steps;
            assert!(plain.find(&mut ctx, view, &text, 0).unwrap().is_none());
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
                    let mut plain = Search::new(&mut ctx, view, captures).unwrap();
                    plain.literal.runes.data.clear();
                    assert_eq!(
                        matches(&mut ctx, &mut fast, view, &text),
                        matches(&mut ctx, &mut plain, view, &text),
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
        let runes = &literal.runes.data;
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
                let next = literal.table.data[matched - 1] as usize;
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
            let search = Search::new(&mut ctx, program.view().unwrap(), false).unwrap();
            let literal = &search.literal;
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
