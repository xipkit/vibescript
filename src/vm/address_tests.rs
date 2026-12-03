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
                recover: false,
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
                recover: false,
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
                recover: false,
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
