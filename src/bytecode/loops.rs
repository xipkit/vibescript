//! Consumes only aliases whose loop results cannot be observed.

use super::{Extended, Op, Program};
use crate::checked::Access;

pub(super) fn discarded(program: &mut Program) -> Access<()> {
    for function in &program.functions {
        let code = function.instructions.slice_mut(&mut program.instructions)?;
        for ip in 0..code.len() {
            let Some(Op::LoopStart {
                end, expression, ..
            }) = code.get(ip)
            else {
                continue;
            };
            let (end, expression) = (*end as usize, *expression);
            let following = code
                .get(end + 1..)
                .and_then(|rest| rest.iter().find(|op| !matches!(op, Op::Declare(_))));
            let unused = expression
                || matches!(following, Some(Op::Pop))
                || (function.returns_nil && matches!(following, Some(Op::Finish)));
            if unused {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Engine, Value};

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
}
