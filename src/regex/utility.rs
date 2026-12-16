use super::{
    MAX_PATTERN,
    operations::Cursor,
    pattern_limit,
    program::{Program, View},
    search::{ABSENT, Search},
    text_limit, unicode, window,
};
use crate::checked::{Checked, violation};
use crate::{CallContext, Error, ErrorKind, Result, Value, scan, value::Kind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Utility {
    Match,
    Replace,
    ReplaceAll,
}

impl Utility {
    pub fn name(self) -> &'static str {
        match self {
            Self::Match => "Regex.match",
            Self::Replace => "Regex.replace",
            Self::ReplaceAll => "Regex.replace_all",
        }
    }

    pub fn call(
        self,
        ctx: &mut CallContext,
        args: &[Value],
        keywords: &[(Value, Value)],
        block: bool,
    ) -> Result<Value> {
        let name = self.name();
        let shape = if self == Self::Match {
            "pattern and text"
        } else {
            "text, pattern, replacement"
        };
        let refused = if args.len() != if self == Self::Match { 2 } else { 3 } {
            format!("{name} expects {shape}")
        } else if !keywords.is_empty() {
            format!("{name} does not accept keyword arguments")
        } else if block {
            format!("{name} does not accept blocks")
        } else {
            String::new()
        };
        if !refused.is_empty() {
            return Err(Error::new(ErrorKind::Argument, refused));
        }
        if args.iter().any(|arg| !matches!(arg.0, Kind::Bytes(_))) {
            return Err(Error::new(
                ErrorKind::Type,
                format!("{name} expects string {shape}"),
            ));
        }
        let (pattern, text) = if self == Self::Match {
            (args.at(0)?, args.at(1)?)
        } else {
            (args.at(1)?, args.at(0)?)
        };
        if pattern.require_bytes()?.len() > MAX_PATTERN {
            return pattern_limit(ctx, name);
        }
        text_limit(ctx, text.require_bytes()?, name, "text")?;
        if self != Self::Match {
            text_limit(ctx, args.at(2)?.require_bytes()?, name, "replacement")?;
        }
        let program = Program::compile(ctx, pattern.clone(), self.name())?;
        let program = program.view()?;
        if self == Self::Match {
            return Search::one(
                ctx,
                program,
                false,
                text.require_bytes()?,
                0,
                |ctx, found| match found {
                    Some(indices) => window(ctx, text, *indices.at(0)?, *indices.at(1)?),
                    None => Ok(Value::nil()),
                },
            );
        }
        let mut search = Search::new(ctx, program, true)?;
        replace(
            ctx,
            program,
            &mut search,
            text,
            args.at(2)?.require_bytes()?,
            self == Self::ReplaceAll,
        )
    }
}

fn replacement_name<'a>(
    ctx: &mut CallContext,
    template: &'a [u8],
) -> Result<Option<(&'a [u8], usize)>> {
    let braced = template.first() == Some(&b'{');
    let start = usize::from(braced);
    let mut end = start;
    let letters = unicode::group(b"L")
        .ok_or(violation("Unicode letter group must exist"))?
        .0;
    let digits = unicode::group(b"Nd")
        .ok_or(violation("Unicode decimal digit group must exist"))?
        .0;
    while end < template.len() {
        ctx.charge(1)?;
        let (rune, width, _) = scan::rune(template.tail(end)?);
        if rune != '_'
            && !unicode::contains(letters, rune as u32)
            && !unicode::contains(digits, rune as u32)
        {
            break;
        }
        end += width;
    }
    if end == start || (braced && template.get(end) != Some(&b'}')) {
        return Ok(None);
    }
    Ok(Some((
        template.span(start, end)?,
        end + usize::from(braced),
    )))
}

