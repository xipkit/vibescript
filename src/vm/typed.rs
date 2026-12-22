//! Scratch prototype (VIBE-316): typed register tier for numeric loops.
#![allow(missing_docs, clippy::all)]
use super::*;
use crate::bytecode::{Extended, Function, Method, Operator};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Debug)]
enum T { I, F, B, N }
#[derive(Clone, Copy, PartialEq, Debug)]
enum C { S(T), Unset, Dyn, Obj }
#[derive(Clone, Copy, PartialEq, Debug)]
enum V { R(u8, T), Imm(i64), ImmF(u64), Bool(bool), Nil, Arr(u8), Dead, Range(Opnd, Opnd, bool), Lit(u32), Addr(u8) }
#[derive(Clone, Copy, PartialEq, Debug)]
enum Opnd { R(u8), I(i64) }
#[derive(Clone, Copy, PartialEq, Debug)]
enum K { Lt, Le, Gt, Ge, Eq, Ne }

#[derive(Clone, Copy, Debug)]
enum Ir {
    Fuel(i32, u32), Refund(u32),
    Mov(u8, u8), MovI(u8, i32), MovK(u8, u32),
    Tag(u8, u8), Guard(u8, u8, u32), DeclDyn(u8),
    AddRR(u8, u8, u8, u32), AddRI(u8, u8, i32, u32), SubRR(u8, u8, u8, u32),
    MulRR(u8, u8, u8, u32), MulRI(u8, u8, i32, u32),
    FDivRR(u8, u8, u8, u32), FDivRI(u8, u8, i32, u32), ModRR(u8, u8, u8, u32), ModRI(u8, u8, i32, u32),
    DivRR(u8, u8, u8, u32), Neg(u8, u8, u32), Not(u8, u8), Abs(u8, u8, u32),
    FAdd(u8, u8, u8), FSub(u8, u8, u8), FMul(u8, u8, u8), FDiv(u8, u8, u8), FNeg(u8, u8),
    // Jump when the comparison is false.
    LtRR(u8, u8, u32), LeRR(u8, u8, u32), EqRR(u8, u8, u32), NeRR(u8, u8, u32),
    LtRI(u8, i32, u32), LeRI(u8, i32, u32), GtRI(u8, i32, u32), GeRI(u8, i32, u32), EqRI(u8, i32, u32), NeRI(u8, i32, u32),
    FCmpJ(K, u8, u8, u32), SetCmp(K, bool, u8, u8, u8),
    JFalse(u8, u32), JTrue(u8, u32), Jump(u32),
    Fetch(u8, u8, u8, u32), FetchF(u8, u8, u8, u32), FetchOff(u8, u8, u8, i32, u32), Len(u8, u8, u32),
    PushI(u8, u8, u32), PushF(u8, u8, u32),
    Clamp(u8, u8, u8, u8, u32),
    StartRange(u32), StartWhile(u32), EndLoop(u8),
    /// Advances region loop `.1`, jumping when it is exhausted.
    Iter(u8, u8, u32), IterArr(u8, u8, u32, u32),
    Exit(u32), NewArr(u8, u32),
}
#[derive(Debug)]
struct Snap { ip: u32, refund: u32, stack: Vec<V>, loops: u8 }
#[derive(Debug)]
struct Start { from: Opnd, to: Opnd, exclusive: bool, ip: u32, next: u32, end: u32, depth: u8, expression: bool, items: Option<Vec<V>>, snap: u32 }
struct Region {
    code: Vec<Ir>, snaps: Vec<Snap>, starts: Vec<Start>, consts: Vec<i64>,
    classes: Vec<C>, written: Vec<u8>, entries: std::cell::Cell<u64>, exits: std::cell::Cell<u64>, off: std::cell::Cell<bool>,
}
enum Fail { Restart, No(&'static str) }
type R<X> = std::result::Result<X, Fail>;

struct Comp<'a> {
    program: &'a Program, storage: &'a Storage, base: usize, ops: &'a [Op],
    classes: Vec<C>, code: Vec<Ir>, snaps: Vec<Snap>, starts: Vec<Start>, consts: Vec<i64>,
    st: Vec<V>, cost: u32, credit: u32, credit_at: u32, fuel_at: usize, block_snaps: usize,
    labels: HashMap<usize, (usize, Option<Vec<V>>)>, patches: Vec<(usize, usize)>,
    stubs: Vec<(usize, usize, u32)>, // code index of branch, target ip, extra cost
    loops: Vec<(usize, usize, bool)>, // next, end, array source
    live: bool, written: HashSet<u8>, targets: HashSet<usize>, wanted: HashSet<usize>, lits: Vec<Vec<V>>, locals: usize, known: HashMap<u8, T>,
    end: usize,
}
const CLAMP: u32 = 0; // extra steps beyond the instruction, calibrated
const SHOVEL: u32 = 2;
const NEXT: u32 = 0;
const POLL: u64 = 16;
const EMPTY: u32 = 3;

impl<'a> Comp<'a> {
    fn emit(&mut self, i: Ir) -> usize { self.code.push(i); self.code.len() - 1 }
    fn stack_reg(&self, i: usize) -> R<u8> {
        u8::try_from(self.locals + i).ok().filter(|&r| r < 224).ok_or(Fail::No("registers"))
    }
    fn block(&mut self) {
        // closes the current block and opens another
        self.close();
        self.fuel_at = self.code.len();
        self.block_snaps = self.snaps.len();
        self.code.push(Ir::Fuel(0, 0));
        self.cost = 0;
        self.credit_at = std::mem::take(&mut self.credit);
    }
    fn close(&mut self) {
        if self.fuel_at == usize::MAX { return; }
        let total = self.cost;
        for s in &mut self.snaps[self.block_snaps..] { s.refund = total - s.refund; }
        if let Ir::Fuel(c, _) = &mut self.code[self.fuel_at] { *c = total as i32 - self.credit_at as i32; }
        self.fuel_at = usize::MAX;
    }
    fn open(&mut self, ip: usize) -> R<()> {
        self.block();
        let s = self.snap(ip)?;
        let at = self.fuel_at;
        if let Ir::Fuel(_, x) = &mut self.code[at] { *x = s; }
        Ok(())
    }
    fn snap(&mut self, ip: usize) -> R<u32> {
        if self.st.iter().any(|v| matches!(v, V::Range(..) | V::Lit(_))) { return Err(Fail::No("range live at deopt")); }
        self.snaps.push(Snap { ip: ip as u32, refund: self.cost, stack: self.st.clone(), loops: self.loops.len() as u8 });
        Ok(self.snaps.len() as u32 - 1)
    }
    fn konst(&mut self, d: u8, v: i64) {
        if let Ok(i) = i32::try_from(v) { self.emit(Ir::MovI(d, i)); }
        else { self.consts.push(v); let k = self.consts.len() as u32 - 1; self.emit(Ir::MovK(d, k)); }
    }
    fn put(&mut self, d: u8, v: V) -> R<T> {
        Ok(match v {
            V::R(r, t) => { if r != d { self.emit(Ir::Mov(d, r)); } t }
            V::Imm(i) => { self.konst(d, i); T::I }
            V::ImmF(b) => { self.konst(d, b as i64); T::F }
            V::Bool(b) => { self.emit(Ir::MovI(d, b as i32)); T::B }
            V::Nil => T::N,
            _ => return Err(Fail::No("value cannot move")),
        })
    }
    fn reg(&mut self, v: V, pos: usize) -> R<(u8, T)> {
        match v {
            V::R(r, t) => Ok((r, t)),
            v => { let d = 224 + (pos as u8 % 24); let t = self.put(d, v)?; Ok((d, t)) }
        }
    }
    /// Whether the value on top at `ip` is dropped unread.
    fn dead_top(&self, mut ip: usize) -> bool {
        for _ in 0..200 {
            match self.ops.get(ip) {
                Some(Op::Declare(_)) => ip += 1,
                Some(Op::Pop | Op::LoopBody) => return true,
                Some(Op::Jump(t)) => ip = *t as usize,
                _ => return false,
            }
        }
        false
    }
    /// Moves the stack to its canonical registers for the label at `ip`.
    fn flush(&mut self, ip: usize) -> R<()> {
        let n = self.st.len();
        for i in 0..n {
            let d = self.stack_reg(i)?;
            let v = self.st[i];
            if i + 1 == n && self.dead_top(ip) { self.st[i] = V::Dead; continue; }
            if matches!(v, V::Arr(_) | V::Addr(_)) { continue; }
            if matches!(v, V::Dead) { return Err(Fail::No("dead value read")); }
            let t = self.put(d, v)?;
            if t == T::N { return Err(Fail::No("nil at join")); }
            self.st[i] = V::R(d, t);
        }
        let st = self.st.clone();
        let l = self.labels.entry(ip).or_insert((usize::MAX, None));
        match &l.1 {
            None => l.1 = Some(st),
            Some(old) if *old == st => (),
            _ => return Err(Fail::No("join types differ")),
        }
        Ok(())
    }
    fn branch(&mut self, at: usize, ip: usize) { self.patches.push((at, ip)); }
    fn class_write(&mut self, n: u8, t: T) -> R<()> {
        match self.classes[n as usize] {
            C::S(x) if x == t => (),
            C::Obj => return Err(Fail::No("object local")),
            C::Dyn => {
                let tag = match t { T::I => 1, T::F => 2, T::B => 3, T::N => 4 };
                self.emit(Ir::Tag(n, tag));
            }
            _ => { self.classes[n as usize] = C::Dyn; return Err(Fail::Restart); }
        }
        self.written.insert(n);
        self.known.insert(n, t);
        Ok(())
    }
    fn store(&mut self, n: u8, v: V) -> R<V> {
        // Values below that still name the local move out of its way.
        for i in 0..self.st.len() {
            if let V::R(r, t) = self.st[i] && r == n {
                let d = self.stack_reg(i)?; self.emit(Ir::Mov(d, r)); self.st[i] = V::R(d, t);
            }
        }
        if self.classes[n as usize] == C::Obj { return Err(Fail::No("object local")); }
        let t = self.put(n, v)?;
        self.class_write(n, t)?;
        Ok(match v { V::R(..) => V::R(n, t), v => v })
    }
    fn exit(&mut self, ip: usize) -> R<()> {
        let s = self.snap(ip)?; self.emit(Ir::Exit(s)); self.live = false; Ok(())
    }
    /// Where a known boolean on top at `ip` leads, and the steps on the way.
    fn thread(&self, mut ip: usize, v: bool) -> Option<(usize, u32)> {
        let mut cost = 0;
        for _ in 0..50 {
            match self.ops.get(ip)? {
                Op::JumpFalse(t) => return Some((if v { ip + 1 } else { *t as usize }, cost + 1)),
                Op::JumpTrue(t) => return Some((if v { *t as usize } else { ip + 1 }, cost + 1)),
                Op::LoopTest => return Some((if v { ip + 1 } else { self.loops.last()?.1 }, cost + 1)),
                Op::Dup => {
                    let (t, taken) = match self.ops.get(ip + 1)? {
                        Op::JumpFalse(t) => (*t, !v), Op::JumpTrue(t) => (*t, v), _ => return None };
                    if !matches!(self.ops.get(ip + 2)?, Op::Pop) { return None; }
                    cost += 2;
                    if taken { ip = t as usize; } else { return Some((ip + 3, cost + 1)); }
                }
                _ => return None,
            }
        }
        None
    }
    /// Emits a jump taken when the comparison is false.
    fn cmp_jump(&mut self, k: K, a: V, b: V, target: usize) -> R<()> {
        let float = matches!(a, V::R(_, T::F) | V::ImmF(_));
        let p = self.st.len();
        let at = if float {
            let (x, _) = self.reg(a, p)?; let (y, _) = self.reg(b, p + 1)?;
            self.emit(Ir::FCmpJ(k, x, y, 0))
        } else if let V::Imm(i) = b && let Ok(i) = i32::try_from(i) {
            let (x, _) = self.reg(a, p)?;
            self.emit(match k { K::Lt => Ir::LtRI(x, i, 0), K::Le => Ir::LeRI(x, i, 0), K::Gt => Ir::GtRI(x, i, 0), K::Ge => Ir::GeRI(x, i, 0), K::Eq => Ir::EqRI(x, i, 0), K::Ne => Ir::NeRI(x, i, 0) })
        } else {
            let (x, _) = self.reg(a, p)?; let (y, _) = self.reg(b, p + 1)?;
            self.emit(match k { K::Lt => Ir::LtRR(x, y, 0), K::Le => Ir::LeRR(x, y, 0), K::Gt => Ir::LtRR(y, x, 0), K::Ge => Ir::LeRR(y, x, 0), K::Eq => Ir::EqRR(x, y, 0), K::Ne => Ir::NeRR(x, y, 0) })
        };
        self.branch(at, target);
        Ok(())
    }
    fn negate(k: K) -> K { match k { K::Lt => K::Ge, K::Le => K::Gt, K::Gt => K::Le, K::Ge => K::Lt, K::Eq => K::Ne, K::Ne => K::Eq } }

