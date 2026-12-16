use super::*;
use crate::{CallOptions, Engine, ErrorKind, Limits};

fn run_main(source: &str, options: CallOptions) -> Result<(Result<Value>, (usize, usize, usize))> {
    let script = Engine::new().compile(source)?;
    let mut execution = Execution::new(&script, "__main__", &[], &[], options)?;
    let result = execution
        .run
        .as_mut()
        .ok_or(violation("execution must have a run"))?
        .run(&mut execution.context);
    let lengths = execution
        .run
        .as_ref()
        .ok_or(violation("execution must have a run"))?
        .storage
        .addresses
        .stack_lengths();
    Ok((result, lengths))
}

#[test]
fn nested_and_rescued_indexed_writes_leave_address_stacks_empty() {
    let source = r#"
a = [[1, 2], [3, 4]]
b = [[10, 20]]
a[0][begin
  b[0][1] = 1
  1
end] = begin
  b[0][0] = 99
  99
end
a[1][0] = begin
  c = [[0]]
  c[0][0] = begin
    raise "boom"
  end
  0
rescue
  13
end
a[1][1] = begin
  m: hash<string, array<int>> = {}
  m["missing"][0] = 1
  0
rescue
  77
end
[a.fetch(0).fetch(0), a.fetch(0).fetch(1), a.fetch(1).fetch(0), a.fetch(1).fetch(1), b.fetch(0).fetch(0), b.fetch(0).fetch(1)]
"#;
    let (result, lengths) = run_main(source, CallOptions::default()).unwrap();
    assert_eq!(lengths, (0, 0, 0));
    let value = result.unwrap();
    let elems: Vec<Option<i64>> = value
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_int)
        .collect();
    assert_eq!(
        elems,
        vec![Some(1), Some(99), Some(13), Some(77), Some(99), Some(1)]
    );
}

#[test]
fn nonlocal_exits_safe_navigation_and_short_circuit_clean_address_stacks() {
    let source = r#"
def early(arr: array<array<int>>) -> int
  arr[0][0] = begin
    return 7
  end
  0
end

a = [[1, 2]]
r1 = early(a)
r2 = 0
for _ in [1, 2]
  a[0][1] = begin
    r2 += 1
    break
  end
end
nested = [1, 2]
nested.delete_if { |x| break }
b: array<array<int>?> = [nil]
b[0]&.push(1)
flags = { a: true, b: false }
flags["a"] ||= false
flags["a"] &&= false
flags["b"] ||= true
[r1, r2, a.fetch(0).fetch(0), a.fetch(0).fetch(1), flags["a"] ? 1 : 0, flags["b"] ? 1 : 0]
"#;
    let (result, lengths) = run_main(source, CallOptions::default()).unwrap();
    assert_eq!(lengths, (0, 0, 0));
    let value = result.unwrap();
    let elems: Vec<Option<i64>> = value
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_int)
        .collect();
    assert_eq!(
        elems,
        vec![Some(7), Some(1), Some(1), Some(2), Some(0), Some(1)]
    );
}

#[test]
fn refresh_invalidating_outer_address_and_multi_selector_instances_clean_stacks() {
    let source = r#"
class Grid
  property cells: hash<string, int>
  def initialize
    @cells = { "1,2": 10 }
  end
  def [](r: int, c: int) -> int
    val = @cells[r.to_s + "," + c.to_s]
    val != nil ? val : 0
  end
  def []=(r: int, c: int, v: int)
    @cells[r.to_s + "," + c.to_s] = v
  end
end

a = [[[1]]]
a[0][begin
  a = [[[99]]]
  0
end][0] = 5
g = Grid.new
g[1, 2] += begin
  g[3, 4] = 8
  g[3, 4]
end
[a.fetch(0).fetch(0).fetch(0), g[1, 2], g[3, 4]]
"#;
    let (result, lengths) = run_main(source, CallOptions::default()).unwrap();
    assert_eq!(lengths, (0, 0, 0));
    let value = result.unwrap();
    let elems: Vec<Option<i64>> = value
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_int)
        .collect();
    assert_eq!(elems, vec![Some(99), Some(18), Some(8)]);
}

