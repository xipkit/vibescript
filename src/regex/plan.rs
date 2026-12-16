use super::{
    parse::Assertion,
    program::{Instruction, Op},
    unicode,
};
use crate::{
    CallContext, Result,
    budget::{Buffer, CHUNK, Charge},
    checked::{Checked, convert},
};

/// Immutable search information shared by all imports of a compiled regex.
#[derive(Debug, Default)]
pub(super) struct Plan {
    pub anchored: bool,
    pub starts: Option<u128>,
    pub literal: Literal,
}

#[derive(Debug, Default)]
pub(super) struct Literal {
    /// Canonical runes and their Knuth-Morris-Pratt failure links.
    pub runes: Vec<u32>,
    pub table: Vec<u32>,
    pub fold: bool,
    /// A complete literal can return captures directly at these rune offsets.
    pub complete: bool,
    pub saves: Vec<(usize, usize)>,
}

impl Plan {
    /// Follows the straight-line prefix once, stopping at a change of folding mode.
    pub fn compile(
        ctx: &mut CallContext,
        instructions: &[Instruction],
        start: usize,
    ) -> Result<(Self, Option<Charge>)> {
        let mut runes = Buffer::empty();
        let mut saves = Buffer::empty();
        let mut fold = false;
        let mut pc = start;
        let mut last_save = None;
        let complete = loop {
            ctx.charge(1)?;
            let instruction = *instructions.at(pc)?;
            match instruction.op {
                Op::Save(slot) => {
                    if let Some(save) = last_save.replace((slot, runes.data.len())) {
                        saves.push(ctx, save)?;
                    }
                }
                Op::Rune(rune, mode) if runes.data.is_empty() || fold == mode => {
                    fold = mode;
                    runes.push(ctx, canonical(rune, fold))?;
                }
                Op::Match => break true,
                _ => break false,
            }
            pc = instruction.next;
        };
        if runes.data.is_empty() {
            return Ok((first(ctx, instructions, pc)?, None));
        }
        if complete {
            if let Some(save) = last_save {
                saves.push(ctx, save)?;
            }
        } else {
            saves = Buffer::empty();
        }
        let mut table = Buffer::empty();
        if runes.data.len() > 1 {
            table.ensure(ctx, runes.data.len())?;
            table.data.push(0);
            let mut matched = 0;
            for rune in runes.data.iter().skip(1) {
                ctx.charge(1)?;
                while matched > 0 && rune != runes.at(matched)? {
                    ctx.charge(1)?;
                    matched = *table.at(matched - 1)? as usize;
                }
                if rune == runes.at(matched)? {
                    matched += 1;
                }
                table.data.push(convert(matched)?);
            }
        }
        let (runes, mut storage) = runes.into_parts();
        let (table, links) = table.into_parts();
        let (saves, offsets) = saves.into_parts();
        Charge::merge(&mut storage, links);
        Charge::merge(&mut storage, offsets);
        let literal = Literal {
            runes,
            table,
            fold,
            complete,
            saves,
        };
        Ok((
            Self {
                literal,
                ..Self::default()
            },
            storage,
        ))
    }

    /// Counts all shared heap storage when importing the plan into another call.
    pub fn storage_bytes(&self) -> usize {
        (self.literal.runes.capacity() + self.literal.table.capacity()) * size_of::<u32>()
            + self.literal.saves.capacity() * size_of::<(usize, usize)>()
    }
}

/// Follows every non-consuming path to its first rune. A reachable match
/// permits an empty start. A BeginText path may start with any byte at zero,
/// but if every path requires it we can disable restarts entirely.
fn first(ctx: &mut CallContext, instructions: &[Instruction], start: usize) -> Result<Plan> {
    let mut visited = Buffer::<u8>::empty();
    let mut pending = Buffer::empty();
    let mut pc = start;
    let mut anchored = true;
    let mut mask = 0u128;
    loop {
        let instruction = *instructions.at(pc)?;
        if matches!(instruction.op, Op::Split) && visited.data.is_empty() {
            // Cycles require a split. Straight-line proofs need no marks.
            visited.ensure(ctx, instructions.len())?;
            for chunk in instructions.chunks(CHUNK) {
                ctx.work_bytes(chunk.len())?;
                visited.data.resize(visited.data.len() + chunk.len(), 0);
            }
        }
        let next = if !visited.data.is_empty() && std::mem::replace(visited.at_mut(pc)?, 1) != 0 {
            None
        } else {
            match instruction.op {
                Op::Fail => None,
                Op::Assert(Assertion::BeginText) => {
                    mask = u128::MAX;
                    None
                }
                Op::Split => {
                    pending.push(ctx, instruction.alternate)?;
                    Some(instruction.next)
                }
                Op::Save(_) | Op::Assert(_) => Some(instruction.next),
                Op::Match => return Ok(Plan::default()),
                op => {
                    anchored = false;
                    mask |= match op {
                        Op::Class(class) => class.ascii(),
                        Op::Rune(rune, fold) => {
                            let first = canonical(rune, fold);
                            let mut bits = 1u128.checked_shl(first).unwrap_or(0);
                            if fold && (65..=90).contains(&first) {
                                bits |= 1 << (first + 32);
                            }
                            bits
                        }
                        Op::Any(false) => !(1 << b'\n'),
                        _ => u128::MAX,
                    };
                    None
                }
            }
        };
        if !anchored && mask == u128::MAX {
            return Ok(Plan::default());
        }
        let Some(next) = next.or_else(|| pending.data.pop()) else {
            return Ok(Plan {
                anchored,
                starts: (!anchored).then_some(mask),
                ..Plan::default()
            });
        };
        pc = next;
        ctx.charge(1)?;
    }
}

/// Returns the least member of a rune's case-folding orbit, or the rune itself
/// without folding. Two runes match under folding exactly when these agree.
pub(super) fn canonical(rune: u32, fold: bool) -> u32 {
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
