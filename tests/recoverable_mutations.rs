mod common;

use std::sync::{Arc, Mutex};
use vibescript::{CallOptions, Engine, Value, stringify_json};

fn result(source: &str) -> serde_json::Value {
    let output = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
    serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap()
}

#[test]
fn rescued_additions_preserve_money_locals() {
    for assignment in [
        r#"balance += money("0.50 EUR")"#,
        r#"balance = balance + money("0.50 EUR")"#,
    ] {
        let source = format!(
            r#"
def run -> array<int | string>
  balance = money("1.00 USD")
  message = begin
    {assignment}
    ""
  rescue RuntimeError => error
    error.message
  end
  [balance.cents, message]
end
run
"#
        );
        assert_eq!(
            result(&source),
            serde_json::json!([100, "money currency mismatch"]),
            "{assignment}"
        );
    }
}

#[test]
fn a_rejected_addition_preserves_the_latest_value_of_its_target() {
    let source = r#"
def run -> array<int | string>
  balance = money("1.00 USD")
  message = begin
    balance += begin
      balance = money("2.00 USD")
      money("0.50 EUR")
    end
    ""
  rescue RuntimeError => error
    error.message
  end
  [balance.cents, message]
end
run
"#;
    assert_eq!(
        result(source),
        serde_json::json!([200, "money currency mismatch"])
    );
}

