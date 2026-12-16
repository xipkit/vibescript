use super::*;

pub(super) struct AddStep<'x> {
    pub(super) add: &'x Expr,
    pub(super) left: &'x Expr,
    pub(super) right: &'x Expr,
}

impl Compiler<'_> {
    fn number_pair(&self, a: &Expr, b: &Expr) -> bool {
        self.facts
            .number(a)
            .is_some_and(|number| self.facts.number(b) == Some(number))
    }

    /// Emits numeric arithmetic without a dynamic operator-overload probe.
    pub(super) fn number_binary(&mut self, op: &str, a: &Expr, b: &Expr) -> Result<usize> {
        let number = self.number_pair(a, b);
        let instruction = self.binary(op)?;
        let Op::Binary(operator, _) = *self.instructions.code.at(instruction)? else {
            return Err(crate::checked::internal("binary instruction expected"));
        };
        *self.instructions.code.at_mut(instruction)? = Op::Binary(operator, number);
        Ok(instruction)
    }

    /// Emits a fused addition with the same proof about its operands.
    pub(super) fn number_store(
        &mut self,
        slot: usize,
        a: &Expr,
        b: &Expr,
    ) -> crate::checked::Access<usize> {
        Ok(self.emit(Op::AddStore(narrow(slot)?, self.number_pair(a, b))))
    }

    /// Recognizes a left-associated `name = name + e1 + e2 + ...` chain on a
    /// non-file own uncaptured local outside any local handler when no tail operand
    /// (`e2..`) can observe `name`, invoke a block, or jump/unwind locally.
    pub(super) fn chained_add_store<'x>(
        &self,
        name: &Name,
        rhs: &'x Expr,
        left: &'x Expr,
    ) -> Result<Option<(&'x Expr, Buffer<AddStep<'x>>)>> {
        if !matches!(left.node, Node::Binary("+", ..))
            || self.handler_depth != 0
            || self.program.file
            || self.facts.number(rhs).is_some()
            || self.outer_binding(name)?.is_some()
        {
            return Ok(None);
        }
        let mut steps = Buffer::new();
        let mut current = rhs;
        while let Node::Binary("+", l, r) = &current.node {
            steps.push(
                self.work,
                AddStep {
                    add: current,
                    left: l.as_ref(),
                    right: r.as_ref(),
                },
            )?;
            current = l;
        }
        let Node::Var(var) = &current.node else {
            return Ok(None);
        };
        if var != name || steps.len() < 2 {
            return Ok(None);
        }
        steps.reverse();
        for step in steps.iter().skip(1) {
            if !chain_tail_isolated(self.work, step.right, name)? {
                return Ok(None);
            }
        }
        Ok(Some((current, steps)))
    }
}

