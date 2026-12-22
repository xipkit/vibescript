use crate::checked::Checked;
use crate::checked::violation;
use crate::{CallContext, Error, ErrorKind, Result, Value, scan, value::Kind};
use program::Program;
pub(crate) use search::Search;

pub(crate) mod matches;
pub(crate) mod operations;
mod output;
mod parse;
mod plan;
mod program;
mod search;
pub(crate) mod substitute;
mod unicode;
mod utility;
pub(crate) mod value;

pub(crate) use utility::Utility;

pub(crate) const MAX_PATTERN: usize = 16 << 10;
pub(crate) const MAX_TEXT: usize = 1 << 20;
const MAX_INSTRUCTIONS: usize = 100_000;

/// Refuses a pattern over the size limit, naming the operation as Go does.
pub(crate) fn pattern_limit<T>(ctx: &mut CallContext, method: &str) -> Result<T> {
    ctx.guard(
        ErrorKind::Memory,
        &format!("{method} pattern exceeds limit {MAX_PATTERN} bytes"),
    )
}

/// Refuses an input over the regex size limit; `what` names it after `method`,
/// such as `Regex.match text`, as Go does.
fn text_limit(ctx: &mut CallContext, bytes: &[u8], method: &str, what: &str) -> Result<()> {
    if bytes.len() > MAX_TEXT {
        ctx.guard(
            ErrorKind::Memory,
            &format!("{method} {what} exceeds limit {MAX_TEXT} bytes"),
        )
    } else {
        ctx.checkpoint()
    }
}

fn window(ctx: &mut CallContext, subject: &Value, start: usize, end: usize) -> Result<Value> {
    let bytes = subject.require_bytes()?;
    if start == 0 && end == bytes.len() {
        Ok(subject.clone())
    } else {
        ctx.bytes(bytes.span(start, end)?)
    }
}

/// Dispatches regex and substitution members for supported receiver types.
#[inline(always)]
pub(crate) fn member(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: &[(Value, Value)],
    block: bool,
) -> Result<Option<Value>> {
    match &receiver.0 {
        Kind::Bytes(_) | Kind::Regex(_) => {}
        Kind::Hash(hash) if hash.tag == crate::hash::Tag::Match => {}
        _ => return Ok(None),
    }
    dispatch_member(ctx, name, receiver, args, keywords, block)
}

#[inline(never)]
fn dispatch_member(
    ctx: &mut CallContext,
    name: &str,
    receiver: &Value,
    args: &[Value],
    keywords: &[(Value, Value)],
    block: bool,
) -> Result<Option<Value>> {
    match &receiver.0 {
        Kind::Bytes(_) => match name {
            "sub" | "sub!" | "gsub" | "gsub!" => {
                substitute::member(ctx, name, receiver, args, keywords)
            }
            "match" | "scan" => operations::member(ctx, name, receiver, args, !keywords.is_empty()),
            "match?" => match_predicate(ctx, receiver, args, !keywords.is_empty()).map(Some),
            _ => Ok(None),
        },
        Kind::Regex(_) | Kind::Hash(_) => {
            value::member(ctx, name, receiver, args, !keywords.is_empty(), block)
        }
        _ => Ok(None),
    }
}