fn expand(
    ctx: &mut CallContext,
    program: View<'_>,
    mut template: &[u8],
    text: &[u8],
    indices: &[usize],
    mut emit: impl FnMut(&mut CallContext, &[u8]) -> Result<()>,
) -> Result<()> {
    let source = program.source;
    while !template.is_empty() {
        let mut offset = 0;
        while offset < template.len() {
            let chunk = template.span(offset, offset + (template.len() - offset).min(4096))?;
            if let Some(found) = chunk.iter().position(|&byte| byte == b'$') {
                ctx.work_bytes(found + 1)?;
                offset += found;
                break;
            }
            ctx.work_bytes(chunk.len())?;
            offset += chunk.len();
        }
        emit(ctx, template.span(0, offset)?)?;
        template = template.tail(offset)?;
        if template.is_empty() {
            break;
        }
        template = template.tail(1)?;
        if template.first() == Some(&b'$') {
            template = template.tail(1)?;
            emit(ctx, b"$")?;
            continue;
        }
        let Some((name, consumed)) = replacement_name(ctx, template)? else {
            emit(ctx, b"$")?;
            continue;
        };
        template = template.tail(consumed)?;
        let numeric = name.len() <= 9
            && (name.len() == 1 || name.first() != Some(&b'0'))
            && name.iter().all(u8::is_ascii_digit);
        let mut slot = None;
        if numeric {
            let index = name
                .iter()
                .fold(0usize, |n, &byte| n * 10 + usize::from(byte - b'0'));
            if indices.get(2 * index).is_some_and(|&start| start != ABSENT) {
                slot = Some(index);
            }
        } else {
            for (index, &(start, end)) in program.names.iter().enumerate() {
                ctx.charge(1)?;
                if end - start == name.len() {
                    ctx.work_bytes(name.len())?;
                    if source.span(start, end)? == name && *indices.at(2 * index)? != ABSENT {
                        slot = Some(index);
                        break;
                    }
                }
            }
        }
        if let Some(slot) = slot {
            emit(
                ctx,
                text.span(*indices.at(2 * slot)?, *indices.at(2 * slot + 1)?)?,
            )?;
        }
    }
    Ok(())
}

fn replace(
    ctx: &mut CallContext,
    program: View<'_>,
    search: &mut Search,
    text: &Value,
    replacement: &[u8],
    all: bool,
) -> Result<Value> {
    let bytes = text.require_bytes()?;
    let method = if all {
        Utility::ReplaceAll.name()
    } else {
        Utility::Replace.name()
    };
    super::output::replace(
        ctx,
        text,
        method,
        ErrorKind::Memory,
        replacement.len(),
        None,
        |ctx, out| {
            let mut cursor = Cursor::default();
            let mut copied = 0;
            let mut matched = false;
            while let Some(indices) = cursor.next(ctx, search, program, bytes)? {
                matched = true;
                out.push(ctx, bytes.span(copied, *indices.at(0)?)?)?;
                expand(ctx, program, replacement, bytes, &indices, |ctx, piece| {
                    out.push(ctx, piece)
                })?;
                copied = *indices.at(1)?;
                if !all {
                    break;
                }
                search.recycle(ctx, indices)?;
            }
            if matched {
                out.push(ctx, bytes.tail(copied)?)?;
            }
            Ok(matched)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CallOptions;

    #[test]
    fn replacement_expansion_is_projected_before_allocating_output() {
        let mut ctx = CallContext::new(CallOptions::default());
        ctx.options.limits.steps = None;
        let text = ctx.bytes(&vec![b'x'; 65536]).unwrap();
        let program = Program::compile(&mut ctx, Value::bytes(b"(x+)"), "Regex.match").unwrap();
        let mut search = Search::new(&mut ctx, program.view().unwrap(), true).unwrap();
        drop(
            search
                .find(
                    &mut ctx,
                    program.view().unwrap(),
                    text.as_bytes().unwrap(),
                    0,
                )
                .unwrap(),
        );
        let baseline = ctx.stats();
        let error = replace(
            &mut ctx,
            program.view().unwrap(),
            &mut search,
            &text,
            b"$1$1$1$1$1$1$1$1$1$1$1$1$1$1$1$1$1",
            true,
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Memory);
        assert_eq!(ctx.stats().peak_memory_bytes, baseline.peak_memory_bytes);
        assert_eq!(error.class(), Some(crate::ErrorClass::Limit));
        ctx.charge(1).unwrap();
    }

    #[test]
    fn unmatched_replacement_needs_no_copy_of_the_subject() {
        let mut ctx = CallContext::new(CallOptions::default());
        let text = ctx.bytes(&vec![b'x'; 65536]).unwrap();
        let input_memory = ctx.stats().retained_memory_bytes;
        let program = Program::compile(&mut ctx, Value::bytes(b"^z"), "Regex.match").unwrap();
        let mut search = Search::new(&mut ctx, program.view().unwrap(), true).unwrap();
        assert!(
            search
                .find(
                    &mut ctx,
                    program.view().unwrap(),
                    text.as_bytes().unwrap(),
                    0
                )
                .unwrap()
                .is_none()
        );
        let baseline = ctx.stats();
        ctx.options.limits.memory_bytes = Some(baseline.peak_memory_bytes + 1024);
        let output = replace(
            &mut ctx,
            program.view().unwrap(),
            &mut search,
            &text,
            b"replacement",
            true,
        )
        .unwrap();
        assert_eq!(
            output.as_bytes().unwrap().as_ptr(),
            text.as_bytes().unwrap().as_ptr()
        );
        drop(search);
        drop(program);
        assert_eq!(ctx.stats().retained_memory_bytes, input_memory);
    }
}