/// Reports whether `expr` cannot read or call `target_name`, invoke a block,
/// install a handler, or transfer control within the enclosing function.
fn chain_tail_isolated(
    work: &dyn crate::compilation::Work,
    expr: &Expr,
    target_name: &Name,
) -> Result<bool> {
    let mut pending = Buffer::new();
    pending.push(work, expr)?;
    while let Some(node) = pending.pop() {
        work.checkpoint()?;
        match &node.node {
            Node::Integer(_) | Node::BigInteger(..) | Node::Literal(_) | Node::Regex(..) => {}
            Node::Var(var) => {
                if var == target_name {
                    return Ok(false);
                }
            }
            Node::Template(parts, _) | Node::Array(parts) => {
                for part in parts {
                    pending.push(work, part)?;
                }
            }
            Node::Hash(entries) => {
                for (_, value) in entries {
                    pending.push(work, value)?;
                }
            }
            Node::Unary(_, inner) | Node::Member(inner, _) | Node::SafeMember(inner, _) => {
                pending.push(work, inner)?;
            }
            Node::Binary(_, a, b) => {
                pending.push(work, a)?;
                pending.push(work, b)?;
            }
            Node::Range(a, b, _) => {
                if let Some(a) = a {
                    pending.push(work, a)?;
                }
                if let Some(b) = b {
                    pending.push(work, b)?;
                }
            }
            Node::Conditional(branches, alt) => {
                for (cond, value) in branches {
                    pending.push(work, cond)?;
                    pending.push(work, value)?;
                }
                pending.push(work, alt)?;
            }
            Node::Call(callee, args, _) => {
                if callee == target_name {
                    return Ok(false);
                }
                for arg in args {
                    pending.push(work, &arg.value)?;
                }
            }
            Node::ComputedCall(callee, args) => {
                pending.push(work, callee)?;
                for arg in args {
                    pending.push(work, &arg.value)?;
                }
            }
            Node::Method(receiver, _, args, _) | Node::SafeMethod(receiver, _, args, _) => {
                pending.push(work, receiver)?;
                for arg in args {
                    pending.push(work, &arg.value)?;
                }
            }
            Node::Scope(receiver, _, args) => {
                pending.push(work, receiver)?;
                if let Some(args) = args {
                    for arg in args {
                        pending.push(work, &arg.value)?;
                    }
                }
            }
            Node::Index(receiver, indices) => {
                pending.push(work, receiver)?;
                for index in indices {
                    pending.push(work, index)?;
                }
            }
            Node::Try(_)
            | Node::Shape(..)
            | Node::Case(..)
            | Node::Compound(_)
            | Node::BlockCall(..)
            | Node::Yield(_) => return Ok(false),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Engine, Limits, Script};
    use std::sync::Arc;

    fn general(script: Script) -> (Script, usize) {
        let inner = Arc::try_unwrap(script.inner).ok().unwrap();
        let mut code = Arc::try_unwrap(inner.code).ok().unwrap();
        let program = &mut code.program;
        let mut count = 0;
        for function in 0..program.functions.len() {
            for op in program.instructions_mut(function).unwrap() {
                *op = match *op {
                    Op::Binary(operator, true) => {
                        count += 1;
                        Op::Binary(operator, false)
                    }
                    Op::AddStore(slot, true) => {
                        count += 1;
                        Op::AddStore(slot, false)
                    }
                    op => op,
                };
            }
        }
        let code = Arc::new(code);
        (
            Script {
                inner: Arc::new(crate::ScriptInner { code, ..inner }),
            },
            count,
        )
    }

    fn compare(source: &str) {
        let specialized = Engine::new().compile(source).unwrap();
        let (reference, count) = general(Engine::new().compile(source).unwrap());
        assert!(count > 0, "no specialization: {source}");
        let actual = specialized.run(CallOptions::default());
        let expected = reference.run(CallOptions::default());
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{source}");
        let (steps, peak) = expected.map_or((80, 1024), |out| {
            (out.stats.steps, out.stats.peak_memory_bytes)
        });
        for limit in 0..=steps {
            let options = || CallOptions {
                limits: Limits {
                    steps: Some(limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            };
            let actual = specialized.run(options());
            let expected = reference.run(options());
            assert_eq!(
                format!("{actual:?}"),
                format!("{expected:?}"),
                "{source}; steps={limit}"
            );
        }
        for limit in (0..=peak)
            .step_by(8)
            .chain([peak.saturating_sub(1), peak, peak + 1])
        {
            let options = || CallOptions {
                limits: Limits {
                    memory_bytes: Some(limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            };
            let actual = specialized.run(options());
            let expected = reference.run(options());
            assert_eq!(
                format!("{actual:?}"),
                format!("{expected:?}"),
                "{source}; bytes={limit}"
            );
        }
    }

    #[test]
    fn specialization_preserves_values_errors_and_every_step_boundary() {
        for (ty, a, b) in [
            ("int", "-7", "3"),
            ("int", "9223372036854775807", "1"),
            ("int", "-9223372036854775808", "-1"),
            ("int", "9007199254740993", "3"),
            ("int", "9223372036854775808", "0"),
            ("float", "-0.0", "0.0"),
            ("float", "0.0/0.0", "1.0/0.0"),
            ("float", "0.0/0.0", "0.0/0.0"),
            ("float", "-3.5", "2.0"),
        ] {
            for op in [
                "+", "-", "*", "/", "//", "%", "==", "!=", "<", "<=", ">", ">=", "<=>",
            ] {
                compare(&format!("a: {ty} = {a}\nb: {ty} = {b}\na {op} b"));
            }
        }
        for source in [
            "x=9223372036854775807\nx+=1\nx-=1\nx",
            "x=0.25\nx+=0.5\nx+0.0",
            "n=9223372036854775807\n[1,2,3].each { |v| n+=v }\nn-0",
            "x=0\ni=0\nwhile i<8\nx+=1 if i%3==0 && i != 3\ni+=1\nend\nx",
            "def f(x: any) -> int\nif x.is_type?(:int)\nx+1\nelse\n0\nend\nend\nf(3)",
        ] {
            compare(source);
        }
    }

    #[test]
    fn numeric_unions_keep_general_operations() {
        let script = Engine::new()
            .compile("def add(x: number, y: number) -> number\nx+y\nend\n[add(1,2),add(0.25,0.5)]")
            .unwrap();
        assert_eq!(general(script).1, 0);
    }
}
