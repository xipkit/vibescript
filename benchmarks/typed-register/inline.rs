//! VIBE-317. Inline a bounded tree of pure integer calls into a loop or a
//! pooled iterator turn. Until commit, every calculation is disposable.
#![forbid(unsafe_code)]
use super::*;
use crate::bytecode::Function;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) static CALLS: AtomicU64 = AtomicU64::new(0);
pub(crate) static BLOCKS: AtomicU64 = AtomicU64::new(0);

enum Expr {
    Imm(i64),
    Add(u8, u8),
    Sub(u8, u8),
    Mul(u8, u8),
}

// Registers 0 and 1 are arguments, 2 is the optional captured accumulator.
#[derive(Default)]
pub(super) struct Plan {
    code: Vec<Expr>,
    result: u8,
    pub steps: u32,
    depth: usize,
    locals: usize,
    stack: usize,
    capture: Option<usize>,
    write: bool,
    finish: usize,
    arity: usize,
}

impl Plan {
    fn emit(&mut self, expr: Expr) -> Option<u8> {
        let r = self.code.len() + 3;
        if r >= 32 {
            return None;
        }
        self.code.push(expr);
        Some(r as u8)
    }

    /// Lowers a direct script call with the caller operands below its arguments.
    pub fn call(program: &Program, index: usize, arity: usize, below: usize) -> Option<Self> {
        let mut plan = Self::default();
        plan.stack = below + arity;
        plan.result = plan.lower(
            program,
            program.functions.get(index)?,
            [0, 1].get(..arity)?,
            1,
            below,
            0,
        )?;
        Some(plan)
    }

    fn block(program: &Program, f: &Function, arity: usize) -> Option<Self> {
        if !(1..=2).contains(&arity) || f.locals > 16 {
            return None;
        }
        let mut plan = Self {
            arity,
            ..Self::default()
        };
        plan.result = plan.lower(program, f, &[], 0, 0, 0)?;
        Some(plan)
    }

    fn lower(
        &mut self,
        program: &Program,
        f: &Function,
        args: &[u8],
        depth: usize,
        below: usize,
        live: usize,
    ) -> Option<u8> {
        if depth > 4 || f.initializer || f.instance || f.return_check.is_some() || f.returns_nil {
            return None;
        }
        let ops = f.instructions(program).ok()?;
        let mut slots = [None; 16];
        let mut ip = 0;
        let mut live = live;
        if depth > 0 {
            if args.len() != f.parameter_count() || f.locals as usize != args.len() {
                return None;
            }
            let proven = f.proven?;
            if !f.plain {
                ip = proven as usize;
            }
            for (slot, &r) in slots.iter_mut().zip(args) {
                *slot = Some(r);
            }
            // Call, enter, open_locals, copy arguments. Finish is below.
            self.steps += 2 + 2 * args.len() as u32;
            live += args.len();
            self.locals = self.locals.max(live);
            self.depth = self.depth.max(depth);
        } else {
            // Only the compiler's plain positional block prologue. BlockArg
            // pushes no temporary operand in simple::run for this pattern.
            let mut shadow = [false; 16];
            for _ in 0..self.arity {
                let Op::Shadow(slot) = *ops.get(ip)? else {
                    return None;
                };
                shadow[slot as usize] = true;
                ip += 1;
            }
            for arg in 0..self.arity {
                let [Op::BlockArg(i, _, last), Op::Store(n), Op::Pop] = ops.get(ip..ip + 3)? else {
                    return None;
                };
                if *i as usize != arg || *last != (arg + 1 == self.arity) || !shadow[*n as usize] {
                    return None;
                }
                slots[*n as usize] = Some(arg as u8);
                ip += 3;
            }
            self.steps += ip as u32;
        }
        let mut st = Vec::new();
        loop {
            if self.steps >= 64 {
                return None;
            }
            let op = *ops.get(ip)?;
            ip += 1;
            self.steps += 1;
            match op {
                Op::RootCall(_, false) => (),
                Op::Load(n) | Op::LoadOptional(n, _, _) if slots[n as usize].is_some() => {
                    st.push(slots[n as usize]?)
                }
                Op::Declare(n)
                | Op::LoadOptional(n, _, _)
                | Op::Store(n)
                | Op::AddStore(n, true)
                    if depth == 0 && slots[n as usize].is_none() =>
                {
                    let cap = f.capture(program, n as usize)?;
                    if cap.hops() != 1
                        || self
                            .capture
                            .replace(cap.slot())
                            .is_some_and(|v| v != cap.slot())
                    {
                        return None;
                    }
                    self.steps += 1;
                    match op {
                        Op::Declare(_) => (),
                        Op::LoadOptional(..) => st.push(2),
                        _ => {
                            if !matches!(ops.get(ip), Some(Op::Finish)) {
                                return None;
                            }
                            if matches!(op, Op::AddStore(..)) {
                                let (b, a) = (st.pop()?, st.pop()?);
                                st.push(self.emit(Expr::Add(a, b))?);
                            }
                            self.write = true;
                        }
                    }
                }
                Op::Constant(k) => {
                    let Kind::Int(x) = program.constants.get(k as usize)?.0 else {
                        return None;
                    };
                    self.steps += 1;
                    st.push(self.emit(Expr::Imm(x))?);
                }
                Op::Binary(op, true) => {
                    let (b, a) = (st.pop()?, st.pop()?);
                    st.push(self.emit(match op {
                        Operator::Add => Expr::Add(a, b),
                        Operator::Subtract => Expr::Sub(a, b),
                        Operator::Multiply => Expr::Mul(a, b),
                        _ => return None,
                    })?);
                }
                Op::Call(index, count) if count <= 2 => {
                    self.steps -= 1; // counted in the callee
                    let base = st.len().checked_sub(count as usize)?;
                    let result = self.lower(
                        program,
                        program.functions.get(index as usize)?,
                        &st[base..],
                        depth + 1,
                        below + base,
                        live,
                    )?;
                    st.truncate(base);
                    st.push(result);
                }
                Op::Finish if st.len() == 1 => {
                    if depth == 0 {
                        self.steps -= 1; // the pooled driver still owns Finish
                        self.finish = ip - 1;
                    }
                    return st.pop();
                }
                _ => return None,
            }
            self.stack = self.stack.max(below + st.len());
        }
    }