#[test]
fn rescued_missing_intermediate_write_empties_address_stacks() {
    let source = r#"
m: hash<string, array<int>> = {}
begin
  m["missing"][0] = 1
  0
rescue
  1
end
"#;
    let (result, lengths) = run_main(source, CallOptions::default()).unwrap();
    assert_eq!(lengths, (0, 0, 0));
    assert_eq!(result.unwrap().as_int(), Some(1));
}

#[test]
fn failed_assign_on_invalid_selector_count_empties_shared_stacks() {
    let mut ctx = CallContext::new(CallOptions::default());
    let mut addresses = address::Addresses::empty();
    let mut locals = vec![Some(ctx.array(&[Value::int(1)]).unwrap())];
    let mut globals = Vec::new();
    let mut namespaces = Vec::new();

    // 0 selectors on an array fails and leaves all stacks empty.
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    let err = addresses
        .assign_top(
            &mut ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::None,
                locals: &mut locals,
                globals: &mut globals,
                bindings: &mut [],
                namespaces: &mut namespaces,
            },
            Value::int(9),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    assert_eq!(addresses.stack_lengths(), (0, 0, 0));

    // 2 selectors on an array fails and restores outer pending address cleanly.
    let outer = ctx.array(&[Value::int(10)]).unwrap();
    locals.push(Some(outer.clone()));
    addresses
        .push(&mut ctx, Address::new(Some(1), outer))
        .unwrap();
    addresses
        .push_selector_top(&mut ctx, Value::int(0))
        .unwrap();

    let inner = ctx.array(&[Value::int(20)]).unwrap();
    addresses.push(&mut ctx, Address::new(None, inner)).unwrap();
    addresses
        .push_selector_top(&mut ctx, Value::int(0))
        .unwrap();
    addresses
        .push_selector_top(&mut ctx, Value::int(1))
        .unwrap();
    assert_eq!(addresses.stack_lengths(), (2, 0, 3));

    let err = addresses
        .assign_top(
            &mut ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::None,
                locals: &mut locals,
                globals: &mut globals,
                bindings: &mut [],
                namespaces: &mut namespaces,
            },
            Value::int(9),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    // Outer address and its 1 selector remain intact.
    assert_eq!(addresses.stack_lengths(), (1, 0, 1));

    let assigned = addresses
        .assign_top(
            &mut ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::None,
                locals: &mut locals,
                globals: &mut globals,
                bindings: &mut [],
                namespaces: &mut namespaces,
            },
            Value::int(42),
        )
        .unwrap();
    assert_eq!(assigned.as_int(), Some(42));
    assert_eq!(addresses.stack_lengths(), (0, 0, 0));
}

#[test]
fn memory_quota_exhaustion_during_indexed_write_leaves_stacks_consistent() {
    let source = r#"
acc = { count: 0, total: 0 }
i = 0
while i < 100
  acc["count"] += 1
  acc["total"] += i
  i += 1
end
acc["total"]
"#;
    let mut saw_memory_error = false;
    let mut saw_success = false;
    for limit in (512..=4096).step_by(64) {
        let options = CallOptions {
            limits: Limits {
                memory_bytes: Some(limit),
                ..Limits::default()
            },
            ..CallOptions::default()
        };
        let (result, lengths) = run_main(source, options).unwrap();
        match result {
            Ok(value) => {
                assert_eq!(lengths, (0, 0, 0));
                assert_eq!(value.as_int(), Some(4950));
                saw_success = true;
            }
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::Memory);
                saw_memory_error = true;
            }
        }
    }
    assert!(saw_memory_error);
    assert!(saw_success);
}

fn array_ref_count(value: &Value) -> usize {
    match &value.0 {
        Kind::Array(array) => std::sync::Arc::strong_count(array),
        other => panic!("expected array value, got {other:?}"),
    }
}

fn array_ints(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .expect("array value")
        .iter()
        .map(|item| item.as_int().expect("int element"))
        .collect()
}