    fn compare(&mut self, ip: usize, k: K, a: V, b: V) -> R<usize> {
        let float = matches!(a, V::R(_, T::F) | V::ImmF(_));
        let next = ip + 1;
        if !self.targets.contains(&next) && !float {
            // [Dup, JumpX(t), Pop]: a short-circuit operand
            if let (Some(Op::Dup), Some(j), Some(Op::Pop)) = (self.ops.get(next), self.ops.get(next + 1), self.ops.get(next + 2)) {
                let (t, on) = match j { Op::JumpFalse(t) => (*t as usize, false), Op::JumpTrue(t) => (*t as usize, true), _ => return Err(Fail::No("dup")) };
                if let Some((dest, extra)) = self.thread(t, on) {
                    if !self.targets.contains(&dest) { self.wanted.insert(dest); return Err(Fail::Restart); }
                    self.cost += 2;
                    self.flush_below(dest)?;
                    let kk = if on { Self::negate(k) } else { k };
                    let at = self.code.len();
                    self.cmp_jump(kk, a, b, usize::MAX)?;
                    let at = self.code.len().max(at + 1) - 1;
                    self.patches.pop();
                    self.patches.push((at, dest)); self.cost += extra; self.credit = extra;
                    self.st.push(V::Bool(!on)); self.open(next + 2)?; self.st.pop();
                    self.cost += 1;
                    return Ok(next + 3);
                }
            }
            match self.ops.get(next) {
                Some(Op::JumpFalse(t)) => {
                    let t = *t as usize; self.cost += 1; self.flush(t)?;
                    self.cmp_jump(k, a, b, t)?; self.open(next + 1)?; return Ok(next + 1);
                }
                Some(Op::JumpTrue(t)) => {
                    let t = *t as usize; self.cost += 1; self.flush(t)?;
                    self.cmp_jump(Self::negate(k), a, b, t)?; self.open(next + 1)?; return Ok(next + 1);
                }
                Some(Op::LoopTest) => {
                    let t = self.loops.last().ok_or(Fail::No("test"))?.1; self.cost += 1; self.flush(t)?;
                    self.cmp_jump(k, a, b, t)?; self.open(next + 1)?; return Ok(next + 1);
                }
                _ => (),
            }
        }
        let p = self.st.len();
        let (x, _) = self.reg(a, p)?; let (y, _) = self.reg(b, p + 1)?;
        let d = self.stack_reg(p)?;
        self.emit(Ir::SetCmp(k, float, d, x, y));
        self.st.push(V::R(d, T::B));
        Ok(next)
    }
    fn flush_below(&mut self, ip: usize) -> R<()> { self.flush(ip) }
    fn opnd(v: V) -> R<Opnd> { match v { V::R(r, T::I) => Ok(Opnd::R(r)), V::Imm(i) => Ok(Opnd::I(i)), _ => Err(Fail::No("range endpoint")) } }