/// Tests a string against the supplied pattern and optional offset.
pub(crate) fn match_predicate(
    ctx: &mut CallContext,
    receiver: &Value,
    args: &[Value],
    keywords: bool,
) -> Result<Value> {
    if keywords {
        return Err(Error::new(
            ErrorKind::Argument,
            "string.match? does not accept keyword arguments",
        ));
    }
    let Some((pattern, offsets)) = args.split_first().filter(|(_, rest)| rest.len() <= 1) else {
        return Err(Error::new(
            ErrorKind::Argument,
            "string.match? expects a pattern and optional offset",
        ));
    };
    if !matches!(pattern.0, Kind::Bytes(_) | Kind::Regex(_)) {
        return Err(Error::new(
            ErrorKind::Type,
            "string.match? pattern must be string or regex",
        ));
    }
    let negative = || {
        Error::new(
            ErrorKind::Argument,
            "string.match? offset must be non-negative integer",
        )
    };
    let offset = if let Some(offset) = offsets.first() {
        crate::sequence::integer(offset).map_err(|mut error| {
            error.message = negative().message;
            error
        })?
    } else {
        0
    };
    if offset < 0 {
        return Err(negative());
    }
    let text = receiver.require_bytes()?;
    if matches!(&pattern.0, Kind::Bytes(pattern) if pattern.data().len() > MAX_PATTERN) {
        return pattern_limit(ctx, "string.match?");
    }
    text_limit(ctx, text, "string.match?", "text")?;
    let compiled = if matches!(pattern.0, Kind::Regex(_)) {
        None
    } else {
        Some(Program::compile(ctx, pattern.clone(), "string.match?")?)
    };
    let program = match &pattern.0 {
        Kind::Regex(regex) => regex.view()?,
        _ => compiled
            .as_ref()
            .ok_or(violation("string pattern must be compiled"))?
            .view()?,
    };
    let mut position = 0;
    let mut remaining = offset.unsigned_abs();
    while remaining > 0 && position < text.len() {
        ctx.charge(1)?;
        position += scan::rune(text.tail(position)?).1;
        remaining -= 1;
    }
    if remaining > 0 {
        return Ok(Value::boolean(false));
    }
    Search::one(ctx, program, false, text, position, |_, found| {
        Ok(Value::boolean(found.is_some()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn corrupted_program_source_returns_an_internal_error() {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut program = Program::compile(&mut ctx, Value::bytes(b"a"), "Regex.match").unwrap();
        program.source = Value::nil();
        let error = match program.view() {
            Ok(_) => panic!("corrupted regex source was accepted"),
            Err(error) => Error::from(error),
        };
        assert_eq!(error.kind, ErrorKind::Internal);
    }

    #[test]
    fn missing_match_and_substitution_block_results_are_internal_errors() {
        let mut ctx = CallContext::new(CallOptions::default());
        let receiver = Value::bytes(b"a");
        let args = [Value::regex(b"a", "").unwrap()];
        let mut matcher = operations::Driver::new(&mut ctx, "match", &receiver, &args, false, true)
            .unwrap()
            .unwrap();
        assert!(matches!(
            matcher.advance(&mut ctx, None).unwrap(),
            crate::iteration::Progress::Yield(..)
        ));
        let error = match matcher.advance(&mut ctx, None) {
            Ok(_) => panic!("missing match result was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind, ErrorKind::Internal);
        let mut substitute = substitute::Driver::new(&mut ctx, "sub", &receiver, &args, &[], true)
            .unwrap()
            .unwrap();
        assert!(matches!(
            substitute.advance(&mut ctx, None).unwrap(),
            crate::iteration::Progress::Yield(..)
        ));
        let error = match substitute.advance(&mut ctx, None) {
            Ok(_) => panic!("missing substitution result was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind, ErrorKind::Internal);
    }

    #[test]
    fn compiled_program_search_and_capture_charges_have_independent_lifetimes() {
        let mut ctx = CallContext::new(CallOptions::default());
        let program = Program::compile(&mut ctx, Value::bytes(b"(a+)(b?)"), "Regex.match").unwrap();
        assert!(ctx.stats().retained_memory_bytes > 0);
        let mut search = Search::new(&mut ctx, program.view().unwrap(), true).unwrap();
        let captures = search
            .find(&mut ctx, program.view().unwrap(), b"zaab", 0)
            .unwrap()
            .unwrap();
        assert_eq!(&*captures, &[1, 4, 1, 3, 3, 4]);
        let search::Captures::Groups(captures) = captures else {
            panic!("expected group offsets")
        };
        drop(search);
        drop(program);
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            captures.data.capacity() * size_of::<usize>()
        );
        drop(captures);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn instruction_expansion_is_rejected_before_program_allocation() {
        let mut ctx = CallContext::new(CallOptions::default());
        let source = format!("(?:{}){{1000}}", "a".repeat(101));
        let error = Program::compile(&mut ctx, Value::bytes(source.into_bytes()), "Regex.match")
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Memory);
        assert!(ctx.stats().peak_memory_bytes < 65536);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert_eq!(error.class(), Some(crate::ErrorClass::Limit));
        ctx.charge(1).unwrap();
    }

    #[test]
    fn capture_state_storage_cannot_bypass_the_memory_budget() {
        let mut ctx = CallContext::new(CallOptions::default());
        let program =
            Program::compile(&mut ctx, Value::bytes(b"(a?){1000}"), "Regex.match").unwrap();
        let baseline = ctx.stats().retained_memory_bytes;
        ctx.options.limits.memory_bytes = Some(baseline + 32768);
        let mut search = Search::new(&mut ctx, program.view().unwrap(), true).unwrap();
        let error = search
            .find(&mut ctx, program.view().unwrap(), b"a", 0)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Memory);
        drop(search);
        assert_eq!(ctx.stats().retained_memory_bytes, baseline);
        assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);
    }
}
