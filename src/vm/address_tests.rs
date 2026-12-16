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
                        array_ref_count(val),
                        1,
                        "{name} refcount under Recover::Active"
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
                        array_ref_count(leaf),
                        1,
                        "{name} nested refcount under Recover::Active"
                    );
                    assert_eq!(array_ints(leaf), *expected);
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
                    array_ref_count(val),
                    1,
                    "Local(1) >= locals_before must move ownership under Recover::Active"
                );
                Ok(val.clone())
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
                        array_ref_count(val),
                        1,
                        "{name} should move ownership under Recover::None"
                    );
                    Ok(val.clone())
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

fn local_bindings<'a>(
    recover: address::Recover,
    locals: &'a mut [Option<Value>],
    globals: &'a mut [Option<Value>],
    bindings: &'a mut [(Value, Value)],
    namespaces: &'a mut [crate::namespace::State],
) -> address::Bindings<'a> {
    address::Bindings {
        guard: None,
        recover,
        locals,
        globals,
        bindings,
        namespaces,
    }
}

#[test]
fn local_hop_detach_restores_parent_chain_on_detach_error() {
    let mut ctx = CallContext::new(CallOptions::default());
    let leaf = ctx
        .array(&(0..16).map(Value::int).collect::<Vec<_>>())
        .unwrap();
    let mid = ctx.array(std::slice::from_ref(&leaf)).unwrap();
    let root = ctx.array(&[mid]).unwrap();
    let mut locals = vec![Some(root)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 1 };

    // Allow hop 0 to detach (1 detach + 1 precharge = 2 steps), then fail hop 1 on step limit.
    let used = ctx.stats().steps;
    ctx.options.limits.steps = Some(used + 2);
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    // `index_top` charged steps; update limit to fail right after hop 0 detaches.
    let before_apply = ctx.stats().steps;
    ctx.options.limits.steps = Some(before_apply + 2);

    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |_ctx, _leaf| {
                Err(Error::new(
                    ErrorKind::Runtime,
                    "action must not run after hop detach failure",
                ))
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Steps);
    let restored_root = locals[0].as_ref().unwrap().as_array().unwrap();
    let restored_mid = restored_root[0].as_array().unwrap();
    assert_eq!(array_ints(&restored_mid[0]), (0..16).collect::<Vec<_>>());
}

#[test]
fn local_hop_detach_restores_when_inner_hop_is_shared_and_fails() {
    let mut ctx = CallContext::new(CallOptions::default());
    let leaf = ctx
        .array(&(0..16).map(Value::int).collect::<Vec<_>>())
        .unwrap();
    let shared_mid = ctx.array(&[leaf]).unwrap();
    let shared_alias = shared_mid.clone();
    let root = ctx.array(&[shared_mid]).unwrap();
    let mut locals = vec![Some(root)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 1 };

    // Hop 0 detaches; hop 1 is shared (`strong_count == 2`) so it does not detach.
    // Failing in `hop[1]`'s write-back must reattach `hop[1]` back into `hop[0]` and `locals[0]`.
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    let before_apply = ctx.stats().steps;
    // Hop 0 detach (1) + precharge (1) = 2 steps; action = 0 steps; hop 1 write-back charge = 1 step -> fail at +2.
    ctx.options.limits.steps = Some(before_apply + 2);
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |_ctx, leaf| {
                assert_eq!(array_ref_count(leaf), 2);
                Ok(leaf.clone())
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Steps);
    let restored_root = locals[0].as_ref().unwrap().as_array().unwrap();
    let restored_mid = restored_root[0].as_array().unwrap();
    assert_eq!(array_ints(&restored_mid[0]), (0..16).collect::<Vec<_>>());
    drop(shared_alias);
}

#[test]
fn local_hop_detach_restores_on_depth_drop_rescan_error() {
    let mut ctx = CallContext::new(CallOptions::default());
    let mut deep_items: Vec<Value> = vec![ctx.array(&[Value::int(99)]).unwrap()];
    deep_items.extend((1..16).map(Value::int));
    let deep_child = ctx.array(&deep_items).unwrap();
    let mut root_items = vec![deep_child];
    root_items.extend((1..16).map(Value::int));
    let root = ctx.array(&root_items).unwrap();
    let mut locals = vec![Some(root)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 1 };

    // Measure full steps of a detached shift that drops `deep_child`'s depth from 2 to 1
    // (triggering `rescan_depth_without` across `root`'s 16 slots).
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    let before = ctx.stats().steps;
    addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                leaf.keep_array_range(ctx, 1, 16)?;
                Ok(leaf.clone())
            },
        )
        .unwrap();
    let total_steps = ctx.stats().steps - before;

    // Now replay from scratch for every step budget `1..total_steps`: `locals[0][0]`
    // must always remain intact with all 16 original elements (including `[99]`).
    for budget in 1..total_steps {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut deep_items: Vec<Value> = vec![ctx.array(&[Value::int(99)]).unwrap()];
        deep_items.extend((1..16).map(Value::int));
        let deep_child = ctx.array(&deep_items).unwrap();
        let mut root_items = vec![deep_child];
        root_items.extend((1..16).map(Value::int));
        let root = ctx.array(&root_items).unwrap();
        let mut locals = vec![Some(root)];
        let mut globals = Vec::new();
        let mut bindings = Vec::new();
        let mut namespaces = Vec::new();
        let mut addresses = address::Addresses::empty();
        addresses
            .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
            .unwrap();
        addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
        ctx.options.limits.steps = Some(ctx.stats().steps + budget);
        let err = addresses
            .apply_top(
                &mut ctx,
                local_bindings(
                    guarded,
                    &mut locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, leaf| {
                    leaf.keep_array_range(ctx, 1, 16)?;
                    Ok(leaf.clone())
                },
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Steps, "budget={budget}");
        let restored_root = locals[0].as_ref().unwrap().as_array().unwrap();
        assert_eq!(restored_root.len(), 16);
        let restored_child = restored_root[0].as_array().unwrap();
        assert_eq!(restored_child.len(), 16, "budget={budget}");
        assert_eq!(
            restored_child[0].as_array().unwrap()[0].as_int(),
            Some(99),
            "budget={budget}"
        );
    }
}

#[test]
fn local_hop_detach_rejects_excess_depth_before_mutating_leaf() {
    let mut ctx = CallContext::new(CallOptions::default());
    let mut deep = Value::int(1);
    for _ in 0..(crate::budget::MAX_VALUE_DEPTH - 1) {
        deep = Value::array(vec![deep]);
    }
    let deep = ctx.import(&deep).unwrap();
    let leaf = ctx
        .array(&(0..16).map(Value::int).collect::<Vec<_>>())
        .unwrap();
    let root = ctx.array(&[leaf]).unwrap();
    let mut locals = vec![Some(root)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 1 };

    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                assert_eq!(array_ref_count(leaf), 1);
                leaf.extend_array(ctx, std::slice::from_ref(&deep))?;
                Ok(leaf.clone())
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Recursion);
    let restored = locals[0].as_ref().unwrap().as_array().unwrap();
    assert_eq!(array_ints(&restored[0]), (0..16).collect::<Vec<_>>());
}

#[test]
fn local_pending_and_forward_errors_restore_binding() {
    let mut ctx = CallContext::new(CallOptions::default());
    let arr0 = ctx
        .array(&(0..16).map(Value::int).collect::<Vec<_>>())
        .unwrap();
    let arr1 = ctx.array(&[Value::int(1)]).unwrap();
    let mut locals = vec![Some(arr0), Some(arr1), None];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 3 };

    // 1. `!forward && !pending.is_empty()` failing on pending step charge restores `locals[0]`.
    addresses
        .push(&mut ctx, Address::new(Some(1), locals[1].clone().unwrap()))
        .unwrap();
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    ctx.options.limits.steps = Some(ctx.stats().steps);
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |_ctx, val| Ok(val.clone()),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Steps);
    assert_eq!(
        array_ints(locals[0].as_ref().unwrap()),
        (0..16).collect::<Vec<_>>()
    );
    addresses.discard().unwrap();

    // 2. `forward && !pending.is_empty()` failing in `refresh_slice` restores `locals[0]`.
    let mut ctx = CallContext::new(CallOptions::default());
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    ctx.options.limits.steps = Some(ctx.stats().steps + 1);
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, val| {
                val.extend_array(ctx, &[Value::int(99)])?;
                Ok(val.clone())
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Steps);
    assert_eq!(
        array_ints(locals[0].as_ref().unwrap()),
        (0..16).collect::<Vec<_>>()
    );
    addresses.discard().unwrap();

    // 3. Unbound local (`None`) stays `None` on Err under `Recover::Active`.
    let mut ctx = CallContext::new(CallOptions::default());
    addresses
        .push(&mut ctx, Address::new(Some(2), Value::nil()))
        .unwrap();
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |_ctx, _val| Err(Error::new(ErrorKind::Argument, "boom")),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    assert!(locals[2].is_none());
}