    fn read(&mut self, n: u8, ip: usize) -> R<Option<V>> {
        Ok(Some(match self.classes[n as usize] {
            C::S(T::N) => V::Nil,
            C::S(t) => V::R(n, t),
            C::Dyn => {
                let t = *self.known.get(&n).unwrap_or(&T::I);
                if !self.known.contains_key(&n) {
                    let s = self.snap(ip)?;
                    self.emit(Ir::Guard(n, match t { T::I => 1, T::F => 2, T::B => 3, T::N => 4 }, s));
                    self.known.insert(n, t);
                }
                if t == T::N { V::Nil } else { V::R(n, t) }
            }
            C::Obj => match self.storage.locals.data[self.base + n as usize] {
                Some(Value(Kind::Array(_))) => V::Arr(n),
                _ => return Ok(None),
            },
            C::Unset => return Ok(None),
        }))
    }

    fn run(&mut self, head: usize, end: usize) -> R<()> {
        self.live = true;
        self.labels.insert(head, (usize::MAX, Some(Vec::new())));
        let mut ip = head;
        self.fuel_at = usize::MAX;
        while ip < end {
            if self.targets.contains(&ip) || ip == head {
                if self.live && ip != head { self.flush(ip)?; }
                match self.labels.get(&ip).and_then(|l| l.1.clone()) {
                    Some(st) => {
                        self.st = st;
                        self.close();
                        if let Some(l) = self.labels.get_mut(&ip) { l.0 = self.code.len(); }
                        self.live = true;
                        self.known.clear();
                        self.fuel_at = usize::MAX;
                        self.open_dead(ip)?;
                    }
                    _ => self.live = false,
                }
            }
            if !self.live { self.track_dead(ip); ip += 1; continue; }
            ip = self.one(ip)?;
        }
        if self.live { return Err(Fail::No("fell off")); }
        self.close();
        // the region's end
        self.st.clear();
        self.loops.truncate(1);
        let at = self.code.len();
        self.labels.insert(end, (at, Some(Vec::new())));
        self.snaps.push(Snap { ip: end as u32, refund: 0, stack: Vec::new(), loops: 1 });
        let s = self.snaps.len() as u32 - 1;
        self.emit(Ir::Exit(s));
        for (at, dest, extra) in std::mem::take(&mut self.stubs) {
            let here = self.code.len();
            self.emit(Ir::Refund(extra));
            let j = self.emit(Ir::Jump(0));
            self.patches.push((j, dest));
            Self::patch(&mut self.code[at], here as u32);
        }
        for (at, ip) in std::mem::take(&mut self.patches) {
            let t = match self.labels.get(&ip) { Some((t, _)) if *t != usize::MAX => *t as u32, _ => return Err(Fail::No("unplaced label")) };
            Self::patch(&mut self.code[at], t);
        }
        Ok(())
    }
    /// Opens a block whose top may be a value about to be dropped.
    fn open_dead(&mut self, ip: usize) -> R<()> {
        self.open(ip)
    }
    fn track_dead(&mut self, _ip: usize) {}
    fn patch(i: &mut Ir, to: u32) {
        match i {
            Ir::LtRR(_, _, t) | Ir::LeRR(_, _, t) | Ir::EqRR(_, _, t) | Ir::NeRR(_, _, t) | Ir::LtRI(_, _, t) | Ir::LeRI(_, _, t)
            | Ir::GtRI(_, _, t) | Ir::GeRI(_, _, t) | Ir::EqRI(_, _, t) | Ir::NeRI(_, _, t) | Ir::FCmpJ(_, _, _, t)
            | Ir::JFalse(_, t) | Ir::JTrue(_, t) | Ir::Jump(t) | Ir::Iter(_, _, t) | Ir::IterArr(_, _, t, _) => *t = to,
            _ => unreachable!(),
        }
    }