#[test]
fn recover_guards_all_six_roots_on_error_and_allows_unobserved_locals() {
    let source = r#"
class Holder
  @@class_field: array<array<int>> = [[1, 2]]
  @item: array<array<int>>

  def initialize
    @item = [[3, 4]]
  end
end

Holder.new
"#;
    let script = Engine::new().compile(source).unwrap();
    let mut execution =
        Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
    let instance_val = execution
        .run
        .as_mut()
        .unwrap()
        .run(&mut execution.context)
        .unwrap();
    let Kind::Instance(instance) = instance_val.0 else {
        panic!("expected instance");
    };
    let ctx = &mut execution.context;
    let run = execution.run.as_mut().unwrap();
    let namespaces = &mut run.storage.namespaces.data;
    let (ns_idx, field_idx) = namespaces
        .iter()
        .enumerate()
        .find_map(|(ns_i, state)| (!state.fields.buffer.data.is_empty()).then_some((ns_i, 0)))
        .expect("namespace field");

    let make_nested = |ctx: &mut CallContext, base: i64| {
        let items: Vec<Value> = (0..16).map(|offset| Value::int(base + offset)).collect();
        let inner = ctx.array(&items).unwrap();
        ctx.array(&[inner]).unwrap()
    };

    let mut locals = vec![
        Some(make_nested(ctx, 100)), // slot 0: guarded under locals_before = 1
        Some(make_nested(ctx, 200)), // slot 1: unobserved under locals_before = 1
    ];
    let mut globals = vec![Some(make_nested(ctx, 300))];
    let mut bindings = vec![(Value::nil(), make_nested(ctx, 400))];
    let field_val = make_nested(ctx, 500);
    namespaces[ns_idx].fields.buffer.data[field_idx].1 = field_val;
    let obj_val = make_nested(ctx, 600);
    crate::objects::set_slot(ctx, &instance, 0, obj_val).unwrap();

    let make_addr = |name: &str,
                     ctx: &mut CallContext,
                     locals: &[Option<Value>],
                     globals: &[Option<Value>],
                     bindings: &[(Value, Value)],
                     namespaces: &[crate::namespace::State]|
     -> Address {
        match name {
            "local0" => Address::new(Some(0), locals[0].clone().unwrap()),
            "global0" => Address::global(0, globals[0].clone().unwrap()),
            "binding0" => Address::binding(0, bindings[0].1.clone()),
            "field" => Address::field(
                ns_idx,
                field_idx,
                namespaces[ns_idx].fields.buffer.data[field_idx].1.clone(),
            ),
            "object" => Address::object(
                instance.clone(),
                0,
                crate::objects::get_slot(ctx, &instance, 0).unwrap(),
            ),
            "environment" => Address::object(
                instance.clone(),
                0,
                crate::objects::get_slot(ctx, &instance, 0).unwrap(),
            )
            .in_environment()
            .unwrap(),
            other => panic!("unexpected root {other}"),
        }
    };

    let guarded = address::Recover::Active { locals_before: 1 };
    let mut addresses = address::Addresses::empty();
    let cases: [(&str, Vec<i64>); 6] = [
        ("local0", (100..116).collect()),
        ("global0", (300..316).collect()),
        ("binding0", (400..416).collect()),
        ("field", (500..516).collect()),
        ("object", (600..616).collect()),
        ("environment", (600..616).collect()),
    ];

    for (name, expected) in &cases {
        // 1. Direct apply_top keeps the root ref alive and intact on Err.
        let addr = make_addr(name, ctx, &locals, &globals, &bindings, namespaces);
        addresses.push(ctx, addr).unwrap();
        let err = addresses
            .apply_top(
                ctx,
                address::Bindings {
                    guard: None,
                    recover: guarded,
                    locals: &mut locals,
                    globals: &mut globals,
                    bindings: &mut bindings,
                    namespaces,
                },
                |_ctx, val| {
                    assert_eq!(
                        array_ref_count(&val),
                        2,
                        "{name} should retain root ref under Recover::Active"
                    );
                    Err(Error::new(ErrorKind::Argument, "simulated failure"))
                },
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        // 2. Nested apply_top skips hop.detach on large children and keeps root + leaf intact on Err.
        let addr = make_addr(name, ctx, &locals, &globals, &bindings, namespaces);
        addresses.push(ctx, addr).unwrap();
        addresses.index_top(ctx, &[Value::int(0)]).unwrap();
        let err = addresses
            .apply_top(
                ctx,
                address::Bindings {
                    guard: None,
                    recover: guarded,
                    locals: &mut locals,
                    globals: &mut globals,
                    bindings: &mut bindings,
                    namespaces,
                },
                |_ctx, leaf| {
                    assert_eq!(
                        array_ref_count(&leaf),
                        2,
                        "{name} should skip hop.detach under Recover::Active"
                    );
                    assert_eq!(array_ints(&leaf), *expected);
                    Err(Error::new(ErrorKind::Argument, "nested failure"))
                },
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        // 3. Failing nested assign_top also leaves the root container intact.
        let addr = make_addr(name, ctx, &locals, &globals, &bindings, namespaces);
        addresses.push(ctx, addr).unwrap();
        addresses.index_top(ctx, &[Value::int(0)]).unwrap();
        addresses.push_selector_top(ctx, Value::int(99)).unwrap();
        let err = addresses
            .assign_top(
                ctx,
                address::Bindings {
                    guard: None,
                    recover: guarded,
                    locals: &mut locals,
                    globals: &mut globals,
                    bindings: &mut bindings,
                    namespaces,
                },
                Value::int(999),
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        let root_after = match *name {
            "local0" => locals[0].as_ref().unwrap().clone(),
            "global0" => globals[0].as_ref().unwrap().clone(),
            "binding0" => bindings[0].1.clone(),
            "field" => namespaces[ns_idx].fields.buffer.data[field_idx].1.clone(),
            "object" | "environment" => crate::objects::get_slot(ctx, &instance, 0).unwrap(),
            other => panic!("unexpected root {other}"),
        };
        assert_eq!(
            array_ints(&root_after.as_array().unwrap()[0]),
            *expected,
            "{name} value must remain intact after failed updates"
        );
    }

    // Local(1) >= locals_before is unobserved on unwind: ownership moves even under Recover::Active.
    addresses
        .push(ctx, Address::new(Some(1), locals[1].clone().unwrap()))
        .unwrap();
    addresses
        .apply_top(
            ctx,
            address::Bindings {
                guard: None,
                recover: guarded,
                locals: &mut locals,
                globals: &mut globals,
                bindings: &mut bindings,
                namespaces,
            },
            |_ctx, val| {
                assert_eq!(
                    array_ref_count(&val),
                    1,
                    "Local(1) >= locals_before must move ownership under Recover::Active"
                );
                Ok((val.clone(), val))
            },
        )
        .unwrap();

    // With Recover::None, every non-local root also moves ownership for in-place updates.
    for (name, _) in &cases {
        let addr = make_addr(name, ctx, &locals, &globals, &bindings, namespaces);
        addresses.push(ctx, addr).unwrap();
        addresses
            .apply_top(
                ctx,
                address::Bindings {
                    guard: None,
                    recover: address::Recover::None,
                    locals: &mut locals,
                    globals: &mut globals,
                    bindings: &mut bindings,
                    namespaces,
                },
                |_ctx, val| {
                    assert_eq!(
                        array_ref_count(&val),
                        1,
                        "{name} should move ownership under Recover::None"
                    );
                    Ok((val.clone(), val))
                },
            )
            .unwrap();
    }
}

#[test]
fn add_top_reuses_unique_buffers_updates_depth_and_preserves_on_failure() {
    let script = Engine::new().compile("nil").unwrap();
    let mut execution =
        Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
    let ctx = &mut execution.context;
    let storage = &mut execution.run.as_mut().unwrap().storage;

    let mut sbuf = Buffer::with_capacity(ctx, 128).unwrap();
    sbuf.extend(ctx, &[b'a'; 72]).unwrap();
    let leaf = Value::from_bytes(ctx, sbuf).unwrap();
    let leaf_ptr = leaf.as_bytes().unwrap().as_ptr();
    let mut inner_hash = crate::hash::Hash::empty();
    let buf_key = ctx.bytes(b"buf").unwrap();
    inner_hash.insert(ctx, buf_key.clone(), leaf).unwrap();
    let inner = Value::from_hash(ctx, inner_hash).unwrap();
    let arr = ctx.array(&[inner]).unwrap();
    let slot = storage.locals.data.len();
    storage.locals.push(ctx, Some(arr.clone())).unwrap();
    drop(arr);

    let mut globals = [];
    let mut bindings = [];
    let mut namespaces = [];
    let mut addresses = address::Addresses::empty();
    let addr = Address::new(Some(slot), storage.locals.data[slot].clone().unwrap());
    addresses.push(ctx, addr).unwrap();
    addresses.index_top(ctx, &[Value::int(0)]).unwrap();
    addresses.push_selector_top(ctx, buf_key).unwrap();
    let left = addresses.read_target_top(ctx).unwrap();
    let bang = ctx.bytes(b"!").unwrap();
    let updated = addresses
        .add_top(
            ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::None,
                locals: &mut storage.locals.data,
                globals: &mut globals,
                bindings: &mut bindings,
                namespaces: &mut namespaces,
            },
            left,
            bang,
        )
        .unwrap();
    assert_eq!(updated.as_bytes().unwrap().len(), 73);
    assert_eq!(updated.as_bytes().unwrap().as_ptr(), leaf_ptr);

    // Array depth growth inside a uniquely owned array updates depth and
    // refuses MAX_VALUE_DEPTH overflow before mutating the slot.
    let deep_slot = storage.locals.data.len();
    let elem = ctx.array(&[Value::int(1)]).unwrap();
    let outer = ctx.array(&[elem]).unwrap();
    storage.locals.push(ctx, Some(outer)).unwrap();
    let deep_addr = Address::new(
        Some(deep_slot),
        storage.locals.data[deep_slot].clone().unwrap(),
    );
    addresses.push(ctx, deep_addr).unwrap();
    addresses.push_selector_top(ctx, Value::int(0)).unwrap();
    let left_elem = addresses.read_target_top(ctx).unwrap();
    let nested_inner = ctx.array(&[Value::int(2)]).unwrap();
    let nested_rhs = ctx.array(&[nested_inner]).unwrap();
    let grown = addresses
        .add_top(
            ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::None,
                locals: &mut storage.locals.data,
                globals: &mut globals,
                bindings: &mut bindings,
                namespaces: &mut namespaces,
            },
            left_elem,
            nested_rhs,
        )
        .unwrap();
    assert_eq!(grown.depth(), 2);
    assert_eq!(storage.locals.data[deep_slot].as_ref().unwrap().depth(), 3);

    let mut at_limit = Value::int(1);
    for _ in 0..crate::budget::MAX_VALUE_DEPTH - 1 {
        at_limit = ctx.array(&[at_limit]).unwrap();
    }
    let at_limit_rhs = ctx.array(&[at_limit]).unwrap();
    let over_addr = Address::new(
        Some(deep_slot),
        storage.locals.data[deep_slot].clone().unwrap(),
    );
    addresses.push(ctx, over_addr).unwrap();
    addresses.push_selector_top(ctx, Value::int(0)).unwrap();
    let left_elem = addresses.read_target_top(ctx).unwrap();
    let err = addresses
        .add_top(
            ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::Active {
                    locals_before: deep_slot + 1,
                },
                locals: &mut storage.locals.data,
                globals: &mut globals,
                bindings: &mut bindings,
                namespaces: &mut namespaces,
            },
            left_elem,
            at_limit_rhs,
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Recursion);
    assert_eq!(
        storage.locals.data[deep_slot]
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Step exhaustion mid-append under Recover::Active leaves root intact.
    let err_slot = storage.locals.data.len();
    let chunk_s = ctx.bytes(&[b'b'; 80]).unwrap();
    let mut rec_hash = crate::hash::Hash::empty();
    let s_key = ctx.bytes(b"s").unwrap();
    rec_hash.insert(ctx, s_key.clone(), chunk_s).unwrap();
    let rec = Value::from_hash(ctx, rec_hash).unwrap();
    storage.locals.push(ctx, Some(rec)).unwrap();
    let big_rhs = ctx.bytes(&[b'z'; 2 * crate::budget::CHUNK]).unwrap();
    addresses
        .push(
            ctx,
            Address::new(
                Some(err_slot),
                storage.locals.data[err_slot].clone().unwrap(),
            ),
        )
        .unwrap();
    addresses.push_selector_top(ctx, s_key).unwrap();
    let left_s = addresses.read_target_top(ctx).unwrap();
    ctx.options.limits.steps = Some(ctx.stats().steps + 6);
    let err = addresses
        .add_top(
            ctx,
            address::Bindings {
                guard: None,
                recover: address::Recover::Active {
                    locals_before: err_slot + 1,
                },
                locals: &mut storage.locals.data,
                globals: &mut globals,
                bindings: &mut bindings,
                namespaces: &mut namespaces,
            },
            left_s,
            big_rhs,
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Steps);
    let preserved = &storage.locals.data[err_slot].as_ref().unwrap();
    assert_eq!(
        preserved.as_hash().unwrap()[0].1.as_bytes().unwrap(),
        &[b'b'; 80]
    );
}
