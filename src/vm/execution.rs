use super::*;
use crate::{CallOptions, Outcome, Script};
use std::collections::BTreeMap;

pub(crate) struct Execution {
    pub(super) context: CallContext,
    pub(super) run: Option<Run>,
    code: Arc<crate::code::Code>,
    function: usize,
}

impl Execution {
    pub(crate) fn call_with_stats(
        script: &Script,
        name: &str,
        args: &[Value],
        options: CallOptions,
    ) -> (Result<Value>, crate::Stats) {
        let mut execution = Self::open(script, options);
        let result = execution.start(script, name, args, &[]).and_then(|()| {
            let result = execution
                .run
                .as_mut()
                .ok_or(violation("execution must have a run"))?
                .run(&mut execution.context);
            execution.complete(result).map(|outcome| outcome.value)
        });
        if result.is_err() {
            execution.release_execution();
            crate::objects::cleanup(&mut execution.context);
            execution.context.code_roots = None;
            execution.context.host_roots = None;
        }
        let stats = execution.context.stats();
        (result, stats)
    }

    pub(crate) fn new(
        script: &Script,
        name: &str,
        args: &[Value],
        keywords: &[(String, Value)],
        options: CallOptions,
    ) -> Result<Self> {
        let mut execution = Self::open(script, options);
        execution.start(script, name, args, keywords)?;
        Ok(execution)
    }

    /// Calls a named function to completion. The execution stays in place
    /// throughout, since it is too large to move cheaply.
    pub(crate) fn call(
        script: &Script,
        name: &str,
        args: &[Value],
        keywords: &[(String, Value)],
        options: CallOptions,
    ) -> Result<Outcome> {
        let mut execution = Self::open(script, options);
        execution.start(script, name, args, keywords)?;
        let result = execution
            .run
            .as_mut()
            .ok_or(violation("execution must have a run"))?
            .run(&mut execution.context);
        execution.complete(result)
    }

    #[inline]
    fn open(script: &Script, options: CallOptions) -> Self {
        let mut execution = Self {
            context: CallContext::new(options),
            run: None,
            code: script.inner.code.clone(),
            function: 0,
        };
        let context = &mut execution.context;
        context.strict_effects = script.inner.strict_effects;
        context.random_source = script.inner.random_source.clone();
        context.output_writer = script.inner.output_writer.clone();
        context.error_writer = script.inner.error_writer.clone();
        execution
    }

    fn start(
        &mut self,
        script: &Script,
        name: &str,
        args: &[Value],
        keywords: &[(String, Value)],
    ) -> Result<()> {
        self.context.options.validate()?;
        self.context.checkpoint()?;
        self.function = *script.inner.code.program.names.get(name).ok_or_else(|| {
            crate::members::suggest::missing_function(
                &mut self.context,
                &script.inner.code.program,
                name,
            )
        })?;
        self.context.code_roots = Some(Buffer::empty());
        self.context.host_roots = Some(Buffer::empty());
        let function = self.function;
        self.run = Some(
            Run::new(
                &self.code,
                &script.inner.loader,
                &mut self.context,
                function,
                args,
                keywords,
            )
            .map_err(|error| diagnose(&self.code.program, &[], function, error))?,
        );
        Ok(())
    }