#[test]
fn a_rejected_addition_preserves_a_root_binding() {
    let mut engine = Engine::new();
    engine.declare_global("balance", "money").unwrap();
    let script = engine
        .compile(
            r#"
def run -> int
  begin
    balance += money("0.50 EUR")
  rescue RuntimeError
    balance += money("0.25 USD")
  end
  balance.cents
end
"#,
        )
        .unwrap();
    let input = Value::money(100, "USD").unwrap();
    let output = script
        .call(
            "run",
            &[],
            CallOptions {
                globals: [("balance".to_owned(), input)].into(),
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(output.value.as_int(), Some(125));
}

#[test]
fn rejected_updates_preserve_local_and_nested_bindings() {
    for (source, expected) in [
        (
            "a=[1];begin\na.insert(-9, 2)\nrescue\na\nend",
            serde_json::json!([1]),
        ),
        (
            "a=[1];begin\na[9]=2\nrescue\na\nend",
            serde_json::json!([1]),
        ),
        (
            "a: [array<int>] = [[1]];begin\na[0][9]=2\nrescue\na\nend",
            serde_json::json!([[1]]),
        ),
        (
            "h={a:[1]};begin\nh[\"a\"].insert(-9, 2)\nrescue\nh\nend",
            serde_json::json!({"a":[1]}),
        ),
        (
            "h={a:[1]};begin\nh[\"a\"][9]=2\nrescue\nh\nend",
            serde_json::json!({"a":[1]}),
        ),
        (
            "a: [array<int>, array<int>] = [[1],[2]];a[1]=begin\na[0].insert(-9, 2)\nrescue\na[0]\nend;a",
            serde_json::json!([[1], [1]]),
        ),
    ] {
        assert_eq!(result(source), expected, "{source}");
    }
}

#[test]
fn a_callers_handler_preserves_class_and_instance_fields() {
    let source = "class C\n@@items: array<int> = [1]\ndef self.fail -> array<int>\n@@items.insert(-9, 2)\nend\ndef self.go -> array<int>\nbegin\nfail\nrescue\n@@items\nend\nend\nend\nC.go";
    assert_eq!(result(source), serde_json::json!([1]));
    let source = "class C\ngetter items: array<int>\ndef initialize\n@items=[1]\nend\ndef fail -> array<int>\n@items.insert(-9, 2)\nend\nend\nc=C.new;begin\nc.fail\nrescue\nc.items\nend";
    assert_eq!(result(source), serde_json::json!([1]));
}

#[test]
fn ensure_observes_the_binding_when_an_error_propagates() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let captured = recorded.clone();
    let mut engine = Engine::new();
    engine.register("record", move |_, args| {
        captured
            .lock()
            .unwrap()
            .push(args[0].as_array().unwrap()[0].as_int().unwrap());
        Ok(Value::nil())
    });
    let error = engine
        .compile("a=[1];begin\na.insert(-9, 2)\nensure\nrecord(a)\nend")
        .unwrap()
        .run(CallOptions::default())
        .unwrap_err();
    assert!(error.message.contains("insert"), "{error}");
    assert_eq!(*recorded.lock().unwrap(), vec![1]);
}

#[test]
fn failed_block_updates_do_not_publish_partial_results() {
    let source = "a=[1,2,3];begin\na.delete_if {|v| raise \"stop\" if v==2;v==1}\nrescue\na\nend";
    assert_eq!(result(source), serde_json::json!([1, 2, 3]));
    // `fill` takes no block now.
    let source = "a=[1,2,3];begin\na.fill {|i| raise \"stop\" if i==1;9}\nrescue\na\nend";
    let error = vibescript::Engine::new().compile(source).err().unwrap();
    assert_eq!(common::codes(&error), ["V0301", "V0305"]);
    assert_eq!(
        error.diagnostics()[0].span.start,
        source.find("fill").unwrap()
    );
}

#[test]
fn prior_writes_and_explicit_callback_writes_survive_later_failures() {
    assert_eq!(
        result("a=[1];begin\na.push(2);a.insert(-9, 2)\nrescue\na\nend"),
        serde_json::json!([1, 2])
    );
    assert_eq!(
        result(
            "a=[1,2,3];begin\na.delete_if {|v| a[2]=7;raise \"stop\" if v==2;v==1}\nrescue\na\nend"
        ),
        serde_json::json!([1, 2, 7])
    );
    for (source, at) in [
        ("s=\"ab\";begin\ns.insert(:x,\"c\")\nrescue\ns\nend", ":x"),
        ("h={a:1};begin\nh.replace([1])\nrescue\nh\nend", "[1]"),
    ] {
        let error = vibescript::Engine::new().compile(source).err().unwrap();
        assert_eq!(common::codes(&error), ["V0101"], "{source}");
        assert_eq!(error.diagnostics()[0].span.start, source.find(at).unwrap());
    }
}

#[test]
fn rejected_mutations_preserve_every_root_kind_for_handlers() {
    // Same-frame locals (both first and later slots), captured locals, and
    // nested paths survive failures in both rescue and ensure.
    for (source, expected) in [
        (
            "def run -> array<int>\n  pad = 0\n  a = [1, 2, 3]\n  begin\n    a.insert(-9, 4)\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!([1, 2, 3]),
        ),
        (
            "def run -> array<int>\n  pad = 0\n  a = [1, 2, 3]\n  begin\n    a[9] = 4\n    a\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!([1, 2, 3]),
        ),
        (
            "def run -> array<int>\n  a = [1, 2, 3]\n  begin\n    [1].each { a.insert(-9, 4) }\n    a\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!([1, 2, 3]),
        ),
        (
            "def run -> hash<string, array<int>>\n  h = { items: [1, 2, 3] }\n  begin\n    h[\"items\"][9] = 4\n    h\n  rescue\n    h\n  end\nend\nrun",
            serde_json::json!({ "items": [1, 2, 3] }),
        ),
    ] {
        assert_eq!(result(source), expected, "{source}");
    }

    // Host-declared binding (Root::Binding), directly and via a callee.
    let mut engine = Engine::new();
    engine.declare_global("items", "array<int>").unwrap();
    engine
        .declare_global("nested", "hash<string, array<int>>")
        .unwrap();
    let script = engine
        .compile(
            r#"
def fail_nested
  nested["a"][9] = 4
end
def run -> array<any>
  begin
    items.insert(-9, 4)
  rescue
    nil
  end
  begin
    fail_nested
  rescue
    nil
  end
  [items, nested]
end
"#,
        )
        .unwrap();
    let opts = CallOptions {
        globals: [
            (
                "items".to_owned(),
                Value::array(vec![Value::int(1), Value::int(2)]),
            ),
            (
                "nested".to_owned(),
                Value::hash(vec![(
                    b"a".to_vec(),
                    Value::array(vec![Value::int(1), Value::int(2)]),
                )]),
            ),
        ]
        .into(),
        ..CallOptions::default()
    };
    let output = script.call("run", &[], opts).unwrap();
    let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
    assert_eq!(parsed, serde_json::json!([[1, 2], { "a": [1, 2] }]));

    // Module constants and class variables (Root::Field), directly and nested.
    let field_source = r#"
module Store
  ITEMS = [1, 2]
  DATA = { list: [1, 2] }
  @@cvar: array<int> = [1, 2]
  def self.fail_cvar
    @@cvar.insert(-9, 4)
  end
  def self.fail_nested
    DATA["list"][9] = 4
  end
  def self.run -> array<any>
    begin
      ITEMS.insert(-9, 4)
    rescue
      nil
    end
    begin
      fail_cvar
    rescue
      nil
    end
    begin
      fail_nested
    rescue
      nil
    end
    [ITEMS, DATA, @@cvar]
  end
end
Store.run
"#;
    assert_eq!(
        result(field_source),
        serde_json::json!([[1, 2], { "list": [1, 2] }, [1, 2]])
    );

    // Instance variables (Root::Object), directly, via callee, and nested.
    let object_source = r#"
class Bag
  getter items: array<int>
  getter nested: hash<string, array<int>>
  def initialize
    @items = [1, 2]
    @nested = { a: [1, 2] }
  end
  def fail_items
    @items.insert(-9, 4)
  end
  def fail_nested
    @nested["a"][9] = 4
  end
end
b = Bag.new
begin
  b.fail_items
rescue
  nil
end
begin
  b.fail_nested
rescue
  nil
end
[b.items, b.nested]
"#;
    assert_eq!(
        result(object_source),
        serde_json::json!([[1, 2], { "a": [1, 2] }])
    );

    // Required file top-level bindings and module constants (Root::Environment).
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "env_state.vibe".to_owned(),
        r#"
items = [1, 2]
nested = { a: [1, 2] }
module Mod
  ITEMS = [1, 2]
end
def fail_env
  items.insert(-9, 4)
end
def fail_nested
  nested["a"][9] = 4
end
def fail_mod
  Mod::ITEMS.insert(-9, 4)
end
def state -> array<any>
  [items, nested, Mod::ITEMS]
end
"#
        .to_owned(),
    );
    let mut engine = Engine::new();
    engine.set_module_sources(files).unwrap();
    let output = engine
        .compile(
            r#"
m = require("env_state")
begin
  m.fail_env
rescue
  nil
end
begin
  m.fail_nested
rescue
  nil
end
begin
  m.fail_mod
rescue
  nil
end
m.state
"#,
        )
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
    assert_eq!(parsed, serde_json::json!([[1, 2], { "a": [1, 2] }, [1, 2]]));

    // Step quota exhaustion during destructive/in-place operations (shift, delete_if)
    // leaves the handler's binding intact rather than partially mutated.
    let shift_script = Engine::new()
        .compile("def run -> array<int>\n a = (0...16).to_a\n begin\n a.shift(4)\n a\n rescue LimitError\n a\n end\nend")
        .unwrap();
    let full = shift_script
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(full.value.as_array().unwrap().len(), 12);
    for limit in 1..full.stats.steps {
        let mut opts = CallOptions::default();
        opts.limits.steps = Some(limit);
        if let Ok(outcome) = shift_script.call("run", &[], opts) {
            let len = outcome.value.as_array().unwrap().len();
            assert!(len == 12 || len == 16, "limit={limit} saw len={len}");
        }
    }
}