#[test]
fn local_hop_detach_restores_on_hash_depth_drop_rescan_error() {
    let mut ctx = CallContext::new(CallOptions::default());
    let deep_elem = ctx.array(&[Value::int(99)]).unwrap();
    let mut child_pairs: Vec<(Value, Value)> = Vec::new();
    for i in 0..20 {
        let k = ctx.bytes(format!("c{i}").as_bytes()).unwrap();
        let v = if i == 0 {
            deep_elem.clone()
        } else {
            Value::int(i)
        };
        child_pairs.push((k, v));
    }
    let child_hash = Value::hash(
        child_pairs
            .iter()
            .map(|(k, v)| (k.as_bytes().unwrap().to_vec(), v.clone()))
            .collect(),
    );
    let child_hash = ctx.import(&child_hash).unwrap();
    let mut root_pairs: Vec<(Vec<u8>, Value)> = vec![(b"target".to_vec(), child_hash)];
    for i in 1..20 {
        root_pairs.push((format!("r{i}").into_bytes(), Value::int(i)));
    }
    let root = ctx.import(&Value::hash(root_pairs)).unwrap();

    // Measure full steps of a detached Hash::remove_preserving that drops child depth 2 -> 1
    // (triggering `Hash::rescan_depth_without` across `root`'s 20 entries).
    let guarded = address::Recover::Active { locals_before: 1 };
    let total_steps = {
        let mut ctx = CallContext::new(CallOptions::default());
        let mut locals = vec![Some(ctx.import(&root).unwrap())];
        let mut globals = Vec::new();
        let mut bindings = Vec::new();
        let mut namespaces = Vec::new();
        let mut addresses = address::Addresses::empty();
        let target_key = ctx.bytes(b"target").unwrap();
        let c0_key = ctx.bytes(b"c0").unwrap();
        addresses
            .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
            .unwrap();
        addresses.index_top(&mut ctx, &[target_key]).unwrap();
        let before = ctx.stats().steps;
        addresses
            .apply_top(
                &mut ctx,
                local_bindings(
                    guarded,
                    &mut locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, leaf| {
                    leaf.delete_hash(ctx, &c0_key)?;
                    Ok(leaf.clone())
                },
            )
            .unwrap();
        ctx.stats().steps - before
    };

    for budget in 1..total_steps {
        let mut ctx = CallContext::new(CallOptions::default());
        let root = ctx.import(&root).unwrap();
        let target_key = ctx.bytes(b"target").unwrap();
        let c0_key = ctx.bytes(b"c0").unwrap();
        let mut locals = vec![Some(root)];
        let mut globals = Vec::new();
        let mut bindings = Vec::new();
        let mut namespaces = Vec::new();
        let mut addresses = address::Addresses::empty();
        addresses
            .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
            .unwrap();
        addresses.index_top(&mut ctx, &[target_key]).unwrap();
        ctx.options.limits.steps = Some(ctx.stats().steps + budget);
        let err = addresses
            .apply_top(
                &mut ctx,
                local_bindings(
                    guarded,
                    &mut locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, leaf| {
                    leaf.delete_hash(ctx, &c0_key)?;
                    Ok(leaf.clone())
                },
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Steps, "budget={budget}");
        let restored_root = locals[0].as_ref().unwrap().as_hash().unwrap();
        let restored_child = restored_root[0].1.as_hash().unwrap();
        assert_eq!(restored_child.len(), 20, "budget={budget}");
        assert_eq!(
            restored_child[0].1.as_array().unwrap()[0].as_int(),
            Some(99),
            "budget={budget}"
        );
    }
}

#[test]
fn local_quota_unwind_preserves_flat_and_nested_containers() {
    // Run same-frame guarded mutations under every step budget `1..full_steps` and
    // verify `storage.locals[0]` is always intact or completely updated, never `None`,
    // `nil`, or partially mutated.
    let cases: [(&str, serde_json::Value, serde_json::Value); 7] = [
        (
            "a = (0...32).to_a\nbegin\n  a.shift(4)\nrescue\n  nil\nend\na\n",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            "a = (0...32).to_a\nbegin\n  a.delete_if { |v| v % 2 == 0 }\nrescue\n  nil\nend\na\n",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((1..32).step_by(2).collect::<Vec<_>>()),
        ),
        (
            "h = (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] }\nbegin\n  h.delete(\"k0\")\nrescue\n  nil\nend\nh.keys\n",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            "h = (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] }\nbegin\n  h.delete_if { |_, v| v % 2 == 0 }\nrescue\n  nil\nend\nh.keys\n",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!(
                (1..32)
                    .step_by(2)
                    .map(|i| format!("k{i}"))
                    .collect::<Vec<_>>()
            ),
        ),
        (
            "nested = { a: (0...32).to_a }\nbegin\n  nested[\"a\"].shift(4)\nrescue\n  nil\nend\nnested.fetch(\"a\")\n",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            "nested = { inner: (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] } }\nbegin\n  nested[\"inner\"].delete(\"k0\")\nrescue\n  nil\nend\nnested.fetch(\"inner\").keys\n",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            "nested = { a: (0...32).to_a }\nbegin\n  nested[\"a\"] << 99\nrescue\n  nil\nend\nnested.fetch(\"a\")\n",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((0..32).chain(std::iter::once(99)).collect::<Vec<_>>()),
        ),
    ];

    for (source, initial_json, final_json) in &cases {
        let script = Engine::new().compile(source).unwrap();
        let mut full_exec =
            Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let full_val = full_exec
            .run
            .as_mut()
            .unwrap()
            .run(&mut full_exec.context)
            .unwrap();
        let full_steps = full_exec.context.stats().steps;
        let full_peak = full_exec.context.stats().peak_memory_bytes;
        let full_encoded = crate::stringify_json(&full_val, CallOptions::default()).unwrap();
        let parsed_full: serde_json::Value =
            serde_json::from_slice(full_encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(parsed_full, *final_json, "{source}");

        let check_slot0 = |limit_label: &str, exec: &Execution, initialized: &mut bool| {
            let run = exec.run.as_ref().unwrap();
            if let Some(slot0) = run.storage.locals.data.first() {
                let Some(value) = slot0.as_ref() else {
                    assert!(
                        !*initialized,
                        "{limit_label} cleared initialized locals[0] to None for {source}"
                    );
                    return;
                };
                if matches!(value.0, Kind::Nil) {
                    assert!(
                        !*initialized,
                        "{limit_label} reverted initialized locals[0] to nil for {source}"
                    );
                    return;
                }
                *initialized = true;
                if source.contains("h = ") {
                    let keys: Vec<String> = value
                        .as_hash()
                        .unwrap()
                        .iter()
                        .map(|(k, _)| String::from_utf8(k.as_bytes().unwrap().to_vec()).unwrap())
                        .collect();
                    let keys_json = serde_json::json!(keys);
                    assert!(
                        keys_json == *initial_json || keys_json == *final_json,
                        "{limit_label} keys={keys_json} for {source}"
                    );
                } else if source.contains("nested = { a:") {
                    let encoded = crate::stringify_json(value, CallOptions::default()).unwrap();
                    let parsed: serde_json::Value =
                        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
                    let arr = parsed.as_object().unwrap().get("a").unwrap();
                    assert!(
                        *arr == *initial_json || *arr == *final_json,
                        "{limit_label} saw {arr} for {source}"
                    );
                } else if source.contains("nested = { inner:") {
                    let root_hash = value.as_hash().unwrap();
                    let inner_hash = root_hash[0].1.as_hash().unwrap();
                    let keys: Vec<String> = inner_hash
                        .iter()
                        .map(|(k, _)| String::from_utf8(k.as_bytes().unwrap().to_vec()).unwrap())
                        .collect();
                    let keys_json = serde_json::json!(keys);
                    assert!(
                        keys_json == *initial_json || keys_json == *final_json,
                        "{limit_label} keys={keys_json} for {source}"
                    );
                } else {
                    let encoded = crate::stringify_json(value, CallOptions::default()).unwrap();
                    let parsed: serde_json::Value =
                        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
                    assert!(
                        parsed == *initial_json || parsed == *final_json,
                        "{limit_label} saw {parsed} for {source}"
                    );
                }
            }
        };

        let mut initialized = false;
        for limit in 1..=full_steps {
            let options = CallOptions {
                limits: Limits {
                    steps: Some(limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            };
            let mut exec = Execution::new(&script, "__main__", &[], &[], options).unwrap();
            if let Err(err) = exec.run.as_mut().unwrap().run(&mut exec.context) {
                assert_eq!(err.kind, ErrorKind::Steps, "steps={limit}: {err}");
            }
            check_slot0(&format!("steps={limit}"), &exec, &mut initialized);
        }
        assert!(initialized, "expected local initialization for {source}");

        let mut mem_initialized = false;
        for mem_limit in (512..=full_peak + 1024).step_by(32) {
            let options = CallOptions {
                limits: Limits {
                    memory_bytes: Some(mem_limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            };
            let mut exec = Execution::new(&script, "__main__", &[], &[], options).unwrap();
            if let Err(err) = exec.run.as_mut().unwrap().run(&mut exec.context) {
                assert_eq!(err.kind, ErrorKind::Memory, "memory={mem_limit}: {err}");
            }
            check_slot0(&format!("memory={mem_limit}"), &exec, &mut mem_initialized);
        }
        assert!(
            mem_initialized,
            "expected memory sweep initialization for {source}"
        );
    }
}

#[test]
fn local_flat_depth_two_with_pending_address_does_not_underflow() {
    let mut ctx = CallContext::new(CallOptions::default());
    let inner = ctx.array(&[Value::int(1)]).unwrap();
    let nested = ctx.array(&[inner]).unwrap();
    let outer = ctx.array(&[Value::int(0)]).unwrap();
    let mut locals = vec![Some(nested), Some(outer)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 2 };

    // Pending outer address (`path_base == 0`) while mutating flat depth-2 local `locals[0]`.
    addresses
        .push(&mut ctx, Address::new(Some(1), locals[1].clone().unwrap()))
        .unwrap();
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                leaf.keep_array_range(ctx, 0, 0)?;
                Ok(leaf.clone())
            },
        )
        .unwrap();
    assert_eq!(array_ints(locals[0].as_ref().unwrap()), Vec::<i64>::new());

    // Error unwind under the same shape (depth >= 2, `path_len == 0`, `path_base == 0`,
    // non-empty `pending`) still restores the original depth-2 local without underflow.
    let inner2 = ctx.array(&[Value::int(7)]).unwrap();
    locals[0] = Some(ctx.array(&[inner2]).unwrap());
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                crate::mutate::call(
                    ctx,
                    crate::bytecode::Method::Insert,
                    "insert",
                    leaf,
                    &[Value::int(-99), Value::int(1)],
                )
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    let restored = locals[0].as_ref().unwrap().as_array().unwrap();
    assert_eq!(array_ints(&restored[0]), vec![7]);
}

#[test]
fn local_shared_intermediate_hop_write_back_keeps_parent_depth_limit() {
    let mut ctx = CallContext::new(CallOptions::default());
    // `leaf` has depth `MAX_VALUE_DEPTH - 2` (9998) and > 64 bytes; `mid` is shared at
    // depth `9999`, and `root` is unique at depth `MAX_VALUE_DEPTH` (10000).
    let mut large_leaf_seed = Value::int(1);
    for _ in 0..(crate::budget::MAX_VALUE_DEPTH - 3) {
        large_leaf_seed = Value::array(vec![large_leaf_seed]);
    }
    let deep_child = ctx.import(&large_leaf_seed).unwrap();
    assert_eq!(deep_child.depth(), crate::budget::MAX_VALUE_DEPTH - 3);
    let mut leaf_items = vec![deep_child];
    for i in 1..16 {
        leaf_items.push(Value::int(i));
    }
    let leaf = ctx.array(&leaf_items).unwrap();
    assert_eq!(leaf.depth(), crate::budget::MAX_VALUE_DEPTH - 2);
    let shared_mid = ctx.array(&[leaf]).unwrap();
    assert_eq!(shared_mid.depth(), crate::budget::MAX_VALUE_DEPTH - 1);
    let shared_mid_alias = shared_mid.clone();
    let root = ctx.array(&[shared_mid]).unwrap();
    assert_eq!(root.depth(), crate::budget::MAX_VALUE_DEPTH);

    let mut locals = vec![Some(root)];
    let mut globals = Vec::new();
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    let guarded = address::Recover::Active { locals_before: 1 };

    // Pushing a scalar preserves `leaf.depth()` (9998) and must succeed when writing
    // back into `shared_mid` (whose valid depth is 9999 < 10000).
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                leaf.extend_array(ctx, &[Value::int(99)])?;
                Ok(leaf.clone())
            },
        )
        .unwrap();
    let updated_root = locals[0].as_ref().unwrap().as_array().unwrap();
    assert_eq!(
        updated_root[0].as_array().unwrap()[0]
            .as_array()
            .unwrap()
            .len(),
        17
    );
    assert_eq!(
        shared_mid_alias.as_array().unwrap()[0]
            .as_array()
            .unwrap()
            .len(),
        16
    );

    // Exceeding the leaf cap (`9998`) via a deeper element still rejects cleanly.
    let mut too_deep_seed = Value::int(2);
    for _ in 0..(crate::budget::MAX_VALUE_DEPTH - 2) {
        too_deep_seed = Value::array(vec![too_deep_seed]);
    }
    let too_deep = ctx.import(&too_deep_seed).unwrap();
    addresses
        .push(&mut ctx, Address::new(Some(0), locals[0].clone().unwrap()))
        .unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |ctx, leaf| {
                leaf.extend_array(ctx, std::slice::from_ref(&too_deep))?;
                Ok(leaf.clone())
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Recursion);
    let intact_root = locals[0].as_ref().unwrap().as_array().unwrap();
    assert_eq!(
        intact_root[0].as_array().unwrap()[0]
            .as_array()
            .unwrap()
            .len(),
        17
    );
}

#[test]
fn local_shared_hash_leaf_preserves_original_on_parent_depth_drop_rescan_error() {
    for op in ["remove", "write", "remove_keys"] {
        let mut ctx = CallContext::new(CallOptions::default());
        let deep_elem = ctx.array(&[Value::int(99)]).unwrap();
        let mut child_pairs = Vec::new();
        for i in 0..20 {
            let v = if i == 0 {
                deep_elem.clone()
            } else {
                Value::int(i)
            };
            child_pairs.push((format!("c{i}").into_bytes(), v));
        }
        let child_hash = ctx.import(&Value::hash(child_pairs)).unwrap();
        let mut root_elems = vec![child_hash.clone()];
        for i in 1..20 {
            root_elems.push(Value::int(i));
        }
        let root_template = ctx.import(&Value::array(root_elems)).unwrap();

        let guarded = address::Recover::Active { locals_before: 1 };
        let run_once = |ctx: &mut CallContext,
                        locals: &mut Vec<Option<Value>>,
                        _alias: &Value|
         -> Result<()> {
            let mut globals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let mut addresses = address::Addresses::empty();
            let c0_key = ctx.bytes(b"c0").unwrap();
            addresses
                .push(ctx, Address::new(Some(0), locals[0].clone().unwrap()))
                .unwrap();
            addresses.index_top(ctx, &[Value::int(0)]).unwrap();
            addresses.apply_top(
                ctx,
                local_bindings(
                    guarded,
                    locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, leaf| match op {
                    "remove" => leaf.delete_hash(ctx, &c0_key),
                    "write" => {
                        leaf.set_hash_index(ctx, c0_key.clone(), Value::int(0), None)?;
                        Ok(leaf.clone())
                    }
                    "remove_keys" => {
                        if let crate::value::Kind::Hash(hash) = &mut leaf.0 {
                            let mut indices = crate::budget::Buffer::with_capacity(ctx, 1)?;
                            indices.push(ctx, 0)?;
                            if let Some(old) =
                                crate::hash::Hash::remove_keys_preserving(ctx, hash, indices)?
                            {
                                ctx.depth_drop_backup = Some(Value(crate::value::Kind::Hash(old)));
                            }
                        }
                        Ok(leaf.clone())
                    }
                    _ => Err(Error::new(ErrorKind::Runtime, "unexpected op")),
                },
            )?;
            Ok(())
        };

        let total_steps = {
            let mut ctx = CallContext::new(CallOptions::default());
            let imported = ctx.import(&root_template).unwrap();
            let alias = imported.as_array().unwrap()[0].clone();
            let mut locals = vec![Some(imported)];
            let before = ctx.stats().steps;
            run_once(&mut ctx, &mut locals, &alias).unwrap();
            ctx.stats().steps - before
        };

        for budget in 1..total_steps {
            let mut ctx = CallContext::new(CallOptions::default());
            let imported = ctx.import(&root_template).unwrap();
            let alias = imported.as_array().unwrap()[0].clone();
            let mut locals = vec![Some(imported)];
            ctx.options.limits.steps = Some(ctx.stats().steps + budget);
            let err = run_once(&mut ctx, &mut locals, &alias).unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "op={op} budget={budget}");
            let restored_root = locals[0].as_ref().unwrap().as_array().unwrap();
            let restored_hash = restored_root[0].as_hash().unwrap();
            assert_eq!(restored_hash.len(), 20, "op={op} budget={budget}");
            assert_eq!(
                restored_hash[0].1.as_array().unwrap()[0].as_int(),
                Some(99),
                "op={op} budget={budget}"
            );
            assert_eq!(alias.as_hash().unwrap().len(), 20);
        }
    }
}

#[test]
fn nonlocal_hop_detach_and_pending_errors_restore_all_five_roots() {
    let setup_world = |ctx: &mut CallContext| {
        let globals: Vec<Option<Value>> = Vec::new();
        let bindings: Vec<(Value, Value)> = Vec::new();
        let class_def = crate::namespace::Namespace::untracked(crate::namespace::Definition::new(
            0,
            "Box".into(),
            Vec::new(),
            Vec::new(),
            Some((0, false)),
            Vec::new(),
            None,
        ));
        let namespaces = vec![crate::namespace::State {
            program: 0,
            namespace: class_def,
            initialized: true,
            backing: None,
            fields: crate::hash::Hash::empty(),
        }];
        let slotted_script = Engine::new()
            .compile("class SlottedBox\n  @items: array<any>\n  def initialize\n    @items = []\n  end\nend\nSlottedBox.new")
            .unwrap();
        let slotted_val = slotted_script.run(CallOptions::default()).unwrap().value;
        let slotted_imported = ctx.import(&slotted_val).unwrap();
        let Kind::Instance(slotted) = slotted_imported.0 else {
            panic!("expected slotted instance");
        };
        let named = crate::objects::environment(ctx).unwrap();
        (globals, bindings, namespaces, slotted, named)
    };

    let make_addr = |name: &str,
                     ctx: &mut CallContext,
                     globals: &[Option<Value>],
                     bindings: &[(Value, Value)],
                     namespaces: &[crate::namespace::State],
                     slotted: &Arc<crate::objects::Instance>,
                     named: &Arc<crate::objects::Instance>|
     -> Address {
        match name {
            "global" => Address::global(0, globals[0].clone().unwrap()),
            "binding" => Address::binding(0, bindings[0].1.clone()),
            "field" => Address::field(0, 0, namespaces[0].fields.buffer.data[0].1.clone()),
            "object_slots" => crate::objects::address_slot(ctx, slotted, 0).unwrap(),
            "object_named" => crate::objects::address(ctx, named, "items").unwrap(),
            "environment" => crate::objects::address(ctx, named, "items")
                .unwrap()
                .in_environment()
                .unwrap(),
            other => panic!("unexpected root {other}"),
        }
    };

    let install_root = |name: &str,
                        ctx: &mut CallContext,
                        root_val: Value,
                        globals: &mut Vec<Option<Value>>,
                        bindings: &mut Vec<(Value, Value)>,
                        namespaces: &mut [crate::namespace::State],
                        slotted: &Arc<crate::objects::Instance>,
                        named: &Arc<crate::objects::Instance>|
     -> Address {
        match name {
            "global" => {
                globals.clear();
                globals.push(Some(root_val));
            }
            "binding" => {
                bindings.clear();
                let key = ctx.bytes(b"items").unwrap();
                bindings.push((key, root_val));
            }
            "field" => {
                namespaces[0].fields = crate::hash::Hash::empty();
                let key = ctx.bytes(b"ITEMS").unwrap();
                namespaces[0]
                    .fields
                    .insert_field(ctx, key, root_val)
                    .unwrap();
            }
            "object_slots" => {
                crate::objects::set_slot(ctx, slotted, 0, root_val).unwrap();
            }
            "object_named" | "environment" => {
                crate::objects::set(ctx, named, "items", &root_val).unwrap();
            }
            other => panic!("unexpected root {other}"),
        }
        make_addr(name, ctx, globals, bindings, namespaces, slotted, named)
    };

    let read_root = |name: &str,
                     _ctx: &mut CallContext,
                     globals: &[Option<Value>],
                     bindings: &[(Value, Value)],
                     namespaces: &[crate::namespace::State],
                     slotted: &Arc<crate::objects::Instance>,
                     named: &Arc<crate::objects::Instance>|
     -> Value {
        match name {
            "global" => globals[0].clone().unwrap(),
            "binding" => bindings[0].1.clone(),
            "field" => namespaces[0].fields.buffer.data[0].1.clone(),
            "object_slots" => crate::objects::inspect_slot_for_test(slotted, 0).unwrap(),
            "object_named" | "environment" => {
                crate::objects::inspect_slot_for_test(named, 0).unwrap()
            }
            other => panic!("unexpected root {other}"),
        }
    };

    let guarded = address::Recover::Active { locals_before: 0 };
    let root_names = [
        "global",
        "binding",
        "field",
        "object_slots",
        "object_named",
        "environment",
    ];

    for name in root_names {
        // 1. Mid-chain detach step exhaustion restores parent chain + root.
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let (mut globals, mut bindings, mut namespaces, slotted, named) = setup_world(&mut ctx);
            let leaf = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let mid = ctx.array(std::slice::from_ref(&leaf)).unwrap();
            let root_val = ctx.array(&[mid]).unwrap();
            let addr = install_root(
                name,
                &mut ctx,
                root_val,
                &mut globals,
                &mut bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            let mut locals = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr).unwrap();
            addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
            addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
            ctx.options.limits.steps = Some(ctx.stats().steps + 2);
            let err = addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |_ctx, _leaf| {
                        Err(Error::new(
                            ErrorKind::Runtime,
                            "action must not run after hop detach failure",
                        ))
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "{name}");
            let restored = read_root(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &namespaces,
                &slotted,
                &named,
            );
            assert_eq!(
                array_ints(&restored.as_array().unwrap()[0].as_array().unwrap()[0]),
                (0..16).collect::<Vec<_>>(),
                "{name} mid-chain detach"
            );
        }

        // 2. Shared inner hop write-back failure restores root.
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let (mut globals, mut bindings, mut namespaces, slotted, named) = setup_world(&mut ctx);
            let leaf = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let shared_mid = ctx.array(&[leaf]).unwrap();
            let shared_alias = shared_mid.clone();
            let root_val = ctx.array(&[shared_mid]).unwrap();
            let addr = install_root(
                name,
                &mut ctx,
                root_val,
                &mut globals,
                &mut bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            let mut locals = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr).unwrap();
            addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
            addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
            ctx.options.limits.steps = Some(ctx.stats().steps + 2);
            let err = addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |_ctx, leaf| {
                        assert_eq!(array_ref_count(leaf), 2, "{name}");
                        Ok(leaf.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "{name}");
            let restored = read_root(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &namespaces,
                &slotted,
                &named,
            );
            assert_eq!(
                array_ints(&restored.as_array().unwrap()[0].as_array().unwrap()[0]),
                (0..16).collect::<Vec<_>>(),
                "{name} shared inner hop"
            );
            drop(shared_alias);
        }

        // 3. Depth-drop rescan error across every step budget 1..total_steps restores root.
        {
            let make_deep_root = |ctx: &mut CallContext| {
                let mut deep_items: Vec<Value> = vec![ctx.array(&[Value::int(99)]).unwrap()];
                deep_items.extend((1..16).map(Value::int));
                let deep_child = ctx.array(&deep_items).unwrap();
                let mut root_items = vec![deep_child];
                root_items.extend((1..16).map(Value::int));
                ctx.array(&root_items).unwrap()
            };
            let total_steps = {
                let mut ctx = CallContext::new(CallOptions::default());
                let (mut globals, mut bindings, mut namespaces, slotted, named) =
                    setup_world(&mut ctx);
                let deep_root = make_deep_root(&mut ctx);
                let addr = install_root(
                    name,
                    &mut ctx,
                    deep_root,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                    &slotted,
                    &named,
                );
                let mut locals = Vec::new();
                let mut addresses = address::Addresses::empty();
                addresses.push(&mut ctx, addr).unwrap();
                addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
                let before = ctx.stats().steps;
                addresses
                    .apply_top(
                        &mut ctx,
                        local_bindings(
                            guarded,
                            &mut locals,
                            &mut globals,
                            &mut bindings,
                            &mut namespaces,
                        ),
                        |ctx, leaf| {
                            assert_eq!(array_ref_count(leaf), 1, "{name}");
                            leaf.keep_array_range(ctx, 1, 16)?;
                            Ok(leaf.clone())
                        },
                    )
                    .unwrap();
                ctx.stats().steps - before
            };
            for budget in 1..total_steps {
                let mut ctx = CallContext::new(CallOptions::default());
                let (mut globals, mut bindings, mut namespaces, slotted, named) =
                    setup_world(&mut ctx);
                let deep_root = make_deep_root(&mut ctx);
                let addr = install_root(
                    name,
                    &mut ctx,
                    deep_root,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                    &slotted,
                    &named,
                );
                let mut locals = Vec::new();
                let mut addresses = address::Addresses::empty();
                addresses.push(&mut ctx, addr).unwrap();
                addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
                ctx.options.limits.steps = Some(ctx.stats().steps + budget);
                let err = addresses
                    .apply_top(
                        &mut ctx,
                        local_bindings(
                            guarded,
                            &mut locals,
                            &mut globals,
                            &mut bindings,
                            &mut namespaces,
                        ),
                        |ctx, leaf| {
                            leaf.keep_array_range(ctx, 1, 16)?;
                            Ok(leaf.clone())
                        },
                    )
                    .unwrap_err();
                assert_eq!(err.kind, ErrorKind::Steps, "{name} budget={budget}");
                let restored = read_root(
                    name,
                    &mut ctx,
                    &globals,
                    &bindings,
                    &namespaces,
                    &slotted,
                    &named,
                );
                let restored_root = restored.as_array().unwrap();
                assert_eq!(restored_root.len(), 16, "{name} budget={budget}");
                let restored_child = restored_root[0].as_array().unwrap();
                assert_eq!(restored_child.len(), 16, "{name} budget={budget}");
                assert_eq!(
                    restored_child[0].as_array().unwrap()[0].as_int(),
                    Some(99),
                    "{name} budget={budget}"
                );
            }
        }

        // 4. Excess depth rejected before mutating detached leaf restores root.
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let (mut globals, mut bindings, mut namespaces, slotted, named) = setup_world(&mut ctx);
            let mut deep = Value::int(1);
            for _ in 0..(crate::budget::MAX_VALUE_DEPTH - 1) {
                deep = Value::array(vec![deep]);
            }
            let deep = ctx.import(&deep).unwrap();
            let leaf = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let root_val = ctx.array(&[leaf]).unwrap();
            let addr = install_root(
                name,
                &mut ctx,
                root_val,
                &mut globals,
                &mut bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            let mut locals = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr).unwrap();
            addresses.index_top(&mut ctx, &[Value::int(0)]).unwrap();
            let inputs = [deep.clone()];
            let err = addresses
                .apply_top_with(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    &inputs,
                    |ctx, leaf| {
                        assert_eq!(array_ref_count(leaf), 1, "{name}");
                        leaf.extend_array(ctx, std::slice::from_ref(&deep))?;
                        Ok(leaf.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Recursion, "{name}");
            let restored = read_root(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &namespaces,
                &slotted,
                &named,
            );
            assert_eq!(
                array_ints(&restored.as_array().unwrap()[0]),
                (0..16).collect::<Vec<_>>(),
                "{name} excess depth"
            );
        }

        // 5. Pending and forward refresh errors restore root.
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let (mut globals, mut bindings, mut namespaces, slotted, named) = setup_world(&mut ctx);
            let arr = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let other = ctx.array(&[Value::int(1)]).unwrap();
            let addr = install_root(
                name,
                &mut ctx,
                arr,
                &mut globals,
                &mut bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            let mut locals = vec![Some(other.clone())];
            let mut addresses = address::Addresses::empty();
            addresses
                .push(&mut ctx, Address::new(Some(0), other))
                .unwrap();
            addresses.push(&mut ctx, addr).unwrap();
            ctx.options.limits.steps = Some(ctx.stats().steps);
            let err = addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |_ctx, val| Ok(val.clone()),
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "{name} pending");
            let restored = read_root(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            assert_eq!(
                array_ints(&restored),
                (0..16).collect::<Vec<_>>(),
                "{name} pending"
            );
            addresses.discard().unwrap();
        }
        {
            let mut ctx = CallContext::new(CallOptions::default());
            let (mut globals, mut bindings, mut namespaces, slotted, named) = setup_world(&mut ctx);
            let arr = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let addr1 = install_root(
                name,
                &mut ctx,
                arr,
                &mut globals,
                &mut bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            let addr2 = make_addr(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &namespaces,
                &slotted,
                &named,
            );
            let mut locals = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr1).unwrap();
            addresses.push(&mut ctx, addr2).unwrap();
            ctx.options.limits.steps = Some(ctx.stats().steps + 1);
            let err = addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |ctx, val| {
                        val.extend_array(ctx, &[Value::int(99)])?;
                        Ok(val.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "{name} forward");
            let restored = read_root(
                name,
                &mut ctx,
                &globals,
                &bindings,
                &mut namespaces,
                &slotted,
                &named,
            );
            assert_eq!(
                array_ints(&restored),
                (0..16).collect::<Vec<_>>(),
                "{name} forward"
            );
            addresses.discard().unwrap();
        }
    }

    // Unbound Global(None) stays None on Err under Recover::Active.
    let mut ctx = CallContext::new(CallOptions::default());
    let mut locals = Vec::new();
    let mut globals = vec![None];
    let mut bindings = Vec::new();
    let mut namespaces = Vec::new();
    let mut addresses = address::Addresses::empty();
    addresses
        .push(&mut ctx, Address::global(0, Value::nil()))
        .unwrap();
    let err = addresses
        .apply_top(
            &mut ctx,
            local_bindings(
                guarded,
                &mut locals,
                &mut globals,
                &mut bindings,
                &mut namespaces,
            ),
            |_ctx, _val| Err(Error::new(ErrorKind::Argument, "boom")),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
    assert!(globals[0].is_none());
}

#[test]
fn object_and_environment_slots_restore_infallibly_and_handle_guard_failures() {
    let slotted_script = Engine::new()
        .compile("class SlottedHolder\n  @items: array<any>\n  def initialize\n    @items = []\n  end\nend\nSlottedHolder.new")
        .unwrap();
    let new_slotted = |ctx: &mut CallContext| {
        let val = slotted_script.run(CallOptions::default()).unwrap().value;
        let imported = ctx.import(&val).unwrap();
        let Kind::Instance(inst) = imported.0 else {
            panic!("expected slotted instance");
        };
        inst
    };
    let class_def = crate::namespace::Namespace::untracked(crate::namespace::Definition::new(
        0,
        "Holder".into(),
        Vec::new(),
        Vec::new(),
        Some((0, false)),
        Vec::new(),
        None,
    ));
    let guarded = address::Recover::Active { locals_before: 0 };

    // 1. Instance-containing array field (!same_as_current -> backup) restores
    //    backup even when prepare_commit fails under step or memory exhaustion.
    for use_env in [false, true] {
        // Measure steps across action + prepare_commit.
        let total_steps = {
            let mut ctx = CallContext::new(CallOptions::default());
            let holder = if use_env {
                crate::objects::environment(&mut ctx).unwrap()
            } else {
                new_slotted(&mut ctx)
            };
            let item_a = crate::objects::new(&mut ctx, &class_def).unwrap();
            let item_b = crate::objects::new(&mut ctx, &class_def).unwrap();
            let initial: Vec<Value> =
                std::iter::repeat_n(Value(Kind::Instance(item_a)), 16).collect();
            let arr = ctx.array(&initial).unwrap();
            if use_env {
                crate::objects::set(&mut ctx, &holder, "items", &arr).unwrap();
            } else {
                crate::objects::set_slot(&mut ctx, &holder, 0, arr).unwrap();
            }
            let addr = if use_env {
                crate::objects::address(&mut ctx, &holder, "items")
                    .unwrap()
                    .in_environment()
                    .unwrap()
            } else {
                crate::objects::address_slot(&mut ctx, &holder, 0).unwrap()
            };
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr).unwrap();
            let mut locals = Vec::new();
            let mut globals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let inputs = [Value(Kind::Instance(item_b))];
            let before = ctx.stats().steps;
            addresses
                .apply_top_with(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    &inputs,
                    |ctx, val| {
                        assert_eq!(array_ref_count(val), 1);
                        val.extend_array(ctx, &inputs)?;
                        Ok(val.clone())
                    },
                )
                .unwrap();
            ctx.stats().steps - before
        };

        // Fail at every step budget 1..total_steps (including inside prepare_commit's Data::map).
        for budget in 1..total_steps {
            let mut ctx = CallContext::new(CallOptions::default());
            let holder = if use_env {
                crate::objects::environment(&mut ctx).unwrap()
            } else {
                new_slotted(&mut ctx)
            };
            let item_a = crate::objects::new(&mut ctx, &class_def).unwrap();
            let item_b = crate::objects::new(&mut ctx, &class_def).unwrap();
            let initial: Vec<Value> =
                std::iter::repeat_n(Value(Kind::Instance(item_a)), 16).collect();
            let arr = ctx.array(&initial).unwrap();
            if use_env {
                crate::objects::set(&mut ctx, &holder, "items", &arr).unwrap();
            } else {
                crate::objects::set_slot(&mut ctx, &holder, 0, arr).unwrap();
            }
            let addr = if use_env {
                crate::objects::address(&mut ctx, &holder, "items")
                    .unwrap()
                    .in_environment()
                    .unwrap()
            } else {
                crate::objects::address_slot(&mut ctx, &holder, 0).unwrap()
            };
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, addr).unwrap();
            let mut locals = Vec::new();
            let mut globals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let inputs = [Value(Kind::Instance(item_b))];
            ctx.options.limits.steps = Some(ctx.stats().steps + budget);
            let err = addresses
                .apply_top_with(
                    &mut ctx,
                    local_bindings(
                        guarded,
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    &inputs,
                    |ctx, val| {
                        val.extend_array(ctx, &inputs)?;
                        Ok(val.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Steps, "env={use_env} budget={budget}");
            let current = crate::objects::inspect_slot_for_test(&holder, 0).unwrap();
            assert_eq!(
                current.as_array().unwrap().len(),
                16,
                "env={use_env} budget={budget}"
            );
        }
    }

    // 2. Named fields (Environment) restore hash depth metadata on Err and allow
    //    subsequent writes on Ok after depth drop.
    {
        let mut ctx = CallContext::new(CallOptions::default());
        let env = crate::objects::environment(&mut ctx).unwrap();
        let inner = ctx.array(&[Value::int(9)]).unwrap();
        let nested = ctx.array(&[inner]).unwrap();
        crate::objects::set(&mut ctx, &env, "items", &nested).unwrap();
        crate::objects::set(&mut ctx, &env, "other", &Value::int(1)).unwrap();

        let addr = crate::objects::address(&mut ctx, &env, "items")
            .unwrap()
            .in_environment()
            .unwrap();
        let mut addresses = address::Addresses::empty();
        addresses.push(&mut ctx, addr).unwrap();
        let mut locals = Vec::new();
        let mut globals = Vec::new();
        let mut bindings = Vec::new();
        let mut namespaces = Vec::new();
        let err = addresses
            .apply_top(
                &mut ctx,
                local_bindings(
                    guarded,
                    &mut locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, val| {
                    crate::mutate::call(
                        ctx,
                        crate::bytecode::Method::Insert,
                        "insert",
                        val,
                        &[Value::int(-99), Value::int(1)],
                    )
                },
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);
        let restored = crate::objects::field(&mut ctx, &env, "items")
            .unwrap()
            .unwrap();
        assert_eq!(restored.depth(), 2);

        // Now drop depth on Ok, then insert a new field via Fields::set to verify depth tracking.
        let addr = crate::objects::address(&mut ctx, &env, "items")
            .unwrap()
            .in_environment()
            .unwrap();
        addresses.push(&mut ctx, addr).unwrap();
        addresses
            .apply_top(
                &mut ctx,
                local_bindings(
                    guarded,
                    &mut locals,
                    &mut globals,
                    &mut bindings,
                    &mut namespaces,
                ),
                |ctx, val| {
                    val.keep_array_range(ctx, 0, 0)?;
                    Ok(val.clone())
                },
            )
            .unwrap();
        crate::objects::set(&mut ctx, &env, "other", &Value::int(2)).unwrap();
        assert_eq!(
            crate::objects::field(&mut ctx, &env, "items")
                .unwrap()
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    // 3. Bindings::guard (ivar type guard) failure preserves Root::Object and
    //    Root::Environment intact under both Recover::None and Recover::Active.
    {
        let mut ctx = CallContext::new(CallOptions::default());
        let holder = new_slotted(&mut ctx);
        let env = crate::objects::environment(&mut ctx).unwrap();
        let int_ty = crate::types::Type {
            name: String::new(),
            kind: crate::types::TypeKind::Scalar(crate::types::Scalar::Int),
            nullable: false,
        };
        let arr_int_ty = crate::types::Type {
            name: String::new(),
            kind: crate::types::TypeKind::Array(Some(Box::new(int_ty))),
            nullable: false,
        };
        for recover in [address::Recover::None, guarded] {
            let initial = ctx
                .array(&(0..16).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            crate::objects::set_slot(&mut ctx, &holder, 0, initial.clone()).unwrap();
            crate::objects::set(&mut ctx, &env, "items", &initial).unwrap();

            let mut addresses = address::Addresses::empty();
            let mut locals = Vec::new();
            let mut globals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let bad = ctx.bytes(b"oops").unwrap();

            // Object guard failure.
            let obj_addr = crate::objects::address_slot(&mut ctx, &holder, 0).unwrap();
            addresses.push(&mut ctx, obj_addr).unwrap();
            let guard = crate::types::prepare(&mut ctx, &arr_int_ty, |_, _| {
                panic!("unexpected named type")
            })
            .unwrap();
            let err = addresses
                .apply_top_with(
                    &mut ctx,
                    address::Bindings {
                        guard: Some(guard),
                        recover,
                        locals: &mut locals,
                        globals: &mut globals,
                        bindings: &mut bindings,
                        namespaces: &mut namespaces,
                    },
                    std::slice::from_ref(&bad),
                    |ctx, val| {
                        val.extend_array(ctx, std::slice::from_ref(&bad))?;
                        Ok(val.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Type);
            assert_eq!(
                array_ints(&crate::objects::get_slot(&mut ctx, &holder, 0).unwrap()),
                (0..16).collect::<Vec<_>>()
            );

            // Environment guard failure.
            let env_addr = crate::objects::address(&mut ctx, &env, "items")
                .unwrap()
                .in_environment()
                .unwrap();
            addresses.push(&mut ctx, env_addr).unwrap();
            let guard = crate::types::prepare(&mut ctx, &arr_int_ty, |_, _| {
                panic!("unexpected named type")
            })
            .unwrap();
            let err = addresses
                .apply_top_with(
                    &mut ctx,
                    address::Bindings {
                        guard: Some(guard),
                        recover,
                        locals: &mut locals,
                        globals: &mut globals,
                        bindings: &mut bindings,
                        namespaces: &mut namespaces,
                    },
                    std::slice::from_ref(&bad),
                    |ctx, val| {
                        val.extend_array(ctx, std::slice::from_ref(&bad))?;
                        Ok(val.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::Type);
            assert_eq!(
                array_ints(
                    &crate::objects::field(&mut ctx, &env, "items")
                        .unwrap()
                        .unwrap()
                ),
                (0..16).collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn nonlocal_quota_unwind_preserves_flat_and_nested_containers() {
    #[derive(Clone, Copy)]
    enum KindCase {
        Binding,
        Field,
        Object,
        Environment,
    }

    let make_engine = |kind: KindCase| {
        let mut engine = Engine::new();
        match kind {
            KindCase::Binding => {
                engine.declare_global("items", "array<int>").unwrap();
                engine.declare_global("h", "hash<string, int>").unwrap();
                engine
                    .declare_global("nested", "hash<string, array<int>>")
                    .unwrap();
                engine
                    .declare_global("nested_h", "hash<string, hash<string, int>>")
                    .unwrap();
            }
            KindCase::Environment => {
                let mut files = std::collections::BTreeMap::new();
                files.insert(
                    "env_quota.vibe".to_owned(),
                    r#"
items: array<int> = (0...32).to_a
h: hash<string, int> = (0...32).to_a.to_h { |i| ["k" + i.to_s, i] }
nested: hash<string, array<int>> = { a: (0...32).to_a }
nested_h: hash<string, hash<string, int>> = { inner: (0...32).to_a.to_h { |i| ["k" + i.to_s, i] } }
def run_shift -> array<int>
  begin
    items.shift(4)
  rescue
    nil
  end
  items
end
def run_del_if -> array<int>
  begin
    items.delete_if { |v| v % 2 == 0 }
  rescue
    nil
  end
  items
end
def run_hash_del -> array<string>
  begin
    h.delete("k0")
  rescue
    nil
  end
  h.keys
end
def run_nested_shift -> array<int>
  begin
    nested["a"].shift(4)
  rescue
    nil
  end
  nested.fetch("a")
end
def run_nested_hash_del -> array<string>
  begin
    nested_h["inner"].delete("k0")
  rescue
    nil
  end
  nested_h.fetch("inner").keys
end
def state_items -> array<int>; items; end
def state_h -> hash<string, int>; h; end
def state_nested -> hash<string, array<int>>; nested; end
def state_nested_h -> hash<string, hash<string, int>>; nested_h; end
"#
                    .to_owned(),
                );
                engine.set_module_sources(files).unwrap();
            }
            KindCase::Field | KindCase::Object => {}
        }
        engine
    };

    let options_for = |kind: KindCase, steps: Option<u64>, mem: Option<usize>| {
        let mut opts = CallOptions::default();
        opts.limits.steps = steps;
        opts.limits.memory_bytes = mem;
        if matches!(kind, KindCase::Binding) {
            let ints: Vec<Value> = (0..32).map(Value::int).collect();
            let pairs: Vec<(Vec<u8>, Value)> = (0..32)
                .map(|i| (format!("k{i}").into_bytes(), Value::int(i)))
                .collect();
            opts.globals
                .insert("items".into(), Value::array(ints.clone()));
            opts.globals.insert("h".into(), Value::hash(pairs.clone()));
            opts.globals.insert(
                "nested".into(),
                Value::hash(vec![(b"a".to_vec(), Value::array(ints))]),
            );
            opts.globals.insert(
                "nested_h".into(),
                Value::hash(vec![(b"inner".to_vec(), Value::hash(pairs))]),
            );
        }
        opts
    };

    let cases: [(KindCase, &str, &str, serde_json::Value, serde_json::Value); 12] = [
        (
            KindCase::Binding,
            "shift",
            "def run -> array<int>\n  begin\n    items.shift(4)\n  rescue\n    nil\n  end\n  items\nend\nrun",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Binding,
            "hash_del",
            "def run -> array<string>\n  begin\n    h.delete(\"k0\")\n  rescue\n    nil\n  end\n  h.keys\nend\nrun",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            KindCase::Binding,
            "nested_shift",
            "def run -> array<int>\n  begin\n    nested[\"a\"].shift(4)\n  rescue\n    nil\n  end\n  nested.fetch(\"a\")\nend\nrun",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Field,
            "shift",
            "module Store\n  @@items: array<int> = (0...32).to_a\n  def self.run -> array<int>\n    begin\n      @@items.shift(4)\n    rescue\n      nil\n    end\n    @@items\n  end\nend\nStore.run",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Field,
            "nested_hash_del",
            "module Store\n  @@nested: hash<string, hash<string, int>> = { inner: (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] } }\n  def self.run -> array<string>\n    begin\n      @@nested[\"inner\"].delete(\"k0\")\n    rescue\n      nil\n    end\n    @@nested.fetch(\"inner\").keys\n  end\nend\nStore.run",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            KindCase::Object,
            "shift",
            "class Box\n  getter items: array<int>\n  def initialize\n    @items = (0...32).to_a\n  end\n  def run -> array<int>\n    begin\n      @items.shift(4)\n    rescue\n      nil\n    end\n    @items\n  end\nend\nb = Box.new\nb.run",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Object,
            "hash_del",
            "class Box\n  getter h: hash<string, int>\n  def initialize\n    @h = (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] }\n  end\n  def run -> array<string>\n    begin\n      @h.delete(\"k0\")\n    rescue\n      nil\n    end\n    @h.keys\n  end\nend\nb = Box.new\nb.run",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            KindCase::Object,
            "nested_shift",
            "class Box\n  getter nested: hash<string, array<int>>\n  def initialize\n    @nested = { a: (0...32).to_a }\n  end\n  def run -> array<int>\n    begin\n      @nested[\"a\"].shift(4)\n    rescue\n      nil\n    end\n    @nested.fetch(\"a\")\n  end\nend\nb = Box.new\nb.run",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Object,
            "nested_hash_del",
            "class Box\n  getter nested: hash<string, hash<string, int>>\n  def initialize\n    @nested = { inner: (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] } }\n  end\n  def run -> array<string>\n    begin\n      @nested[\"inner\"].delete(\"k0\")\n    rescue\n      nil\n    end\n    @nested.fetch(\"inner\").keys\n  end\nend\nb = Box.new\nb.run",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            KindCase::Environment,
            "shift",
            "m = require(\"env_quota\")\nm.run_shift",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
        (
            KindCase::Environment,
            "hash_del",
            "m = require(\"env_quota\")\nm.run_hash_del",
            serde_json::json!((0..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
            serde_json::json!((1..32).map(|i| format!("k{i}")).collect::<Vec<_>>()),
        ),
        (
            KindCase::Environment,
            "nested_shift",
            "m = require(\"env_quota\")\nm.run_nested_shift",
            serde_json::json!((0..32).collect::<Vec<_>>()),
            serde_json::json!((4..32).collect::<Vec<_>>()),
        ),
    ];

    for (kind, op_name, source, initial_json, final_json) in &cases {
        let engine = make_engine(*kind);
        let script = engine.compile(source).unwrap();
        let mut full_exec = Execution::new(
            &script,
            "__main__",
            &[],
            &[],
            options_for(*kind, None, None),
        )
        .unwrap();
        let full_val = full_exec
            .run
            .as_mut()
            .unwrap()
            .run(&mut full_exec.context)
            .unwrap();
        let full_steps = full_exec.context.stats().steps;
        let full_peak = full_exec.context.stats().peak_memory_bytes;
        let encoded = crate::stringify_json(&full_val, CallOptions::default()).unwrap();
        let parsed_full: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(parsed_full, *final_json, "{op_name}: {source}");

        let inspect_root = |label: &str, exec: &Execution, initialized: &mut bool| {
            let run = exec.run.as_ref().unwrap();
            let value = match *kind {
                KindCase::Binding => {
                    let key = match *op_name {
                        "shift" => "items",
                        "hash_del" => "h",
                        "nested_shift" => "nested",
                        _ => "nested_h",
                    };
                    let Some((_, val)) = run
                        .storage
                        .bindings
                        .buffer
                        .data
                        .iter()
                        .find(|(k, _)| k.as_bytes() == Some(key.as_bytes()))
                    else {
                        assert!(!*initialized, "{label} missing binding");
                        return;
                    };
                    val.clone()
                }
                KindCase::Field => {
                    let Some(state) = run.storage.namespaces.data.iter().find(|s| s.initialized)
                    else {
                        return;
                    };
                    let Some((_, val)) = state.fields.buffer.data.first() else {
                        return;
                    };
                    val.clone()
                }
                KindCase::Object => {
                    let Some(Some(Value(Kind::Instance(inst)))) = run.storage.locals.data.first()
                    else {
                        return;
                    };
                    let Some(val) = crate::objects::inspect_slot_for_test(inst, 0) else {
                        return;
                    };
                    val
                }
                KindCase::Environment => {
                    let Some(program) = run
                        .storage
                        .programs
                        .data
                        .iter()
                        .find(|p| p.program.file && p.program.environment.is_some())
                    else {
                        return;
                    };
                    let env = program.program.environment.as_ref().unwrap();
                    let field = match *op_name {
                        "shift" => 0,
                        "hash_del" => 1,
                        "nested_shift" => 2,
                        _ => 3,
                    };
                    let Some(val) = crate::objects::inspect_slot_for_test(env, field) else {
                        return;
                    };
                    val
                }
            };
            if matches!(value.0, Kind::Nil) {
                assert!(!*initialized, "{label} reverted root to nil for {source}");
                return;
            }
            if *op_name == "nested_shift" {
                let encoded = crate::stringify_json(&value, CallOptions::default()).unwrap();
                let parsed: serde_json::Value =
                    serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
                let Some(arr) = parsed.as_object().and_then(|m| m.get("a")) else {
                    assert!(!*initialized, "{label} partial map for {source}");
                    return;
                };
                *initialized = true;
                assert!(
                    *arr == *initial_json || *arr == *final_json,
                    "{label} saw {arr} for {source}"
                );
            } else if *op_name == "nested_hash_del" {
                let root_hash = value.as_hash().unwrap();
                if root_hash.is_empty() {
                    assert!(!*initialized, "{label} empty nested hash for {source}");
                    return;
                }
                let inner_hash = root_hash[0].1.as_hash().unwrap();
                if inner_hash.len() < 31 {
                    return;
                }
                *initialized = true;
                let keys: Vec<String> = inner_hash
                    .iter()
                    .map(|(k, _)| String::from_utf8(k.as_bytes().unwrap().to_vec()).unwrap())
                    .collect();
                let keys_json = serde_json::json!(keys);
                assert!(
                    keys_json == *initial_json || keys_json == *final_json,
                    "{label} keys={keys_json} for {source}"
                );
            } else if *op_name == "hash_del" {
                let h = value.as_hash().unwrap();
                if h.len() < 31 {
                    return;
                }
                *initialized = true;
                let keys: Vec<String> = h
                    .iter()
                    .map(|(k, _)| String::from_utf8(k.as_bytes().unwrap().to_vec()).unwrap())
                    .collect();
                let keys_json = serde_json::json!(keys);
                assert!(
                    keys_json == *initial_json || keys_json == *final_json,
                    "{label} keys={keys_json} for {source}"
                );
            } else {
                let arr = value.as_array().unwrap();
                if arr.is_empty() {
                    return;
                }
                *initialized = true;
                let encoded = crate::stringify_json(&value, CallOptions::default()).unwrap();
                let parsed: serde_json::Value =
                    serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
                assert!(
                    parsed == *initial_json || parsed == *final_json,
                    "{label} saw {parsed} for {source}"
                );
            }
        };

        let mut initialized = false;
        for limit in 1..=full_steps {
            let mut exec = match Execution::new(
                &script,
                "__main__",
                &[],
                &[],
                options_for(*kind, Some(limit), None),
            ) {
                Ok(exec) => exec,
                Err(err) => {
                    assert_eq!(err.kind, ErrorKind::Steps, "steps={limit}: {err}");
                    continue;
                }
            };
            if let Err(err) = exec.run.as_mut().unwrap().run(&mut exec.context) {
                assert_eq!(err.kind, ErrorKind::Steps, "steps={limit}: {err}");
            }
            inspect_root(&format!("steps={limit}"), &exec, &mut initialized);
        }
        assert!(initialized, "expected step initialization for {source}");

        let mut mem_initialized = false;
        for mem_limit in (512..=full_peak + 1024).step_by(32) {
            let mut exec = match Execution::new(
                &script,
                "__main__",
                &[],
                &[],
                options_for(*kind, None, Some(mem_limit)),
            ) {
                Ok(exec) => exec,
                Err(err) => {
                    assert_eq!(err.kind, ErrorKind::Memory, "memory={mem_limit}: {err}");
                    continue;
                }
            };
            if let Err(err) = exec.run.as_mut().unwrap().run(&mut exec.context) {
                assert_eq!(err.kind, ErrorKind::Memory, "memory={mem_limit}: {err}");
            }
            inspect_root(&format!("memory={mem_limit}"), &exec, &mut mem_initialized);
        }
        assert!(
            mem_initialized,
            "expected memory initialization for {source}"
        );
    }

    // Direct step/memory quota sweep for Root::Global (Address::global).
    for nested in [false, true] {
        let total_steps = {
            let mut ctx = CallContext::new(CallOptions::default());
            let inner = ctx
                .array(&(0..32).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let root = if nested {
                let k = ctx.bytes(b"a").unwrap();
                let mut h = crate::hash::Hash::empty();
                h.insert_field(&mut ctx, k, inner).unwrap();
                Value::from_hash(&mut ctx, h).unwrap()
            } else {
                inner
            };
            let mut globals = vec![Some(root.clone())];
            let mut locals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, Address::global(0, root)).unwrap();
            if nested {
                let k = ctx.bytes(b"a").unwrap();
                addresses.index_top(&mut ctx, &[k]).unwrap();
            }
            let before = ctx.stats().steps;
            addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        address::Recover::Active { locals_before: 0 },
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |ctx, val| {
                        val.keep_array_range(ctx, 4, 32)?;
                        Ok(val.clone())
                    },
                )
                .unwrap();
            ctx.stats().steps - before
        };
        for budget in 1..total_steps {
            let mut ctx = CallContext::new(CallOptions::default());
            let inner = ctx
                .array(&(0..32).map(Value::int).collect::<Vec<_>>())
                .unwrap();
            let root = if nested {
                let k = ctx.bytes(b"a").unwrap();
                let mut h = crate::hash::Hash::empty();
                h.insert_field(&mut ctx, k, inner).unwrap();
                Value::from_hash(&mut ctx, h).unwrap()
            } else {
                inner
            };
            let mut globals = vec![Some(root.clone())];
            let mut locals = Vec::new();
            let mut bindings = Vec::new();
            let mut namespaces = Vec::new();
            let mut addresses = address::Addresses::empty();
            addresses.push(&mut ctx, Address::global(0, root)).unwrap();
            if nested {
                let k = ctx.bytes(b"a").unwrap();
                addresses.index_top(&mut ctx, &[k]).unwrap();
            }
            ctx.options.limits.steps = Some(ctx.stats().steps + budget);
            let err = addresses
                .apply_top(
                    &mut ctx,
                    local_bindings(
                        address::Recover::Active { locals_before: 0 },
                        &mut locals,
                        &mut globals,
                        &mut bindings,
                        &mut namespaces,
                    ),
                    |ctx, val| {
                        val.keep_array_range(ctx, 4, 32)?;
                        Ok(val.clone())
                    },
                )
                .unwrap_err();
            assert_eq!(
                err.kind,
                ErrorKind::Steps,
                "nested={nested} budget={budget}"
            );
            let restored = globals[0].as_ref().unwrap();
            let arr = if nested {
                &restored.as_hash().unwrap()[0].1
            } else {
                restored
            };
            assert_eq!(
                array_ints(arr),
                (0..32).collect::<Vec<_>>(),
                "nested={nested} budget={budget}"
            );
        }
    }
}
