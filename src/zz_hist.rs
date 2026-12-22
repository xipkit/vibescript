//! Scratch: disassembler.
/// Disassembles.
pub fn dis(s: &crate::Script) {
    let p = &s.inner.code.program;
    for f in &p.functions {
        eprintln!("fn locals {} {:?} proven {:?}", f.locals, f.local_names(p).unwrap(), f.proven);
        for (i, op) in f.instructions(p).unwrap().iter().enumerate() {
            match op {
                crate::bytecode::Op::Extended(n) => eprintln!("{i:4} ext {:?}", p.extended[*n]),
                crate::bytecode::Op::Constant(n) => eprintln!("{i:4} {op:?} = {:?}", p.constants[*n as usize]),
                _ => eprintln!("{i:4} {op:?}"),
            }
        }
    }
}
/// Prints tier statistics.
pub fn stats() {
    use std::sync::atomic::Ordering::Relaxed;
    use crate::vm::typed::*;
    if ON.1 {
        eprintln!("tier compile {:.3} ms, tier steps {}", COMPILE_NS.load(Relaxed) as f64 / 1e6, TIER_STEPS.load(Relaxed));
        WHY.with(|w| { let mut v: Vec<_> = w.borrow().iter().map(|(k, n)| (*n, *k)).collect(); v.sort(); v.reverse(); eprintln!("rejected {v:?}"); });
        EXITS.with(|w| { let mut v: Vec<_> = w.borrow().iter().map(|(k, n)| (*n, k.clone())).collect(); v.sort(); v.reverse(); v.truncate(14); eprintln!("exits {v:?}"); });
    }
}