#[test]
fn same_frame_rescue_and_ensure_preserve_flat_and_nested_locals_on_errors() {
    // Same-frame locals with >= 32 elements (triggering in-place CoW and Hop::detach
    // on nested paths) preserve exact container state across rescue and ensure on
    // runtime errors, block exceptions, and depth-limit (LimitError) unwinds.
    let expected_32: Vec<i64> = (0..32).collect();
    for (source, expected) in [
        (
            "def run -> array<int>\n  a = (0...32).to_a\n  begin\n    a.insert(-99, 1)\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  a = (0...32).to_a\n  begin\n    a.pop(-1)\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  a = (0...32).to_a\n  begin\n    a.shift(-1)\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  a = (0...32).to_a\n  begin\n    a.delete_if { |v| raise \"stop\" if v == 16; v < 8 }\n  rescue\n    a\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  h = { items: (0...32).to_a }\n  begin\n    h[\"items\"].insert(-99, 1)\n  rescue\n    h.fetch(\"items\")\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  h = { items: (0...32).to_a }\n  begin\n    h[\"items\"][99] = 1\n    h.fetch(\"items\")\n  rescue\n    h.fetch(\"items\")\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  h = { items: (0...32).to_a }\n  begin\n    h[\"items\"].delete_if { |v| raise \"stop\" if v == 16; v < 8 }\n  rescue\n    h.fetch(\"items\")\n  end\nend\nrun",
            serde_json::json!(expected_32),
        ),
        (
            "def run -> array<int>\n  outer = { inner: (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] } }\n  begin\n    outer[\"inner\"].delete_if { |_, v| raise \"stop\" if v == 16; v < 8 }\n  rescue\n    nil\n  end\n  [outer.fetch(\"inner\").keys.length, outer.fetch(\"inner\").fetch(\"k0\"), outer.fetch(\"inner\").fetch(\"k31\")]\nend\nrun",
            serde_json::json!([32, 0, 31]),
        ),
        (
            "def run -> array<int>\n  outer = { inner: (0...32).to_a.to_h { |i| [\"k\" + i.to_s, i] } }\n  begin\n    outer[\"inner\"][\"k0\"] = begin\n      raise \"stop\"\n    end\n  rescue\n    nil\n  end\n  [outer.fetch(\"inner\").keys.length, outer.fetch(\"inner\").fetch(\"k0\")]\nend\nrun",
            serde_json::json!([32, 0]),
        ),
        (
            "def run -> array<any>\n  nested_elems: array<any> = [[1]]\n  for i in 1...32\n    nested_elems.push(i)\n  end\n  outer = [nested_elems]\n  begin\n    outer[0].delete_if { |v| raise \"stop\" if v == 16; v != 16 }\n  rescue\n    nil\n  end\n  [outer.fetch(0).length, outer.fetch(0).fetch(0), outer.fetch(0).fetch(31)]\nend\nrun",
            serde_json::json!([32, [1], 31]),
        ),
        (
            "def run -> array<int>\n  outer = { a: (0...32).to_a, b: (0...32).to_a }\n  begin\n    outer[\"a\"][begin\n      outer[\"b\"].insert(-99, 1)\n      0\n    end] = 999\n  rescue\n    nil\n  end\n  [outer.fetch(\"a\").length, outer.fetch(\"a\").fetch(0), outer.fetch(\"b\").length, outer.fetch(\"b\").fetch(0)]\nend\nrun",
            serde_json::json!([32, 0, 32, 0]),
        ),
        (
            "def run -> array<int>\n  a = (0...32).to_a\n  begin\n    a[begin\n      a.insert(-99, 1)\n      0\n    end] = 999\n  rescue\n    nil\n  end\n  a\nend\nrun",
            serde_json::json!(expected_32),
        ),
    ] {
        assert_eq!(result(source), expected, "{source}");
    }

    // `begin..ensure` on both flat and nested Hop::detach paths observes the intact
    // container when an error propagates.
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let captured = recorded.clone();
    let mut engine = Engine::new();
    engine.register("record_arr", move |_, args| {
        let items = args[0].as_array().unwrap();
        captured.lock().unwrap().push((
            items.len(),
            items.first().and_then(Value::as_int).unwrap(),
            items.last().and_then(Value::as_int).unwrap(),
        ));
        Ok(Value::nil())
    });
    for source in [
        "a = (0...32).to_a\nbegin\n  a.insert(-99, 1)\nensure\n  record_arr(a)\nend",
        "h = { a: (0...32).to_a }\nbegin\n  h[\"a\"].insert(-99, 1)\nensure\n  record_arr(h.fetch(\"a\"))\nend",
    ] {
        let error = engine
            .compile(source)
            .unwrap()
            .run(CallOptions::default())
            .unwrap_err();
        assert!(error.message.contains("insert"), "{source}: {error}");
    }
    assert_eq!(*recorded.lock().unwrap(), vec![(32, 0, 31), (32, 0, 31)]);

    // Depth-limit (`LimitError`) on a nested `Hop::detach` leaf rejects before mutating
    // the detached array in place and restores it into the parent container.
    let mut deep = Value::int(1);
    for _ in 0..9999 {
        deep = Value::array(vec![deep]);
    }
    let mut engine = Engine::new();
    engine.register("make_deep", move |ctx, _| ctx.import(&deep));
    let output = engine
        .compile(
            r#"
def run -> array<any>
  a: array<array<any>> = [[1, 2, 3, 4, 5]]
  d = make_deep()
  msg = begin
    a[0].push(d)
    "ok"
  rescue LimitError => e
    e.message
  end
  [msg, a.fetch(0)]
end
run
"#,
        )
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!(["value nesting too deep", [1, 2, 3, 4, 5]])
    );

    // Same-frame `begin..rescue` with flat depth >= 2 local inside pending assignment selector.
    assert_eq!(
        result(
            "def run -> array<any>\n  a = [[1]]\n  b = [0]\n  begin\n    b[begin\n      a.clear\n      0\n    end] = 1\n  rescue\n    nil\n  end\n  a\nend\nrun"
        ),
        serde_json::json!([])
    );
    assert_eq!(
        result(
            "def run -> array<any>\n  a = [[1]]\n  b = [0]\n  begin\n    b[begin\n      a.delete_if { |v| raise \"stop\" if v[0] == 1; true }\n      0\n    end] = 1\n  rescue\n    nil\n  end\n  a\nend\nrun"
        ),
        serde_json::json!([[1]])
    );
}

