//! Consumes only aliases whose loop results cannot be observed.

use super::{Extended, Op, Program, errors::TrySpec};
use crate::checked::Checked;
use crate::compilation::{Buffer, Work};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mark {
    Unknown,
    Visiting,
    Unused,
    Used,
}

#[derive(Clone, Copy)]
enum TryExit {
    Alternate,
    End(usize),
}

struct Maps<'a> {
    code: &'a [Op],
    try_exits: &'a [(usize, TryExit)],
    loop_bodies: &'a [(usize, usize)],
    discards_result: bool,
}

pub(super) fn discarded(program: &mut Program, work: &dyn Work) -> crate::Result<()> {
    for function in &program.functions {
        work.checkpoint()?;
        work.charge(1)?;
        let code = function.instructions.slice_mut(&mut program.instructions)?;
        discard_function(
            code,
            &program.handlers,
            &mut program.extended,
            function.discards_result,
            work,
        )?;
    }
    Ok(())
}

fn discard_function(
    code: &mut [Op],
    handlers: &[TrySpec],
    extended: &mut [Extended],
    discards_result: bool,
    work: &dyn Work,
) -> crate::Result<()> {
    let mut has_loops = false;
    for op in &*code {
        work.checkpoint()?;
        work.charge(1)?;
        if matches!(op, Op::LoopStart { .. }) {
            has_loops = true;
            break;
        }
    }
    if !has_loops {
        return Ok(());
    }

    let mut try_stack = Buffer::<(usize, bool, usize)>::new();
    let mut try_exits = Buffer::<(usize, TryExit)>::new();
    let mut loop_stack = Buffer::<(usize, usize)>::new();
    let mut loop_bodies = Buffer::<(usize, usize)>::new();

    for (ip, op) in code.iter().enumerate() {
        work.checkpoint()?;
        work.charge(1)?;
        while try_stack.last().is_some_and(|&(_, _, end)| ip >= end) {
            try_stack.pop();
        }
        while loop_stack.last().is_some_and(|&(_, end)| ip > end) {
            loop_stack.pop();
        }
        match *op {
            Op::TryBegin(index) => {
                let spec = handlers.at(index as usize)?;
                if ip < spec.end && spec.body <= spec.end {
                    try_stack.push(work, (spec.body, spec.alternate.is_some(), spec.end))?;
                }
            }
            Op::TryBody => {
                if let Some(&(body, has_alternate, end)) = try_stack.last()
                    && body <= ip
                    && ip < end
                {
                    let exit = if has_alternate {
                        TryExit::Alternate
                    } else {
                        TryExit::End(end)
                    };
                    try_exits.push(work, (ip, exit))?;
                }
            }
            Op::TryEnd => {
                if let Some(&(body, _, end)) = try_stack.last()
                    && body <= ip
                    && ip < end
                {
                    try_exits.push(work, (ip, TryExit::End(end)))?;
                }
            }
            Op::LoopStart { end, .. } => {
                let end = end as usize;
                if ip < end {
                    loop_stack.push(work, (ip, end))?;
                }
            }
            Op::LoopBody => {
                if let Some(&(start, end)) = loop_stack.last()
                    && end == ip + 1
                {
                    loop_bodies.push(work, (ip, start))?;
                }
            }
            _ => (),
        }
    }

    let mut marks = Buffer::with_capacity(work, code.len())?;
    for _ in 0..code.len() {
        marks.push(work, Mark::Unknown)?;
    }
    let mut path = Buffer::new();

    for ip in 0..code.len() {
        work.checkpoint()?;
        work.charge(1)?;
        let Some(Op::LoopStart { end, .. }) = code.get(ip) else {
            continue;
        };
        let end = *end as usize;
        let maps = Maps {
            code,
            try_exits: &try_exits,
            loop_bodies: &loop_bodies,
            discards_result,
        };
        if loop_unused(&maps, ip, &mut marks, &mut path, work)? {
            if let Some(Op::LoopStart { unused: flag, .. }) = code.get_mut(ip) {
                *flag = true;
            }
            if let Some(Op::Extended(index)) = end.checked_sub(2).and_then(|at| code.get(at))
                && let Some(Extended::Shovel(_, last)) = extended.get_mut(*index)
            {
                *last = true;
            }
        }
    }
    Ok(())
}