    fn one(&mut self, ip: usize) -> R<usize> {
        let op = self.ops[ip];
        macro_rules! exit { () => {{ self.exit(ip)?; return Ok(ip + 1); }}; }
        match op {
            Op::Nil => { self.cost += 1; self.st.push(V::Nil); }
            Op::Pop => { self.cost += 1; self.st.pop(); }
            Op::Constant(n) => {
                let v = match &self.program.constants[n as usize].0 { Kind::Int(i) => V::Imm(*i), Kind::Float(f) => V::ImmF(f.to_bits()), Kind::Bool(b) => V::Bool(*b), Kind::Nil => V::Nil, _ => exit!() };
                self.cost += 2; self.st.push(v);
            }
            Op::Load(n) | Op::LoadOptional(n, _, _) => {
                let Some(v) = self.read(n as u8, ip)? else { exit!() };
                self.cost += 1; self.st.push(v);
            }
            Op::ReceiverBound(n, next) => {
                let Some(v) = self.read(n as u8, ip)? else { exit!() };
                self.cost += 1; self.st.push(v);
                return Ok(next as usize);
            }
            Op::Declare(n) => {
                self.cost += 1;
                if self.classes[n as usize] == C::Unset { self.classes[n as usize] = C::Dyn; return Err(Fail::Restart); }
                if self.classes[n as usize] == C::Dyn { self.emit(Ir::DeclDyn(n as u8)); self.written.insert(n as u8); }
            }
            Op::Store(n) => {
                let v = *self.st.last().ok_or(Fail::No("stack"))?;
                if matches!(v, V::Arr(_) | V::Addr(_) | V::Dead) || self.classes[n as usize] == C::Obj { exit!() }
                self.st.pop();
                let v = self.store(n as u8, v)?;
                self.cost += 1; self.st.push(v);
            }
            Op::Binary(op, _) => return self.binary(ip, op, None),
            Op::AddStore(n, _) => return self.binary(ip, Operator::Add, Some(n as u8)),
            Op::Unary(op) => {
                let v = *self.st.last().ok_or(Fail::No("stack"))?;
                let p = self.st.len() - 1;
                match (op.name(), v) {
                    ("-", V::Imm(i)) if i != i64::MIN => { self.st.pop(); self.st.push(V::Imm(-i)); }
                    ("-", V::ImmF(f)) => { self.st.pop(); self.st.push(V::ImmF((-f64::from_bits(f)).to_bits())); }
                    ("-", V::R(r, T::I)) => { let s = self.snap(ip)?; let d = self.stack_reg(p)?; self.emit(Ir::Neg(d, r, s)); self.st[p] = V::R(d, T::I); }
                    ("-", V::R(r, T::F)) => { let d = self.stack_reg(p)?; self.emit(Ir::FNeg(d, r)); self.st[p] = V::R(d, T::F); }
                    ("!" | "not", V::R(r, T::B)) => { let d = self.stack_reg(p)?; self.emit(Ir::Not(d, r)); self.st[p] = V::R(d, T::B); }
                    _ => exit!(),
                }
                self.cost += 1;
            }
            Op::Jump(t) => {
                self.cost += 1; self.flush(t as usize)?;
                let at = self.emit(Ir::Jump(0)); self.branch(at, t as usize); self.live = false;
            }
            Op::JumpFalse(t) | Op::JumpTrue(t) => {
                let Some(V::R(r, T::B)) = self.st.last().copied() else { exit!() };
                self.st.pop(); self.cost += 1; self.flush(t as usize)?;
                let at = if matches!(op, Op::JumpFalse(_)) { self.emit(Ir::JFalse(r, 0)) } else { self.emit(Ir::JTrue(r, 0)) };
                self.branch(at, t as usize); self.open(ip + 1)?;
            }
            Op::Dup => { let v = *self.st.last().ok_or(Fail::No("stack"))?; if matches!(v, V::Arr(_) | V::Dead | V::Range(..)) { exit!() } self.cost += 1; self.st.push(v); }
            Op::PrepareMember(_, crate::bytecode::Preparation::Read) if matches!(self.st.last(), Some(V::R(..) | V::Imm(_) | V::ImmF(_) | V::Arr(_))) => self.cost += 1,
            Op::Direct(site, n) => {
                let len = self.st.len(); let n = n as usize;
                let recv = self.st[len - n - 1];
                match (site.method, recv, n) {
                    (Some(Method::Fetch), V::Arr(a), 1) => {
                        let float = matches!(&self.storage.locals.data[self.base + a as usize], Some(Value(Kind::Array(h))) if matches!(h.get(0), Some(Value(Kind::Float(_)))));
                        let s = self.snap(ip)?;
                        let k = self.st.pop().ok_or(Fail::No("stack"))?; 
                        if !matches!(k, V::R(_, T::I) | V::Imm(_)) { return Err(Fail::No("index type")); }
                        let (i, _) = self.reg(k, len)?;
                        self.st.pop();
                        let d = self.stack_reg(len - 2)?;
                        self.emit(if float { Ir::FetchF(d, a, i, s) } else { Ir::Fetch(d, a, i, s) });
                        self.st.push(V::R(d, if float { T::F } else { T::I }));
                        self.cost += 2;
                    }
                    (Some(Method::Length), V::Arr(a), 0) => {
                        let s = self.snap(ip)?; self.st.pop(); let d = self.stack_reg(len - 1)?;
                        self.emit(Ir::Len(d, a, s)); self.st.push(V::R(d, T::I)); self.cost += 1;
                    }
                    (Some(Method::Abs), V::R(r, T::I), 0) => {
                        let s = self.snap(ip)?; self.st.pop(); let d = self.stack_reg(len - 1)?;
                        self.emit(Ir::Abs(d, r, s)); self.st.push(V::R(d, T::I)); self.cost += 1;
                    }
                    _ => exit!(),
                }
            }
            Op::Method(site, 2) if self.program.members.at(site.name as usize).is_ok_and(|n| n == "clamp") => {
                let len = self.st.len();
                let (x, lo, hi) = (self.st[len - 3], self.st[len - 2], self.st[len - 1]);
                if ![x, lo, hi].iter().all(|v| matches!(v, V::R(_, T::I) | V::Imm(_))) { exit!() }
                let s = self.snap(ip)?;
                let (x, _) = self.reg(x, len)?; let (lo, _) = self.reg(lo, len + 1)?; let (hi, _) = self.reg(hi, len + 2)?;
                self.st.truncate(len - 3);
                let d = self.stack_reg(len - 3)?;
                self.emit(Ir::Clamp(d, x, lo, hi, s)); self.st.push(V::R(d, T::I)); self.cost += 1 + CLAMP;
            }
            Op::AddressBound(n, next) if self.classes[n as usize] == C::Obj => {
                if !matches!(self.storage.locals.data[self.base + n as usize], Some(Value(Kind::Array(_)))) { exit!() }
                self.cost += 1; self.st.push(V::Addr(n as u8));
                return Ok(next as usize);
            }
            Op::Extended(k) if matches!(self.program.extended[k], Extended::Shovel(..)) && self.st.len() >= 2 => {
                let len = self.st.len();
                let (V::Addr(n), v @ (V::R(_, T::I | T::F) | V::Imm(_) | V::ImmF(_))) = (self.st[len - 2], self.st[len - 1]) else { exit!() };
                if !self.dead_top(ip + 1) { exit!() }
                let s = self.snap(ip)?;
                let (r, t) = self.reg(v, len)?;
                self.st.truncate(len - 2);
                self.emit(if t == T::F { Ir::PushF(n, r, s) } else { Ir::PushI(n, r, s) });
                self.cost += 1 + SHOVEL; self.st.push(V::Dead);
                self.snaps.push(Snap { ip: ip as u32 + 1, refund: self.cost, stack: self.st.clone(), loops: self.loops.len() as u8 });
                if self.snaps.len() as u32 != s + 2 { return Err(Fail::No("snapshot order")); }
            }
            Op::Break(false) => {
                self.cost += 1; self.st.clear();
                let end = self.loops.last().ok_or(Fail::No("break"))?.1;
                let at = self.emit(Ir::Jump(0)); self.branch(at, end); self.live = false;
                self.labels.entry(end).or_insert((usize::MAX, Some(Vec::new())));
            }
            Op::LoopTest if matches!(self.st.last(), Some(V::R(_, T::B))) => {
                let Some(V::R(r, _)) = self.st.pop() else { exit!() };
                self.cost += 1;
                let end = self.loops.last().ok_or(Fail::No("test"))?.1;
                self.flush(end)?;
                let at = self.emit(Ir::JFalse(r, 0)); self.branch(at, end); self.open(ip + 1)?;
            }
            Op::Array(0) if matches!((self.ops.get(ip + 1), self.ops.get(ip + 2)), (Some(Op::Store(n)), Some(Op::Pop)) if self.classes[*n as usize] == C::Obj) && !self.targets.contains(&(ip + 1)) => {
                let Op::Store(n) = self.ops[ip + 1] else { exit!() };
                let s = self.snap(ip)?;
                if self.st.iter().any(|v| matches!(v, V::Arr(a) | V::Addr(a) if *a == n as u8)) { exit!() }
                self.emit(Ir::NewArr(n as u8, s)); self.cost += EMPTY; 
                return Ok(ip + 3);
            }
            Op::Array(n) if n > 0 && n <= 12 && self.st.len() == n as usize && self.st.iter().all(|v| matches!(v, V::R(_, T::I) | V::Imm(_))) => {
                let mut at = ip + 1; while matches!(self.ops[at], Op::Declare(_)) { at += 1; }
                if !matches!(self.ops[at], Op::LoopStart { iterable: true, .. }) { exit!() }
                let items = std::mem::take(&mut self.st);
                self.lits.push(items); self.cost += 1 + 2 * n; self.st.push(V::Lit(self.lits.len() as u32 - 1));
            }
            Op::RangeStart if matches!(self.st.last(), Some(V::R(_, T::I) | V::Imm(_))) => self.cost += 1,
            Op::Range(true, true, x) => {
                let len = self.st.len();
                if !matches!(self.st[len - 1], V::R(_, T::I) | V::Imm(_)) { exit!() }
                let mut at = ip + 1; while matches!(self.ops[at], Op::Declare(_)) { at += 1; }
                if !matches!(self.ops[at], Op::LoopStart { iterable: true, .. }) || len != 2 { exit!() }
                let b = Self::opnd(self.st.pop().unwrap())?; let a = Self::opnd(self.st.pop().unwrap())?;
                self.cost += 1; self.st.push(V::Range(a, b, x));
            }
            Op::LoopStart { iterable, next, end, unused, expression } => {
                if !unused || self.loops.len() >= 6 { return Err(Fail::No("loop shape")); }
                // the loop's result must be dropped
                if !self.dead_top(end as usize + 1) { return Err(Fail::No("loop result used")); }
                let depth = self.loops.len() as u8;
                let mut items = None;
 let (from, to, exclusive) = if iterable {
 match self.st.pop() { Some(V::Range(a, b, x)) => (a, b, x), Some(V::Lit(k)) => { items = Some(self.lits[k as usize].clone()); (Opnd::I(0), Opnd::I(0), false) } _ => return Err(Fail::No("loop source")) }
                } else { (Opnd::I(0), Opnd::I(0), false) };
                if !self.st.is_empty() { return Err(Fail::No("loop in expression")); }
                self.cost += 1;
                let lit = items.is_some(); let snap = self.snap(ip)?;
 self.starts.push(Start { from, to, exclusive, ip: ip as u32, next, end, depth, expression, items, snap });
                let k = self.starts.len() as u32 - 1;
                self.emit(if iterable { Ir::StartRange(k) } else { Ir::StartWhile(k) });
                self.loops.push((next as usize, end as usize, lit));
                self.labels.insert(next as usize, (usize::MAX, Some(Vec::new())));
                self.flush(next as usize)?;
                self.targets.insert(next as usize); self.targets.insert(end as usize);
            }
            Op::IterNext => {
                let (_, end, arr) = *self.loops.last().ok_or(Fail::No("iter"))?;
                let depth = self.loops.len() as u8 - 1;
                let s = self.snap(ip)?;
                self.cost += 1;
                self.flush(end)?;
                // Bind straight to the loop variable.
                let direct = match (self.ops.get(ip + 1), self.ops.get(ip + 2)) { (Some(Op::Store(n)), Some(Op::Pop)) if self.classes[*n as usize] == C::S(T::I) => Some(*n as u8), _ => None };
                let d = match direct { Some(n) => n, None => self.stack_reg(0)? };
                let at = if arr { self.emit(Ir::IterArr(d, depth, 0, s)) } else { self.emit(Ir::Iter(d, depth, 0)) };
                let extra = if direct.is_some() { 3 } else { 1 };
                self.cost += extra; self.stubs.push((at, end, extra));
                if let Some(n) = direct { self.written.insert(n); self.known.insert(n, T::I); self.open(ip + 3)?; return Ok(ip + 3); }
                self.st.push(V::R(d, T::I));
                self.open(ip + 1)?;
            }
            Op::LoopBody => {
                self.cost += 1; self.st.pop();
                if !self.st.is_empty() { return Err(Fail::No("loop body stack")); }
                let next = self.loops.last().ok_or(Fail::No("body"))?.0;
                let at = self.emit(Ir::Jump(0)); self.branch(at, next); self.live = false;
            }
            Op::Next(false) => {
                self.cost += 1 + NEXT; self.st.clear();
                let next = self.loops.last().ok_or(Fail::No("next"))?.0;
                let at = self.emit(Ir::Jump(0)); self.branch(at, next); self.live = false;
            }
            Op::LoopEnd => {
                if self.loops.len() < 2 { return Err(Fail::No("loop end")); }
                self.loops.pop();
                let d = self.loops.len() as u8;
                self.emit(Ir::EndLoop(d)); self.cost += 1; self.st.push(V::Dead);
            }
            _ => exit!(),
        }
        Ok(ip + 1)
    }
    fn appends(&self, at: usize) -> bool {
        matches!(self.ops.get(at + 1), Some(Op::Extended(n)) if matches!(self.program.extended[*n], Extended::Shovel(..)))
    }
    fn binary(&mut self, ip: usize, op: Operator, into: Option<u8>) -> R<usize> {
        let len = self.st.len();
        let (a, b) = (self.st[len - 2], self.st[len - 1]);
        let int = |v: V| matches!(v, V::R(_, T::I) | V::Imm(_));
        let flt = |v: V| matches!(v, V::R(_, T::F) | V::ImmF(_));
        let ints = int(a) && int(b);
        let bools = matches!(op, Operator::Equal | Operator::NotEqual) && matches!((a, b), (V::R(_, T::B) | V::Bool(_), V::R(_, T::B) | V::Bool(_)));
        if !(ints || bools || flt(a) && flt(b)) || into.is_some_and(|n| self.classes[n as usize] == C::Obj) { self.exit(ip)?; return Ok(ip + 1); }
        let k = match op {
            Operator::Less => Some(K::Lt), Operator::LessEqual => Some(K::Le), Operator::Greater => Some(K::Gt),
            Operator::GreaterEqual => Some(K::Ge), Operator::Equal => Some(K::Eq), Operator::NotEqual => Some(K::Ne), _ => None };
        if let Some(k) = k {
            self.st.truncate(len - 2);
            self.cost += 1 + matches!(k, K::Eq | K::Ne) as u32;
            return self.compare(ip, k, a, b);
        }
        let s = self.snap(ip)?;
        let mut dest = into;
        // `x = a op b`: write the local directly when nothing on the stack reads it.
        let fuse = into.is_none() && !self.targets.contains(&(ip + 1));
        if fuse && let Some(Op::Store(n)) = self.ops.get(ip + 1) {
            let want = if ints && op != Operator::Divide { T::I } else { T::F };
            let n = *n as u8;
            if self.classes[n as usize] == C::S(want) && !self.st[..len - 2].iter().any(|v| matches!(v, V::R(r, _) if *r == n)) { dest = Some(n); }
        }
        if let Some(n) = into && self.st[..len - 2].iter().any(|v| matches!(v, V::R(r, _) if *r == n)) { return Err(Fail::No("aliased add")); }
        let d = match dest { Some(n) => n, None => self.stack_reg(len - 2)? };
        self.st.truncate(len - 2);
        self.cost += 1;
        let small = |v: V| match v { V::Imm(i) => i32::try_from(i).ok(), _ => None };
        let t = if ints {
            match (op, small(a), small(b)) {
                (Operator::Add, _, Some(i)) => { let (x, _) = self.reg(a, len)?; self.emit(Ir::AddRI(d, x, i, s)); }
                (Operator::Add, Some(i), _) => { let (x, _) = self.reg(b, len)?; self.emit(Ir::AddRI(d, x, i, s)); }
                (Operator::Subtract, _, Some(i)) if i != i32::MIN => { let (x, _) = self.reg(a, len)?; self.emit(Ir::AddRI(d, x, -i, s)); }
                (Operator::Multiply, _, Some(i)) => { let (x, _) = self.reg(a, len)?; self.emit(Ir::MulRI(d, x, i, s)); }
                (Operator::Multiply, Some(i), _) => { let (x, _) = self.reg(b, len)?; self.emit(Ir::MulRI(d, x, i, s)); }
                (Operator::FloorDivide, _, Some(i)) if i > 0 => { let (x, _) = self.reg(a, len)?; self.emit(Ir::FDivRI(d, x, i, s)); }
                (Operator::Modulo, _, Some(i)) if i > 0 => { let (x, _) = self.reg(a, len)?; self.emit(Ir::ModRI(d, x, i, s)); }
                _ => {
                    let (x, _) = self.reg(a, len)?; let (y, _) = self.reg(b, len + 1)?;
                    match op {
                        Operator::Add => self.emit(Ir::AddRR(d, x, y, s)), Operator::Subtract => self.emit(Ir::SubRR(d, x, y, s)),
                        Operator::Multiply => self.emit(Ir::MulRR(d, x, y, s)), Operator::FloorDivide => self.emit(Ir::FDivRR(d, x, y, s)),
                        Operator::Modulo => self.emit(Ir::ModRR(d, x, y, s)), Operator::Divide => self.emit(Ir::DivRR(d, x, y, s)),
                        _ => return Err(Fail::No("integer operator")),
                    };
                }
            }
            if op == Operator::Divide { T::F } else { T::I }
        } else {
            let (x, _) = self.reg(a, len)?; let (y, _) = self.reg(b, len + 1)?;
            match op {
                Operator::Add => self.emit(Ir::FAdd(d, x, y)), Operator::Subtract => self.emit(Ir::FSub(d, x, y)),
                Operator::Multiply => self.emit(Ir::FMul(d, x, y)), Operator::Divide => self.emit(Ir::FDiv(d, x, y)),
                _ => return Err(Fail::No("float operator")),
            };
            T::F
        };
        if let Some(n) = dest {
            self.class_write(n, t)?;
            self.st.push(V::R(n, t));
            if into.is_none() { self.cost += 1; return Ok(ip + 2); }
        } else { self.st.push(V::R(d, t)); }
        Ok(ip + 1)
    }
}

thread_local! {
    pub static EXITS: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
    static REGIONS: RefCell<HashMap<(usize, usize), Option<Rc<Region>>>> = RefCell::new(HashMap::new());
    pub static WHY: RefCell<HashMap<&'static str, u64>> = RefCell::new(HashMap::new());
}
/// Scratch switches: tier on, exit log on.
pub static ON: std::sync::LazyLock<(bool, bool)> = std::sync::LazyLock::new(|| (std::env::var_os("VIBE_TIER").is_some(), std::env::var_os("VIBE_WHY").is_some()));
pub static COMPILE_NS: AtomicU64 = AtomicU64::new(0);
pub static TIER_STEPS: AtomicU64 = AtomicU64::new(0);
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

fn class(v: &Option<Value>) -> C {
    match v { None => C::Unset, Some(v) => match v.0 { Kind::Int(_) => C::S(T::I), Kind::Float(_) => C::S(T::F), Kind::Bool(_) => C::S(T::B), Kind::Nil => C::S(T::N), _ => C::Obj } }
}

fn build(program: &Program, function: &Function, frame: &Frame, storage: &Storage) -> std::result::Result<Region, &'static str> {
    let ops = function.instructions(program).map_err(|_| "ops")?;
    let state = storage.loops.data.last().ok_or("loop")?;
    let (head, end) = (state.next, state.end);
    if !state.unused { return Err("loop value used"); }
    let base = frame.local_base();
    let locals = function.locals as usize;
    if locals > 200 { return Err("locals"); }
    let mut classes: Vec<C> = (0..locals).map(|i| class(&storage.locals.data[base + i])).collect();
    let array = match &state.source.0 {
        Kind::Range(_) | Kind::Nil => false,
        Kind::Array(h) if matches!(h.get(0), Some(Value(Kind::Int(_)))) => true,
        _ => return Err("loop source"),
    };
    let mut targets = HashSet::new();
    for op in &ops[head..end] {
        match op { Op::Jump(t) | Op::JumpFalse(t) | Op::JumpTrue(t) => { targets.insert(*t as usize); } _ => () }
    }
    targets.insert(end);
    // A nil local that the loop only ever overwrites is dynamic.
    for c in &mut classes { if *c == C::S(T::N) { *c = C::Dyn; } }
    for _ in 0..64 {
        let mut c = Comp { program, storage, base, ops, classes: classes.clone(), code: Vec::new(), snaps: Vec::new(), starts: Vec::new(), consts: Vec::new(),
            st: Vec::new(), cost: 0, credit: 0, credit_at: 0, fuel_at: usize::MAX, block_snaps: 0, labels: HashMap::new(), patches: Vec::new(), stubs: Vec::new(),
            loops: vec![(head, end, array)], live: true, written: HashSet::new(), targets: targets.clone(), wanted: HashSet::new(), lits: Vec::new(), locals, known: HashMap::new(), end };
        match c.run(head, end) {
            Ok(()) => {
                let _ = c.end;
                let mut written: Vec<u8> = c.written.into_iter().collect(); written.sort();
                return Ok(Region { code: c.code, snaps: c.snaps, starts: c.starts, consts: c.consts, classes: c.classes, written, entries: 0.into(), exits: 0.into(), off: false.into() });
            }
            Err(Fail::Restart) => { classes = c.classes; targets.extend(c.wanted); }
            Err(Fail::No(why)) => return Err(why),
        }
    }
    Err("no fixpoint")
}