#[test]
fn same_frame_rescue_and_ensure_preserve_flat_and_nested_nonlocal_roots_on_errors() {
    let expected_32: Vec<i64> = (0..32).collect();

    // 1. Root::Binding (host-declared globals): flat and nested >= 32-element containers
    //    preserve state across rescue, ensure, pending selector, and depth-limit unwinds.
    {
        let mut deep = Value::int(1);
        for _ in 0..9999 {
            deep = Value::array(vec![deep]);
        }
        let mut engine = Engine::new();
        engine.declare_global("items", "array<int>").unwrap();
        engine
            .declare_global("nested", "hash<string, array<int>>")
            .unwrap();
        engine
            .declare_global("deep_arr", "array<array<any>>")
            .unwrap();
        engine.register("make_deep", move |ctx, _| ctx.import(&deep));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let captured = recorded.clone();
        engine.register("record_arr", move |_, args| {
            let items = args[0].as_array().unwrap();
            captured.lock().unwrap().push((
                items.len(),
                items.first().and_then(Value::as_int).unwrap(),
                items.last().and_then(Value::as_int).unwrap(),
            ));
            Ok(Value::nil())
        });

        let script = engine
            .compile(
                r#"
def run -> array<any>
  begin
    items.insert(-99, 1)
  rescue
    nil
  end
  begin
    items.pop(-1)
  rescue
    nil
  end
  begin
    items.shift(-1)
  rescue
    nil
  end
  begin
    items.delete_if { |v| raise "stop" if v == 16; v < 8 }
  rescue
    nil
  end
  begin
    items[begin
      items.insert(-99, 1)
      0
    end] = 999
  rescue
    nil
  end
  begin
    nested["a"].insert(-99, 1)
  rescue
    nil
  end
  begin
    nested["a"][99] = 1
  rescue
    nil
  end
  begin
    nested["a"].delete_if { |v| raise "stop" if v == 16; v < 8 }
  rescue
    nil
  end
  d = make_deep()
  msg = begin
    deep_arr[0].push(d)
    "ok"
  rescue LimitError => e
    e.message
  end
  [items, nested.fetch("a"), msg, deep_arr.fetch(0)]
end

def run_ensure -> array<int>
  begin
    items.insert(-99, 1)
  ensure
    record_arr(items)
  end
end
"#,
            )
            .unwrap();
        let make_opts = || CallOptions {
            globals: [
                (
                    "items".to_owned(),
                    Value::array((0..32).map(Value::int).collect()),
                ),
                (
                    "nested".to_owned(),
                    Value::hash(vec![(
                        b"a".to_vec(),
                        Value::array((0..32).map(Value::int).collect()),
                    )]),
                ),
                (
                    "deep_arr".to_owned(),
                    Value::array(vec![Value::array((1..=5).map(Value::int).collect())]),
                ),
            ]
            .into(),
            ..CallOptions::default()
        };
        let output = script.call("run", &[], make_opts()).unwrap();
        let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                expected_32,
                expected_32,
                "value nesting too deep",
                [1, 2, 3, 4, 5]
            ])
        );
        let err = script.call("run_ensure", &[], make_opts()).unwrap_err();
        assert!(err.message.contains("insert"), "{err}");
        assert_eq!(*recorded.lock().unwrap(), vec![(32, 0, 31)]);
    }

    // 2. Root::Field (module class variables @@items / @@nested).
    {
        let mut deep = Value::int(1);
        for _ in 0..9999 {
            deep = Value::array(vec![deep]);
        }
        let mut engine = Engine::new();
        engine.register("make_deep", move |ctx, _| ctx.import(&deep));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let captured = recorded.clone();
        engine.register("record_arr", move |_, args| {
            let items = args[0].as_array().unwrap();
            captured.lock().unwrap().push((
                items.len(),
                items.first().and_then(Value::as_int).unwrap(),
                items.last().and_then(Value::as_int).unwrap(),
            ));
            Ok(Value::nil())
        });
        let field_source = r#"
module Store
  @@items: array<int> = (0...32).to_a
  @@nested: hash<string, array<int>> = { a: (0...32).to_a }
  @@deep: array<array<any>> = [[1, 2, 3, 4, 5]]
  def self.run -> array<any>
    begin
      @@items.insert(-99, 1)
    rescue
      nil
    end
    begin
      @@items.delete_if { |v| raise "stop" if v == 16; v < 8 }
    rescue
      nil
    end
    begin
      @@items[begin
        @@items.insert(-99, 1)
        0
      end] = 999
    rescue
      nil
    end
    begin
      @@nested["a"].insert(-99, 1)
    rescue
      nil
    end
    begin
      @@nested["a"][99] = 1
    rescue
      nil
    end
    begin
      @@nested["a"].delete_if { |v| raise "stop" if v == 16; v < 8 }
    rescue
      nil
    end
    d = make_deep()
    msg = begin
      @@deep[0].push(d)
      "ok"
    rescue LimitError => e
      e.message
    end
    [@@items, @@nested.fetch("a"), msg, @@deep.fetch(0)]
  end
  def self.run_ensure
    begin
      @@nested["a"].insert(-99, 1)
    ensure
      record_arr(@@nested.fetch("a"))
    end
  end
end

def run_field -> array<any>
  Store.run
end

def run_field_ensure
  Store.run_ensure
end
"#;
        let script = engine.compile(field_source).unwrap();
        let output = script
            .call("run_field", &[], CallOptions::default())
            .unwrap();
        let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                expected_32,
                expected_32,
                "value nesting too deep",
                [1, 2, 3, 4, 5]
            ])
        );
        let err = script
            .call("run_field_ensure", &[], CallOptions::default())
            .unwrap_err();
        assert!(err.message.contains("insert"), "{err}");
        assert_eq!(*recorded.lock().unwrap(), vec![(32, 0, 31)]);
    }

    // 3. Root::Object (instance variables, including instances, depth limits,
    //    and ivar type guard failure).
    {
        let mut deep = Value::int(1);
        for _ in 0..9999 {
            deep = Value::array(vec![deep]);
        }
        let mut engine = Engine::new();
        engine.register("make_deep", move |ctx, _| ctx.import(&deep));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let captured = recorded.clone();
        engine.register("record_arr", move |_, args| {
            let items = args[0].as_array().unwrap();
            captured.lock().unwrap().push((
                items.len(),
                items.first().and_then(Value::as_int).unwrap(),
                items.last().and_then(Value::as_int).unwrap(),
            ));
            Ok(Value::nil())
        });
        let object_source = r#"
class Tag
  getter n: int
  def initialize(n: int)
    @n = n
  end
end
class Box
  getter items: array<int>
  getter nested: hash<string, array<int>>
  getter deep_arr: array<array<any>>
  getter mixed: array<any>
  def initialize
    @items = (0...32).to_a
    @nested = { a: (0...32).to_a }
    @deep_arr = [[1, 2, 3, 4, 5]]
    @mixed = (0...32).to_a
  end
  def run -> array<any>
    begin
      @items.insert(-99, 1)
    rescue
      nil
    end
    begin
      @items.delete_if { |v| raise "stop" if v == 16; v < 8 }
    rescue
      nil
    end
    begin
      @items[begin
        @items.insert(-99, 1)
        0
      end] = 999
    rescue
      nil
    end
    begin
      @nested["a"].insert(-99, 1)
    rescue
      nil
    end
    begin
      @nested["a"][99] = 1
    rescue
      nil
    end
    begin
      @nested["a"].delete_if { |v| raise "stop" if v == 16; v < 8 }
    rescue
      nil
    end
    d = make_deep()
    msg = begin
      @deep_arr[0].push(d)
      "ok"
    rescue LimitError => e
      e.message
    end
    begin
      @mixed << Tag.new(99)
      @mixed.insert(-99, Tag.new(1))
    rescue
      nil
    end
    [@items, @nested.fetch("a"), msg, @deep_arr.fetch(0), @mixed.length, @mixed.fetch(32).as(Tag).n]
  end
  def run_ensure
    begin
      @items.insert(-99, 1)
    ensure
      record_arr(@items)
    end
  end
end
def run_main -> array<any>
  Box.new.run
end
def run_main_ensure
  Box.new.run_ensure
end
"#;
        let script = engine.compile(object_source).unwrap();
        let output = script
            .call("run_main", &[], CallOptions::default())
            .unwrap();
        let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                expected_32,
                expected_32,
                "value nesting too deep",
                [1, 2, 3, 4, 5],
                33,
                99
            ])
        );
        let err = script
            .call("run_main_ensure", &[], CallOptions::default())
            .unwrap_err();
        assert!(err.message.contains("insert"), "{err}");
        assert_eq!(*recorded.lock().unwrap(), vec![(32, 0, 31)]);

        // Runtime ivar guard active (`set_keep_type_checks(true)` -> proven_ivars cleared):
        // keeps guard active and preserves pre-error container across begin..rescue.
        let mut guarded_engine = Engine::new();
        guarded_engine.set_keep_type_checks(true);
        let guard_script = guarded_engine
            .compile(
                r#"
class TypedBox
  getter items: array<int>
  def initialize
    @items = (0...16).to_a
  end
  def run_guarded -> array<int>
    begin
      @items.insert(-99, 1)
    rescue
      nil
    end
    @items.push(16)
    @items
  end
end
def run_guarded_box -> array<int>
  TypedBox.new.run_guarded
end
"#,
            )
            .unwrap();
        let out = guard_script
            .call("run_guarded_box", &[], CallOptions::default())
            .unwrap();
        let encoded = stringify_json(&out.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(parsed, serde_json::json!((0..17).collect::<Vec<_>>()));
    }

    // 4. Root::Environment (required file top-level bindings).
    {
        let mut deep = Value::int(1);
        for _ in 0..9999 {
            deep = Value::array(vec![deep]);
        }
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            "env_full.vibe".to_owned(),
            r#"
items: array<int> = (0...32).to_a
nested: hash<string, array<int>> = { a: (0...32).to_a }
deep_arr: array<array<any>> = [[1, 2, 3, 4, 5]]
def run -> array<any>
  begin
    items.insert(-99, 1)
  rescue
    nil
  end
  begin
    items.delete_if { |v| raise "stop" if v == 16; v < 8 }
  rescue
    nil
  end
  begin
    items[begin
      items.insert(-99, 1)
      0
    end] = 999
  rescue
    nil
  end
  begin
    nested["a"].insert(-99, 1)
  rescue
    nil
  end
  begin
    nested["a"][99] = 1
  rescue
    nil
  end
  begin
    nested["a"].delete_if { |v| raise "stop" if v == 16; v < 8 }
  rescue
    nil
  end
  d = make_deep()
  msg = begin
    deep_arr[0].push(d)
    "ok"
  rescue LimitError => e
    e.message
  end
  [items, nested.fetch("a"), msg, deep_arr.fetch(0)]
end
def run_ensure
  begin
    nested["a"].insert(-99, 1)
  ensure
    record_arr(nested.fetch("a"))
  end
end
"#
            .to_owned(),
        );
        let mut engine = Engine::new();
        engine.register("make_deep", move |ctx, _| ctx.import(&deep));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let captured = recorded.clone();
        engine.register("record_arr", move |_, args| {
            let items = args[0].as_array().unwrap();
            captured.lock().unwrap().push((
                items.len(),
                items.first().and_then(Value::as_int).unwrap(),
                items.last().and_then(Value::as_int).unwrap(),
            ));
            Ok(Value::nil())
        });
        engine.set_module_sources(files).unwrap();
        let output = engine
            .compile("m = require(\"env_full\")\nm.run")
            .unwrap()
            .run(CallOptions::default())
            .unwrap();
        let encoded = stringify_json(&output.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                expected_32,
                expected_32,
                "value nesting too deep",
                [1, 2, 3, 4, 5]
            ])
        );
        let err = engine
            .compile("m = require(\"env_full\")\nm.run_ensure")
            .unwrap()
            .run(CallOptions::default())
            .unwrap_err();
        assert!(err.message.contains("insert"), "{err}");
        assert_eq!(*recorded.lock().unwrap(), vec![(32, 0, 31)]);
    }
}