    /// Checks whether the stack engine could enter without growing a charged
    /// buffer or hitting the recursion limit.
    pub fn fits(&self, frames: usize, storage: &Storage, stack: &Buffer<Value>) -> bool {
        frames >= self.depth
            && storage.locals.data.capacity() - storage.locals.data.len() >= self.locals
            && stack.data.capacity() - stack.data.len() >= self.stack
    }

    /// Computes the result without side effects. Overflow requests replay.
    pub fn eval(&self, a: i64, b: i64, capture: i64) -> Option<i64> {
        let mut r = [0i64; 32];
        r[..3].copy_from_slice(&[a, b, capture]);
        for (i, expr) in self.code.iter().enumerate() {
            r[i + 3] = match *expr {
                Expr::Imm(v) => v,
                Expr::Add(x, y) => r[x as usize].checked_add(r[y as usize])?,
                Expr::Sub(x, y) => r[x as usize].checked_sub(r[y as usize])?,
                Expr::Mul(x, y) => r[x as usize].checked_mul(r[y as usize])?,
            };
        }
        Some(r[self.result as usize])
    }

    /// Runs a fresh turn after the ordinary iterator has yielded its arguments.
    /// No user code, allocation or capture write can precede a failed guard.
    pub fn turn(
        &self,
        ctx: &mut CallContext,
        outer: &[Frame],
        frame: &mut Frame,
        storage: &mut Storage,
        stack: &mut Buffer<Value>,
        frames: usize,
    ) -> Result<()> {
        if self.arity != frame.block_args()
            || !self.fits(frames, storage, stack)
            || ctx
                .steps
                .checked_add(self.steps.into())
                .is_none_or(|end| ctx.options.limits.steps.is_some_and(|limit| end > limit))
        {
            return Ok(());
        }
        let mut args = [0; 2];
        for (arg, v) in args.iter_mut().zip(&stack.data[frame.base()..]) {
            let Kind::Int(n) = v.0 else { return Ok(()) };
            *arg = n;
        }
        let mut capture = 0;
        let mut slot = 0;
        if let Some(n) = self.capture {
            let Some(parent) = frame.parent().and_then(|i| outer.get(i)) else {
                return Ok(());
            };
            slot = parent.local_base() + n;
            let Some(Some(Value(Kind::Int(x)))) = storage.locals.data.get(slot) else {
                return Ok(());
            };
            capture = *x;
        }
        let Some(value) = self.eval(args[0], args[1], capture) else {
            return Ok(());
        };
        ctx.charge_each(self.steps.into())?;
        if typed::ON.1 {
            BLOCKS.fetch_add(1, Relaxed);
        }
        if self.write {
            storage.locals.data[slot] = Some(Value::int(value));
        }
        stack.data.push(Value::int(value));
        frame.ip = self.finish;
        Ok(())
    }
}

/// Lowers a pooled block body once for successive turns of the iterator.
pub(super) fn block(program: &Program, f: &Function, arity: usize) -> Option<Plan> {
    Plan::block(program, f, arity)
}
