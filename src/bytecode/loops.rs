//! Consumes only aliases whose loop results cannot be observed.

use super::{Extended, Op, Program, errors::TrySpec};
use crate::checked::{Access, Checked};

pub(super) fn discarded(program: &mut Program) -> Access<()> {
    for function in &program.functions {
        let code = function.instructions.slice_mut(&mut program.instructions)?;
        let handler_indices: Vec<usize> = code
            .iter()
            .filter_map(|op| match op {
                Op::TryBegin(index) => Some(*index as usize),
                _ => None,
            })
            .collect();
        for ip in 0..code.len() {
            let Some(Op::LoopStart { end, .. }) = code.get(ip) else {
                continue;
            };
            let end = *end as usize;
            let mut visited = Vec::new();
            if loop_unused(
                code,
                &program.handlers,
                &handler_indices,
                function.discards_result,
                ip,
                &mut visited,
            )? {
                if let Some(Op::LoopStart { unused: flag, .. }) = code.get_mut(ip) {
                    *flag = true;
                }
                if let Some(Op::Extended(index)) = end.checked_sub(2).and_then(|at| code.get(at))
                    && let Some(Extended::Shovel(_, last)) = program.extended.get_mut(*index)
                {
                    *last = true;
                }
            }
        }
    }
    Ok(())
}

fn loop_unused(
    code: &[Op],
    handlers: &[TrySpec],
    handler_indices: &[usize],
    discards_result: bool,
    ip: usize,
    visited: &mut Vec<usize>,
) -> Access<bool> {
    if visited.contains(&ip) {
        return Ok(false);
    }
    visited.push(ip);
    let Some(Op::LoopStart {
        end,
        expression,
        unused,
        ..
    }) = code.get(ip)
    else {
        return Ok(false);
    };
    if *expression || *unused {
        return Ok(true);
    }
    let mut cursor = *end as usize + 1;
    for _ in 0..=code.len() {
        match code.get(cursor) {
            Some(Op::Declare(_)) => cursor += 1,
            Some(Op::Pop) => return Ok(true),
            Some(Op::Finish) => return Ok(discards_result),
            Some(Op::Jump(target)) => cursor = *target as usize,
            Some(Op::TryBody) => {
                let Some(spec) = enclosing_handler(handlers, handler_indices, cursor)? else {
                    return Ok(false);
                };
                if spec.alternate.is_some() {
                    return Ok(true);
                }
                cursor = spec.end;
            }
            Some(Op::TryEnd) => {
                let Some(spec) = enclosing_handler(handlers, handler_indices, cursor)? else {
                    return Ok(false);
                };
                cursor = spec.end;
            }
            Some(Op::LoopBody) => {
                let Some(outer) = enclosing_loop(code, cursor) else {
                    return Ok(false);
                };
                return loop_unused(
                    code,
                    handlers,
                    handler_indices,
                    discards_result,
                    outer,
                    visited,
                );
            }
            _ => return Ok(false),
        }
    }
    Ok(false)
}

fn enclosing_handler<'a>(
    handlers: &'a [TrySpec],
    handler_indices: &[usize],
    ip: usize,
) -> Access<Option<&'a TrySpec>> {
    let mut best: Option<&TrySpec> = None;
    for &index in handler_indices {
        let spec = handlers.at(index)?;
        if spec.body <= ip
            && ip < spec.end
            && best.is_none_or(|prior| spec.end - spec.body < prior.end - prior.body)
        {
            best = Some(spec);
        }
    }
    Ok(best)
}

fn enclosing_loop(code: &[Op], body_ip: usize) -> Option<usize> {
    let target = body_ip.checked_add(1)?;
    code.get(..body_ip)?
        .iter()
        .rposition(|op| matches!(op, Op::LoopStart { end, .. } if *end as usize == target))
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
}
