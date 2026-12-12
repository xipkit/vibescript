use super::*;
use crate::{CallOptions, Engine, budget::CHUNK};

#[test]
fn rejected_additions_preserve_local_buffers() {
    let script = Engine::new().compile("nil").unwrap();
    let text = b"original string value";
    let one_chunk = CHUNK.div_ceil(64) as u64;
    for (kind, array) in [
        (ErrorKind::Type, false),
        (ErrorKind::Steps, false),
        (ErrorKind::Steps, true),
    ] {
        let mut execution =
            Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let ctx = &mut execution.context;
        let storage = &mut execution.run.as_mut().unwrap().storage;
        let slot = storage.locals.data.len();
        let (left, right) = match (kind, array) {
            (ErrorKind::Type, _) => (ctx.bytes(text).unwrap(), Value::nil()),
            (_, false) => (
                ctx.bytes(text).unwrap(),
                ctx.bytes(&[b'x'; 2 * CHUNK]).unwrap(),
            ),
            _ => (
                ctx.array(&[Value::int(7)]).unwrap(),
                ctx.array(&vec![Value::int(8); 2 * CHUNK / size_of::<Value>()])
                    .unwrap(),
            ),
        };
        storage.locals.push(ctx, Some(left.clone())).unwrap();
        if kind == ErrorKind::Steps {
            let depth_checks = right.as_array().map_or(0, |items| items.len() as u64);
            // Let the first chunk append before exhausting the next charge.
            ctx.options.limits.steps = Some(ctx.stats().steps + depth_checks + one_chunk);
        }
        let error = add_local(ctx, storage, slot, left, right).unwrap_err();
        assert_eq!(error.kind, kind);
        let preserved = storage.locals.at(slot).unwrap().as_ref().unwrap();
        if array {
            let items = preserved.as_array().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].as_int(), Some(7));
        } else {
            assert_eq!(preserved.as_bytes(), Some(text.as_slice()));
        }
    }
}