fn loop_unused(
    maps: &Maps<'_>,
    ip: usize,
    marks: &mut [Mark],
    path: &mut Buffer<usize>,
    work: &dyn Work,
) -> crate::Result<bool> {
    let Some(Op::LoopStart {
        end,
        expression,
        unused,
        ..
    }) = maps.code.get(ip)
    else {
        return Ok(false);
    };
    if *expression || *unused {
        return Ok(true);
    }
    path.truncate(0);
    let mut cursor = *end as usize + 1;
    let outcome = loop {
        work.checkpoint()?;
        work.charge(1)?;
        let Some(mark) = marks.get_mut(cursor) else {
            break false;
        };
        match *mark {
            Mark::Unused => break true,
            Mark::Used | Mark::Visiting => break false,
            Mark::Unknown => {
                *mark = Mark::Visiting;
                path.push(work, cursor)?;
            }
        }
        match maps.code.get(cursor) {
            Some(Op::Declare(_)) => cursor += 1,
            Some(Op::Pop) => break true,
            Some(Op::Finish) => break maps.discards_result,
            Some(Op::Jump(target)) => cursor = *target as usize,
            Some(Op::TryBody) => match lookup(maps.try_exits, cursor, work)? {
                Some(TryExit::Alternate) => break true,
                Some(TryExit::End(end)) => cursor = end,
                None => break false,
            },
            Some(Op::TryEnd) => match lookup(maps.try_exits, cursor, work)? {
                Some(TryExit::End(end)) => cursor = end,
                Some(TryExit::Alternate) | None => break false,
            },
            Some(Op::LoopBody) => {
                let Some(outer_ip) = lookup(maps.loop_bodies, cursor, work)? else {
                    break false;
                };
                let Some(Op::LoopStart {
                    end: outer_end,
                    expression: outer_expr,
                    unused: outer_unused,
                    ..
                }) = maps.code.get(outer_ip)
                else {
                    break false;
                };
                if *outer_expr || *outer_unused {
                    break true;
                }
                cursor = *outer_end as usize + 1;
            }
            _ => break false,
        }
    };
    let final_mark = if outcome { Mark::Unused } else { Mark::Used };
    for &node in &*path {
        work.charge(1)?;
        *marks.at_mut(node)? = final_mark;
    }
    Ok(outcome)
}