    /// Runs like [`Self::run`] and also returns the root bindings the entry
    /// leaves behind: every supplied global with the value the call left in
    /// it, the classes, modules and enums the script declares unless a global
    /// shadowed them, and the entry frame's assigned named locals, which take
    /// precedence.
    pub(crate) fn run_bindings(mut self) -> Result<(Outcome, BTreeMap<String, Value>)> {
        let run = self
            .run
            .as_mut()
            .ok_or(violation("execution must have a run"))?;
        run.storage.root_locals = Some(Buffer::empty());
        let result = run.run(&mut self.context);
        let captured = result.and_then(|value| {
            let globals = self.final_globals()?;
            let declared = self.declared_values()?;
            let run = self
                .run
                .as_mut()
                .ok_or(violation("execution must have a run"))?;
            let locals = run.storage.root_locals.take().unwrap_or_else(Buffer::empty);
            Ok((value, globals, declared, locals))
        });
        let (result, mut globals, mut declared, mut locals) = match captured {
            Ok((value, globals, declared, locals)) => (Ok(value), globals, declared, locals),
            Err(error) => (
                Err(error),
                Buffer::empty(),
                Buffer::empty(),
                Buffer::empty(),
            ),
        };
        let code = self.code.clone();
        let entry = self.function;
        let mut bindings = std::mem::take(&mut self.context.options.globals);
        let outcome = self.complete_with(result, |ctx| {
            for (_, value) in &mut globals.data {
                value.shrink_grown_buffers(ctx);
            }
            for (_, value) in &mut declared.data {
                value.shrink_grown_buffers(ctx);
            }
            for (_, value) in &mut locals.data {
                value.shrink_grown_buffers(ctx);
            }
        })?;
        let mut updates = globals.data.into_iter().peekable();
        for (index, value) in bindings.values_mut().enumerate() {
            if let Some((_, updated)) = updates.next_if(|(position, _)| *position == index) {
                *value = updated;
            }
        }
        for (name, &index) in &code.program.declaration_names {
            if let Some((_, value)) = declared.data.iter().find(|(i, _)| *i == index) {
                bindings
                    .entry(name.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        let names = code
            .program
            .functions
            .at(entry)?
            .local_names(&code.program)?;
        for (slot, value) in locals.data {
            bindings.insert(names.at(slot)?.clone(), value);
        }
        Ok((outcome, bindings))
    }

    /// Materializes the root script's top-level class, module and enum
    /// declarations that no supplied global shadows, keyed by declaration
    /// index. Nested modules stay reachable through their parents.
    fn declared_values(&mut self) -> Result<Buffer<(usize, Value)>> {
        let mut values = Buffer::empty();
        let run = self
            .run
            .as_mut()
            .ok_or(violation("execution must have a run"))?;
        let program = run.root.clone();
        for (name, &index) in &program.declaration_names {
            self.context.charge(1)?;
            if name.contains("::") || self.context.options.globals.contains_key(name) {
                continue;
            }
            let value = declaration_value(&program, &mut self.context, &mut run.storage, index)?;
            values.push(&mut self.context, (index, value))?;
        }
        Ok(values)
    }

    /// Reads the current value of each supplied global the call imported,
    /// keyed by its position in name order. Unread globals keep the host's value.
    fn final_globals(&mut self) -> Result<Buffer<(usize, Value)>> {
        let mut values = Buffer::empty();
        let run = self
            .run
            .as_ref()
            .ok_or(violation("execution must have a run"))?;
        if run.storage.bindings.buffer.data.is_empty() {
            return Ok(values);
        }
        let names = std::mem::take(&mut self.context.options.globals);
        let result = (|| {
            for (index, name) in names.keys().enumerate() {
                let Some(slot) = run
                    .storage
                    .bindings
                    .find(&mut self.context, name.as_bytes())?
                else {
                    continue;
                };
                let value = run.storage.bindings.buffer.at(slot)?.1.clone();
                if !matches!(value.0, Kind::Host(_)) {
                    crate::exports::check(&mut self.context, &value)?;
                }
                values.push(&mut self.context, (index, value))?;
            }
            Ok(())
        })();
        self.context.options.globals = names;
        result.map(|()| values)
    }

    #[cfg(any(test, feature = "tokio"))]
    pub(super) fn finish(mut self, result: Result<Value>) -> Result<Outcome> {
        self.complete(result)
    }

    fn complete(&mut self, result: Result<Value>) -> Result<Outcome> {
        self.complete_with(result, |_| {})
    }

    fn complete_with(
        &mut self,
        result: Result<Value>,
        shrink_extra: impl FnOnce(&CallContext),
    ) -> Result<Outcome> {
        let result = result.map_err(|error| self.diagnose(error));
        self.release_execution();
        let mut value = result?;
        crate::objects::finish(&mut self.context)?;
        self.context.code_roots = None;
        self.context.host_roots = None;
        if self.context.has_grown_buffers() {
            value.shrink_grown_buffers(&self.context);
            shrink_extra(&self.context);
        }
        self.context.checkpoint()?;
        Ok(Outcome {
            value,
            stats: self.context.stats(),
        })
    }

    /// Attaches the invocation's source and call frames to a failure.
    pub(super) fn diagnose(&self, error: Error) -> Error {
        let frames = self
            .run
            .as_ref()
            .map_or(&[][..], |run| run.frames.data.as_slice());
        diagnose(&self.code.program, frames, self.function, error)
    }

    fn release_execution(&mut self) {
        self.context.regex_search = None;
        self.context.regex_captures = Buffer::empty();
        self.context.regex_literals = crate::bytecode::RegexImports::empty();
        self.context.enum_rebind = crate::enums::Rebind::default();
        self.run = None;
        self.context.random = None;
        self.context.entropy = None;
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        self.release_execution();
        crate::objects::cleanup(&mut self.context);
        self.context.code_roots = None;
        self.context.host_roots = None;
    }
}

/// Records the entry frame's assigned, named local slots as it returns, so
/// they survive the unwind for [`Execution::run_bindings`].
pub(super) fn capture_root_locals(
    ctx: &mut CallContext,
    frame: &Frame,
    storage: &mut Storage,
) -> Result<()> {
    let function = frame.program.functions.at(frame.required_function()?)?;
    let mut captured = Buffer::empty();
    for (slot, name) in function.local_names(&frame.program)?.iter().enumerate() {
        ctx.charge(1)?;
        if name.is_empty() || name.starts_with('\0') {
            continue;
        }
        if let Some(value) = storage.locals.at(frame.local_base() + slot)? {
            crate::exports::check(ctx, value)?;
            captured.push(ctx, (slot, value.clone()))?;
        }
    }
    storage.root_locals = Some(captured);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, Limits};

    #[test]
    fn regex_literals_share_an_import_and_yield_its_space_under_pressure() {
        let script = Engine::new().compile(r"/\A[a-z]{8}\z/i").unwrap();
        let mut execution =
            Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let program = &execution.run.as_ref().unwrap().root;
        let ctx = &mut execution.context;
        let before = ctx.stats().retained_memory_bytes;
        let uncached = program.regexes[0].value(ctx).unwrap();
        let imported_bytes = ctx.stats().retained_memory_bytes - before;
        drop(uncached);

        let first = regex_literal(ctx, program, 0).unwrap();
        let second = regex_literal(ctx, program, 0).unwrap();
        let (Kind::Regex(first), Kind::Regex(second)) = (first.0, second.0) else {
            panic!("expected imported regex values")
        };
        assert!(Arc::ptr_eq(&first, &second));
        drop((first, second));

        ctx.options.limits = Limits {
            memory_bytes: Some(before + imported_bytes),
            ..Limits::default()
        };
        let pressure = ctx.reserve(imported_bytes).unwrap();
        assert!(ctx.regex_literals.get(0, 0).is_none());
        drop(pressure);

        let retry = regex_literal(ctx, program, 0).unwrap();
        assert!(ctx.regex_literals.get(0, 0).is_some());
        assert_eq!(ctx.stats().retained_memory_bytes, before + imported_bytes);
        drop(retry);
        let pressure = ctx.reserve(imported_bytes).unwrap();
        assert!(ctx.regex_literals.get(0, 0).is_none());
        drop(pressure);
        assert_eq!(ctx.stats().retained_memory_bytes, before);
    }
}