/// Runs the innermost loop's typed code when the loop is at its head.
#[inline(never)]
pub(super) fn enter(ctx: &mut CallContext, program: &Program, function: &Function, outer: &[Frame], frame: &mut Frame, storage: &mut Storage, stack: &mut Buffer<Value>) -> Result<()> {
    if !ON.0 || !storage.addresses.is_empty() { return Ok(()); }
    let key = (std::ptr::from_ref(function) as usize, frame.ip);
    let region = match REGIONS.with(|r| r.borrow().get(&key).cloned()) {
        Some(None) => return Ok(()),
        Some(Some(r)) => r,
        None => {
            let t = std::time::Instant::now();
            let r = match build(program, function, frame, storage) { Ok(r) => Some(Rc::new(r)), Err(why) => { if ON.1 { WHY.with(|w| *w.borrow_mut().entry(why).or_default() += 1); } None } };
            COMPILE_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            REGIONS.with(|m| m.borrow_mut().insert(key, r.clone()));
            match r { Some(r) => r, None => return Ok(()) }
        }
    };
    if region.off.get() { return Ok(()); }
    let base = frame.local_base();
    let mut regs = [0i64; 256];
    let mut tags = [0u8; 256];
    for (i, c) in region.classes.iter().enumerate() {
        let v = &storage.locals.data[base + i];
        match (c, v) {
            (C::Obj, Some(v)) if !matches!(v.0, Kind::Int(_) | Kind::Float(_) | Kind::Bool(_) | Kind::Nil) => (),
            (C::Unset, None) => (),
            (C::Dyn, None) => tags[i] = 0,
            (_, Some(Value(k))) => {
                let (t, x) = match k { Kind::Int(x) => (T::I, *x), Kind::Float(x) => (T::F, x.to_bits() as i64), Kind::Bool(x) => (T::B, *x as i64), Kind::Nil => (T::N, 0), _ => return Ok(()) };
                if *c != C::S(t) && *c != C::Dyn { return Ok(()); }
                regs[i] = x; tags[i] = match t { T::I => 1, T::F => 2, T::B => 3, T::N => 4 };
            }
            _ => return Ok(()),
        }
    }
    let first = storage.loops.data.len() - 1;
    let mut iters = [(0i64, 0i64, 0i64); 8];
    iters[0] = {
        let s = &storage.loops.data[first];
        match &s.source.0 {
            Kind::Range(r) => { let (a, b) = (r.start.unwrap_or(0), r.end.unwrap_or(0)); let dir = if a <= b { 1 } else { -1 }; (a.wrapping_add((s.position as i64).wrapping_mul(dir)), (s.length - s.position) as i64, dir) }
            _ => (s.position as i64, (s.length - s.position) as i64, 1),
        }
    };
    let before = ctx.steps;
    region.entries.set(region.entries.get() + 1);
    let snap = exec(ctx, &region, &mut regs, &mut tags, &mut iters, storage, stack, base, first, frame, program, function, outer)?;
    let s = &region.snaps[snap as usize];
    ctx.steps -= u64::from(s.refund);
    if ON.1 {
        let op = format!("{:?}", function.instructions(program)?.get(s.ip as usize));
        if op.contains("Binary") { let l = Snap{ip:0,refund:0,stack:s.stack.clone(),loops:0}; op_note(&format!("{op} {:?} locals {:?}", l.stack, region.classes.iter().map(|c| *c).collect::<Vec<_>>())); }
 let mut k = op.chars().take(60).collect::<String>();
        if let Some(Op::Method(site, _) | Op::Direct(site, _)) = function.instructions(program)?.get(s.ip as usize) { k = format!("method {}", program.members.at(site.name as usize)?); }
        else if let Some(i) = k.find(|c: char| c.is_ascii_digit()) { k.truncate(i); }
        EXITS.with(|w| *w.borrow_mut().entry(k).or_default() += 1);
    }
    if ON.1 { TIER_STEPS.fetch_add(ctx.steps - before, Relaxed); }
    let n = region.entries.get();
    if n % 64 == 0 && region.exits.get() / n < 24 { region.off.set(true); }
    region.exits.set(region.exits.get() + (ctx.steps - before));
    let value = |r: u8, t: T| match t { T::I => Value::int(regs[r as usize]), T::F => Value::float(f64::from_bits(regs[r as usize] as u64)), T::B => Value::boolean(regs[r as usize] != 0), T::N => Value::nil() };
    for &w in &region.written {
        let v = match region.classes[w as usize] {
            C::S(t) => Some(value(w, t)),
            C::Dyn => match tags[w as usize] { 0 => None, 1 => Some(value(w, T::I)), 2 => Some(value(w, T::F)), 3 => Some(value(w, T::B)), _ => Some(Value::nil()) },
            _ => continue,
        };
        storage.locals.data[base + w as usize] = v;
    }
    for d in 0..s.loops as usize {
        let l = &mut storage.loops.data[first + d];
        l.position = l.length - i128::from(iters[d].1);
    }
    for v in &s.stack {
        if let V::Addr(n) = *v { let slot = base + n as usize; let v = storage.locals.data[slot].clone().unwrap_or_default(); storage.addresses.push(ctx, Address::new(Some(slot), v))?; continue; }
        let v = match *v {
            V::R(r, t) => value(r, t), V::Imm(i) => Value::int(i), V::ImmF(f) => Value::float(f64::from_bits(f)), V::Bool(b) => Value::boolean(b), V::Nil | V::Dead => Value::nil(),
            V::Arr(n) => storage.locals.data[base + n as usize].clone().unwrap_or_default(),
            V::Range(..) | V::Lit(_) | V::Addr(_) => return Err(crate::checked::internal("dead value")),
        };
        stack.push(ctx, v)?;
    }
    frame.ip = s.ip as usize;
    Ok(())
}