fn lookup<T: Copy>(
    entries: &[(usize, T)],
    key: usize,
    work: &dyn Work,
) -> crate::Result<Option<T>> {
    let (mut lo, mut hi) = (0, entries.len());
    while lo < hi {
        work.checkpoint()?;
        work.charge(1)?;
        let mid = lo + (hi - lo) / 2;
        let &(at, value) = entries.at(mid)?;
        match at.cmp(&key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(value)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Engine, Value};

    #[test]
    fn loop_growth_respects_iteration_and_memory_bounds() {
        let mut ctx = crate::CallContext::new(CallOptions::default());
        let out = ctx
            .array(&std::array::from_fn::<_, 8, _>(|_| Value::int(1)))
            .unwrap();
        let bytes = size_of::<Value>();
        let header = crate::value::Heap::<Value>::header_bytes();
        let out = out.push_loop(&mut ctx, &[Value::int(2)], 2).unwrap();
        assert_eq!(ctx.stats().retained_memory_bytes, header + 11 * bytes);

        let limit = header + (11 + 12) * bytes;
        ctx.options.limits.memory_bytes = Some(limit);
        let out = out
            .push_loop(&mut ctx, &[Value::int(3), Value::int(3), Value::int(3)], 40)
            .unwrap();
        assert_eq!(out.as_array().unwrap().len(), 12);
        assert_eq!(ctx.stats().peak_memory_bytes, limit);
        drop(out);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn unused_array_loop_tails_consume_only_the_loop_alias() {
        let script = Engine::new().compile("def run -> array<int>\nout: array<int> = []\nfor i in 0...16\nnext if i%3==0\nout << i\nend\nout\nend").unwrap();
        let program = &script.inner.code.program;
        let code = program.functions[1].instructions(program).unwrap();
        assert!(
            code.iter().any(|op| matches!(op, Op::Extended(index)
                if matches!(program.extended[*index], Extended::Shovel(_, true)))),
            "{code:?}"
        );
        let value = script.call("run", &[], CallOptions::default()).unwrap();
        let expected: Vec<_> = (0..16).filter(|i| i % 3 != 0).map(Value::int).collect();
        assert_eq!(
            format!("{:?}", value.value),
            format!("{:?}", Value::array(expected))
        );
        // Ten retained elements and the existing array header, without a
        // power-of-two tail introduced by consuming the alias.
        assert_eq!(
            value.stats.retained_memory_bytes,
            10 * size_of::<Value>() + crate::value::Heap::<Value>::header_bytes()
        );
    }

    #[test]
    fn branched_nested_try_and_block_tail_loops_mark_unused_when_result_is_discarded() {
        for source in [
            "def run -> array<int>\n out: array<int> = []\n if true\n for i in 0...8\n out << i\n end\n end\n out\nend",
            "def run -> array<int>\n out: array<int> = []\n case 1\n when 1 then begin\n for i in 0...8\n out << i\n end\n end\n end\n out\nend",
            "def run -> array<int>\n out: array<int> = []\n x = begin\n for i in 0...8\n out << i\n end\n rescue\n 0\n else\n 1\n end\n out\nend",
            "def run -> array<int>\n out: array<int> = []\n for _ in 0...1\n for i in 0...8\n out << i\n end\n end\n out\nend",
            "def run -> array<int>\n out: array<int> = []\n 1.times {\n for i in 0...8\n out << i\n end\n }\n out\nend",
        ] {
            let script = Engine::new().compile(source).unwrap();
            let program = &script.inner.code.program;
            assert!(
                program
                    .extended
                    .iter()
                    .any(|ext| matches!(ext, Extended::Shovel(_, true))),
                "{source}"
            );
        }

        // Negative controls: loops whose result is returned or assigned stay used.
        for source in [
            "def run -> any\n out: array<int> = []\n if true\n for i in 0...8\n out << i\n end\n end\nend",
            "def run -> any\n out: array<int> = []\n [1].map {\n for i in 0...8\n out << i\n end\n }\nend",
            "def run -> any\n out: array<int> = []\n for _ in 0...1\n for i in 0...8\n out << i\n end\n end\nend",
        ] {
            let script = Engine::new().compile(source).unwrap();
            let program = &script.inner.code.program;
            assert!(
                !program
                    .extended
                    .iter()
                    .any(|ext| matches!(ext, Extended::Shovel(_, true))),
                "{source}"
            );
        }
    }

    #[test]
    fn sibling_try_loops_scale_near_linearly_and_respect_work_limits() {
        let make_source = |count: usize| {
            let mut source = String::from("def run -> array<int>\n  out: array<int> = []\n");
            for _ in 0..count {
                source.push_str("  begin\n    for i in 0...2\n      out << i\n    end\n  end\n");
            }
            source.push_str("  out\nend\n");
            source
        };

        let measure = |count: usize| {
            let script = Engine::new().compile(&make_source(count)).unwrap();
            let (steps, reset_code, reset_ext) = {
                let program = &script.inner.code.program;
                let raw_code = program.functions[1].instructions(program).unwrap();
                let reset_code: Vec<Op> = raw_code
                    .iter()
                    .map(|op| match *op {
                        Op::LoopStart {
                            iterable,
                            expression,
                            next,
                            end,
                            ..
                        } => Op::LoopStart {
                            iterable,
                            expression,
                            unused: false,
                            next,
                            end,
                        },
                        other => other,
                    })
                    .collect();
                let reset_ext: Vec<Extended> = program
                    .extended
                    .iter()
                    .map(|ext| match ext {
                        Extended::Shovel(site, _) => Extended::Shovel(*site, false),
                        other => *other,
                    })
                    .collect();

                let mut code = reset_code.clone();
                let mut extended = reset_ext.clone();
                let mut ctx = crate::CallContext::new(CallOptions::default());
                discard_function(
                    &mut code,
                    &program.handlers,
                    &mut extended,
                    program.functions[1].discards_result,
                    &crate::compilation::Meter::new(&mut ctx),
                )
                .unwrap();
                assert_eq!(
                    code.iter()
                        .filter(|op| matches!(op, Op::LoopStart { unused: true, .. }))
                        .count(),
                    count
                );
                assert_eq!(
                    extended
                        .iter()
                        .filter(|ext| matches!(ext, Extended::Shovel(_, true)))
                        .count(),
                    count
                );
                (ctx.stats().steps, reset_code, reset_ext)
            };
            (steps, reset_code, reset_ext, script)
        };

        let (steps_256, _, _, _) = measure(256);
        let (steps_512, base_code, base_ext, script_512) = measure(512);
        let handlers = &script_512.inner.code.program.handlers;
        assert!(
            steps_512 <= 3 * steps_256,
            "expected near-linear scaling across sibling try blocks: 256 -> {steps_256}, 512 -> {steps_512}"
        );

        // Tight step quota fails cleanly inside discard_function.
        let mut step_ctx = crate::CallContext::new(CallOptions {
            limits: crate::Limits {
                steps: Some(steps_512 / 2),
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        let mut code = base_code.clone();
        let mut extended = base_ext.clone();
        let err = discard_function(
            &mut code,
            handlers,
            &mut extended,
            false,
            &crate::compilation::Meter::new(&mut step_ctx),
        )
        .unwrap_err();
        assert_eq!(err.kind, crate::ErrorKind::Steps);

        // Tight memory quota fails cleanly inside discard_function.
        let mut mem_ctx = crate::CallContext::new(CallOptions {
            limits: crate::Limits {
                memory_bytes: Some(1),
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        let mut code = base_code.clone();
        let mut extended = base_ext.clone();
        let err = discard_function(
            &mut code,
            handlers,
            &mut extended,
            false,
            &crate::compilation::Meter::new(&mut mem_ctx),
        )
        .unwrap_err();
        assert_eq!(err.kind, crate::ErrorKind::Memory);

        // Cancellation fails cleanly inside discard_function.
        let token = crate::CancellationToken::new();
        token.cancel();
        let mut cancel_ctx = crate::CallContext::new(CallOptions {
            cancellation: token,
            ..CallOptions::default()
        });
        let mut code = base_code;
        let mut extended = base_ext;
        let err = discard_function(
            &mut code,
            handlers,
            &mut extended,
            false,
            &crate::compilation::Meter::new(&mut cancel_ctx),
        )
        .unwrap_err();
        assert_eq!(err.kind, crate::ErrorKind::Cancelled);
    }
}
