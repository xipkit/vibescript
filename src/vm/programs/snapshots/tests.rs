use crate::{
    CallOptions, Capability, Engine, ErrorKind, HostMethod, Stats, Value, actor::Actor,
    budget::Memory,
};
use std::{sync::Arc, time::Instant};

#[test]
fn host_round_trip_walks_shared_containers_once() {
    let mut engine = Engine::new();
    engine.register("echo", |_, args| Ok(args[0].clone()));
    let script = engine
        .compile(
            r#"
class Item
end
def run(n: int) -> int
  x: any = [Item.new]
  for i in 0...n
    pair = {left: x, right: x}
    x = [pair, pair]
  end
  echo(x).as(array<any>).length
end
"#,
        )
        .unwrap();
    let steps = |n| {
        let result = script
            .call("run", &[Value::int(n)], CallOptions::default())
            .unwrap();
        assert_eq!(result.value.as_int(), Some(2));
        assert_eq!(result.stats.retained_memory_bytes, 0);
        result.stats.steps
    };
    let small = steps(16);
    let large = steps(32);
    assert!(large < 3 * small, "{small} -> {large}");
}

#[derive(Clone, Copy, Debug)]
enum Limit {
    Measure,
    Steps(u64),
    Memory(usize),
    Cancel,
    Deadline,
}

#[derive(Default)]
struct Observation {
    before: Stats,
    after: Stats,
    error: Option<ErrorKind>,
    memory: Option<Arc<Memory>>,
    called: bool,
}

fn probe(limit: Limit) -> (crate::Result<crate::Outcome>, Observation) {
    let observed = Arc::new(Actor::new(Observation::default()));
    let record = observed.clone();
    let method = HostMethod::new_with_block("cap.capture", move |call, _, _| {
        let ctx = call.context();
        let before = ctx.stats();
        let memory = Some(ctx.identity());
        let previous = ctx.options.limits.clone();
        match limit {
            Limit::Measure => (),
            Limit::Steps(work) => ctx.options.limits.steps = Some(before.steps + work),
            Limit::Memory(bytes) => {
                ctx.options.limits.memory_bytes = Some(before.retained_memory_bytes + bytes);
            }
            Limit::Cancel => ctx.cancellation().cancel(),
            Limit::Deadline => ctx.options.deadline = Some(Instant::now()),
        }
        let result = call.receiver();
        let ctx = call.context();
        let after = ctx.stats();
        assert!(ctx.snapshot_objects.is_none());
        assert!(ctx.snapshot_namespaces.is_none());
        assert!(ctx.pending_objects.data.is_empty());
        assert!(!ctx.importing_objects);
        let error = result.as_ref().err().map(|error| error.kind);
        if let Some(kind) = error {
            assert_eq!(ctx.checkpoint().unwrap_err().kind, kind);
        }
        ctx.options.limits = previous;
        let previous = record.with(|record| {
            std::mem::replace(
                record,
                Observation {
                    before,
                    after,
                    error,
                    memory,
                    called: true,
                },
            )
        });
        drop(previous);
        // The callback deliberately ignores failures; the invocation must still
        // surface a latched error after the temporary snapshot state is cleared.
        Ok(Value::nil())
    });
    // The program stores a module in the capability's slots, so the
    // receiver the callback reads holds its state.
    let capability = Capability::from_value(
        "cap",
        Value::object(vec![
            (b"slots".to_vec(), Value::array(vec![])),
            (b"capture".to_vec(), method.value()),
        ]),
    );
    let mut engine = Engine::new();
    engine.declare_capability(&capability).unwrap();
    let result = engine
        .compile(
            "module Data
               ITEMS=(1..256).to_a
               @@value: int=4
               def self.value -> int; @@value; end
             end
             cap.slots.push(Data)
             cap.capture
             7",
        )
        .unwrap()
        .run(CallOptions {
            capabilities: vec![capability],
            ..CallOptions::default()
        });
    let observation = observed.with(std::mem::take);
    assert!(observation.called, "{limit:?}");
    assert_eq!(
        observation.memory.as_ref().map(Arc::strong_count),
        Some(1),
        "{limit:?}"
    );
    (result, observation)
}

#[test]
fn vm_snapshot_limits_are_exact_latched_and_release_partial_state() {
    let (result, measured) = probe(Limit::Measure);
    assert_eq!(result.unwrap().value.as_int(), Some(7));
    assert!(measured.error.is_none());
    assert!(measured.after.peak_memory_bytes > measured.before.peak_memory_bytes);
    let work = measured.after.steps - measured.before.steps;
    let bytes = measured.after.peak_memory_bytes - measured.before.retained_memory_bytes;
    for limit in [Limit::Steps(work), Limit::Memory(bytes)] {
        let (result, observation) = probe(limit);
        assert!(observation.error.is_none(), "{limit:?}");
        assert_eq!(result.unwrap().value.as_int(), Some(7));
    }
    let mut failures = vec![
        (Limit::Cancel, ErrorKind::Cancelled),
        (Limit::Deadline, ErrorKind::Deadline),
    ];
    for allowed in [0, 1, work / 4, work / 2, work - 1] {
        failures.push((Limit::Steps(allowed), ErrorKind::Steps));
    }
    for allowed in [0, 1, bytes / 4, bytes / 2, bytes - 1] {
        failures.push((Limit::Memory(allowed), ErrorKind::Memory));
    }
    for (limit, kind) in failures {
        let (result, observation) = probe(limit);
        assert_eq!(observation.error, Some(kind), "{limit:?}");
        assert_eq!(result.unwrap_err().kind, kind, "{limit:?}");
    }
}

#[test]
fn snapshot_and_export_work_for_plain_data_is_independent_of_width() {
    let script = Engine::new().compile("nil").unwrap();
    let mut execution =
        crate::vm::Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
    let ctx = &mut execution.context;
    let storage = &execution.run.as_mut().unwrap().storage;
    ctx.has_exports = true;
    let mut measure = |width| {
        let array = Value::array(vec![Value::int(7); width]);
        let hash = Value::hash(vec![(b"items".to_vec(), array)]);
        let original = ctx.import(&hash).unwrap();
        let before = ctx.stats();
        crate::exports::check(ctx, &original).unwrap();
        let copy = super::snapshot(ctx, storage, &original).unwrap();
        assert!(crate::address::same_storage(&copy, &original));
        assert_eq!(
            ctx.stats().retained_memory_bytes,
            before.retained_memory_bytes
        );
        ctx.stats().steps - before.steps
    };
    assert_eq!(measure(1), measure(4096));
}