#[inline(never)]
fn exec(ctx: &mut CallContext, region: &Region, regs: &mut [i64; 256], tags: &mut [u8; 256], iters: &mut [(i64, i64, i64); 8], storage: &mut Storage, stack: &mut Buffer<Value>, base: usize, first: usize, frame: &mut Frame, program: &Program, function: &Function, outer: &[Frame]) -> Result<u32> {
    let code = &region.code[..];
    let mut pc = 0usize;
    let mut steps = ctx.steps;
    let limit = ctx.options.limits.steps.unwrap_or(u64::MAX);
    macro_rules! r { ($x:expr) => { regs[$x as usize] }; }
    macro_rules! f { ($x:expr) => { f64::from_bits(regs[$x as usize] as u64) }; }
    macro_rules! out { ($s:expr) => {{ ctx.steps = steps; return Ok($s); }}; }
    macro_rules! chk { ($d:expr, $v:expr, $s:expr) => { match $v { Some(v) => r!($d) = v, None => out!($s) } }; }
    macro_rules! j { ($c:expr, $t:expr) => { if !$c { pc = $t as usize; } }; }
    loop {
        let op = code[pc];
        pc += 1;
        match op {
            Ir::Fuel(cost, s) => {
                let new = steps.wrapping_add_signed(i64::from(cost));
                if new > limit { steps = new; out!(s) }
                if (new ^ steps) >= POLL { ctx.checkpoint()?; }
                steps = new;
            }
            Ir::Refund(n) => steps -= u64::from(n),
            Ir::Mov(d, a) => r!(d) = r!(a),
            Ir::MovI(d, i) => r!(d) = i64::from(i),
            Ir::MovK(d, k) => r!(d) = region.consts[k as usize],
            Ir::Tag(d, t) => tags[d as usize] = t,
            Ir::Guard(d, t, s) => if tags[d as usize] != t { out!(s) },
            Ir::DeclDyn(d) => if tags[d as usize] == 0 { tags[d as usize] = 4 },
            Ir::AddRR(d, a, b, s) => chk!(d, r!(a).checked_add(r!(b)), s),
            Ir::AddRI(d, a, i, s) => chk!(d, r!(a).checked_add(i64::from(i)), s),
            Ir::SubRR(d, a, b, s) => chk!(d, r!(a).checked_sub(r!(b)), s),
            Ir::MulRR(d, a, b, s) => chk!(d, r!(a).checked_mul(r!(b)), s),
            Ir::MulRI(d, a, i, s) => chk!(d, r!(a).checked_mul(i64::from(i)), s),
            Ir::FDivRI(d, a, i, _) => r!(d) = floor_div(r!(a), i64::from(i)),
            Ir::ModRI(d, a, i, _) => r!(d) = floor_mod(r!(a), i64::from(i)),
            Ir::FDivRR(d, a, b, s) => { let (x, y) = (r!(a), r!(b)); if y == 0 || y == -1 { out!(s) } let q = x / y; r!(d) = if x % y != 0 && (x < 0) != (y < 0) { q - 1 } else { q }; }
            Ir::ModRR(d, a, b, s) => { let (x, y) = (r!(a), r!(b)); if y == 0 || y == -1 { out!(s) } let m = x % y; r!(d) = if m != 0 && (m < 0) != (y < 0) { m + y } else { m }; }
            Ir::DivRR(d, a, b, s) => { let (x, y) = (r!(a), r!(b)); if y == 0 || x.unsigned_abs() > 1 << 53 || y.unsigned_abs() > 1 << 53 { out!(s) } r!(d) = (x as f64 / y as f64).to_bits() as i64; }
            Ir::Neg(d, a, s) => chk!(d, r!(a).checked_neg(), s),
            Ir::Abs(d, a, s) => chk!(d, r!(a).checked_abs(), s),
            Ir::Not(d, a) => r!(d) = (r!(a) == 0) as i64,
            Ir::FAdd(d, a, b) => r!(d) = (f!(a) + f!(b)).to_bits() as i64,
            Ir::FSub(d, a, b) => r!(d) = (f!(a) - f!(b)).to_bits() as i64,
            Ir::FMul(d, a, b) => r!(d) = (f!(a) * f!(b)).to_bits() as i64,
            Ir::FDiv(d, a, b) => r!(d) = (f!(a) / f!(b)).to_bits() as i64,
            Ir::FNeg(d, a) => r!(d) = (-f!(a)).to_bits() as i64,
            Ir::LtRR(a, b, t) => j!(r!(a) < r!(b), t), Ir::LeRR(a, b, t) => j!(r!(a) <= r!(b), t),
            Ir::EqRR(a, b, t) => j!(r!(a) == r!(b), t), Ir::NeRR(a, b, t) => j!(r!(a) != r!(b), t),
            Ir::LtRI(a, i, t) => j!(r!(a) < i64::from(i), t), Ir::LeRI(a, i, t) => j!(r!(a) <= i64::from(i), t),
            Ir::GtRI(a, i, t) => j!(r!(a) > i64::from(i), t), Ir::GeRI(a, i, t) => j!(r!(a) >= i64::from(i), t),
            Ir::EqRI(a, i, t) => j!(r!(a) == i64::from(i), t), Ir::NeRI(a, i, t) => j!(r!(a) != i64::from(i), t),
            Ir::FCmpJ(k, a, b, t) => j!(fcmp(k, f!(a), f!(b)), t),
            Ir::SetCmp(k, float, d, a, b) => r!(d) = if float { fcmp(k, f!(a), f!(b)) } else { let (x, y) = (r!(a), r!(b)); match k { K::Lt => x < y, K::Le => x <= y, K::Gt => x > y, K::Ge => x >= y, K::Eq => x == y, K::Ne => x != y } } as i64,
            Ir::JFalse(a, t) => if r!(a) == 0 { pc = t as usize },
            Ir::JTrue(a, t) => if r!(a) != 0 { pc = t as usize },
            Ir::Jump(t) => pc = t as usize,
            Ir::Fetch(d, a, i, s) => match element(storage, base + a as usize, r!(i)) { Some(Value(Kind::Int(v))) => r!(d) = *v, _ => out!(s) },
            Ir::FetchF(d, a, i, s) => match element(storage, base + a as usize, r!(i)) { Some(Value(Kind::Float(v))) => r!(d) = v.to_bits() as i64, _ => out!(s) },
            Ir::FetchOff(..) => (),
            Ir::Len(d, a, s) => match &storage.locals.data[base + a as usize] { Some(Value(Kind::Array(h))) => r!(d) = h.len() as i64, _ => out!(s) },
            Ir::PushI(a, v, s) | Ir::PushF(a, v, s) => {
                let v = if matches!(op, Ir::PushI(..)) { Value::int(r!(v)) } else { Value::float(f!(v)) };
                match &mut storage.locals.data[base + a as usize] {
                    Some(Value(Kind::Array(h))) => if !h.quick_push(copy(&v)) {
                        for d in 0..=region.snaps[s as usize].loops as usize - 1 { let l = &mut storage.loops.data[first + d]; l.position = l.length - i128::from(iters[d].1); }
                        let left = u64::from(region.snaps[s as usize].refund) - 1;
                        ctx.steps = steps - left;
                        frame.ip = region.snaps[s as usize].ip as usize + 1;
                        slow_push(ctx, program, function, outer, frame, storage, base + a as usize, v)?;
                        steps = ctx.steps + left - u64::from(SHOVEL);
                        if steps > limit { out!(s + 1) }
                    }, _ => out!(s) }
            }
            Ir::Clamp(d, x, lo, hi, s) => { let (x, lo, hi) = (r!(x), r!(lo), r!(hi)); if lo > hi { out!(s) } r!(d) = x.clamp(lo, hi);  }
            Ir::StartRange(k) => {
                let s = &region.starts[k as usize];
                if let Some(items) = &s.items {
                    let mut vals = [const { Value::nil() }; 12];
                    for (d, v) in vals.iter_mut().zip(items) { *d = Value::int(match *v { V::R(r, _) => regs[r as usize], V::Imm(i) => i, _ => 0 }); }
                    let exact = steps - u64::from(region.snaps[s.snap as usize].refund);
                    ctx.steps = exact.saturating_sub(2 * items.len() as u64);
                    frame.ip = s.ip as usize; while !matches!(function.instructions(program)?[frame.ip - 1], Op::Array(_)) { frame.ip -= 1; }
                    let a = ctx.array(&vals[..items.len()])?;
                    ctx.steps = exact + 1;
                    iters[s.depth as usize] = start(ctx, storage, stack, frame, s, None)?;
                    let n = items.len() as i64; iters[s.depth as usize] = (0, n, 1);
                    let l = storage.loops.top_mut()?; l.source = a; l.length = n as i128;
                    continue;
                }
                let g = |o: Opnd| match o { Opnd::R(r) => regs[r as usize], Opnd::I(i) => i };
                let (a, b) = (g(s.from), g(s.to));
                ctx.steps = steps - u64::from(region.snaps[s.snap as usize].refund) + 1;
                iters[s.depth as usize] = start(ctx, storage, stack, frame, s, Some((a, b)))?;
            }
            Ir::StartWhile(k) => { let s = &region.starts[k as usize]; ctx.steps = steps - u64::from(region.snaps[s.snap as usize].refund) + 1; iters[s.depth as usize] = start(ctx, storage, stack, frame, s, None)?; }
            Ir::EndLoop(d) => storage.loops.data.truncate(first + d as usize),
            Ir::Iter(d, l, t) => { let i = &mut iters[l as usize & 7]; if i.1 == 0 { pc = t as usize } else { r!(d) = i.0; i.0 = i.0.wrapping_add(i.2); i.1 -= 1; } }
            Ir::IterArr(d, l, t, s) => {
                let i = &mut iters[l as usize & 7];
                if i.1 == 0 { pc = t as usize } else {
                    let Kind::Array(h) = &storage.loops.data[first + l as usize].source.0 else { out!(s) };
                    let Some(Value(Kind::Int(v))) = h.get(i.0 as usize) else { out!(s) };
                    r!(d) = *v; i.0 += 1; i.1 -= 1;
                }
            }
            Ir::Exit(s) => out!(s),
            Ir::NewArr(a, s) => { frame.ip = region.snaps[s as usize].ip as usize + 1; ctx.steps = steps - u64::from(region.snaps[s as usize].refund) + 1; let v = ctx.array(&[])?; storage.locals.data[base + a as usize] = Some(v); }
        }
    }
}
#[inline(always)]
fn floor_div(x: i64, y: i64) -> i64 { let q = x / y; if x % y < 0 { q - 1 } else { q } }
#[inline(always)]
fn floor_mod(x: i64, y: i64) -> i64 { let m = x % y; if m < 0 { m + y } else { m } }
#[inline(always)]
fn fcmp(k: K, x: f64, y: f64) -> bool { match k { K::Lt => x < y, K::Le => x <= y, K::Gt => x > y, K::Ge => x >= y, K::Eq => x == y, K::Ne => x != y } }
#[inline(always)]
fn element(storage: &Storage, slot: usize, i: i64) -> Option<&Value> {
    let Some(Value(Kind::Array(h))) = &storage.locals.data[slot] else { return None };
    let i = if i < 0 { i + h.len() as i64 } else { i };
    h.get(i as usize)
}
#[inline(never)]
fn start(ctx: &mut CallContext, storage: &mut Storage, stack: &Buffer<Value>, frame: &mut Frame, s: &Start, range: Option<(i64, i64)>) -> Result<(i64, i64, i64)> {
    frame.ip = s.ip as usize + 1;
    let (source, length, iter) = match range {
        Some((a, b)) => {
            let r = Range::new(ctx, Some(a), Some(b), s.exclusive)?;
            let n = r.length()?; let dir = if a <= b { 1 } else { -1 };
            (Value(Kind::Range(r)), n, (a, n as i64, dir))
        }
        None => (Value::nil(), 0, (0, 0, 1)),
    };
    storage.loops.push(ctx, LoopState { base: stack.data.len(), address_base: storage.addresses.len(), bypass_base: storage.bypasses.data.len(), argument_base: storage.arguments.data.len(), text_base: storage.texts.len(),
        next: s.next as usize, end: s.end as usize, expression: s.expression, unused: true, source, position: 0, length, last: Value::nil(), broken: false, break_value: None })?;
    Ok(iter)
}

pub fn clear() { REGIONS.with(|r| r.borrow_mut().clear()); }

fn op_note(s: &str) { static N: AtomicU64 = AtomicU64::new(0); if N.fetch_add(1, Relaxed) < 4 { eprintln!("{s}"); } }

#[inline(never)]
fn slow_push(ctx: &mut CallContext, program: &Program, function: &Function, outer: &[Frame], frame: &mut Frame, storage: &mut Storage, slot: usize, v: Value) -> Result<()> {
    let Op::Extended(k) = function.instructions(program)?[frame.ip - 1] else { return Err(crate::checked::internal("push")) };
    let Extended::Shovel(site, last) = program.extended[k] else { return Err(crate::checked::internal("push")) };
    let value = storage.locals.data[slot].clone().unwrap_or_default();
    storage.addresses.push(ctx, Address::new(Some(slot), value))?;
    let args = std::slice::from_ref(&v);
    let recover = handlers::recover_split(outer, frame, &storage.handlers.data);
    if last { simple::append_loop_tail(ctx, storage, recover, args)?; } else { simple::update(ctx, storage, recover, site, "push", args)?; }
    Ok(())
}
use super::simple::copy;
