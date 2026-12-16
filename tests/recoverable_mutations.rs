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
fn compound_plus_equals_failure_leaves_old_value_readable() {
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "file_targets.vibe".to_owned(),
        r##"
file_str = "file-init-" + ("a" * 30)
file_concat = "file-cat-" + ("b" * 30)
file_interp = "file-int-" + ("c" * 30)
file_bal = money("1.00 USD")
def boom -> string
  raise "boom"
end
class Boxed
  @@cvar: string = "cvar-init-" + ("d" * 30)
  @@cbal: money = money("2.00 USD")
  def self.fail_cvar -> any
    @@cbal += money("0.50 EUR")
  end
  def self.cvar_cents -> int
    @@cbal.cents
  end
  def self.grow_cvar -> int
    @@cvar += "!"
    @@cvar.length
  end
end
def fail_file_plus -> any
  file_bal += money("0.50 EUR")
end
def fail_file_cvar -> any
  Boxed.fail_cvar
end
def fail_file_concat -> any
  file_concat = file_concat.concat(boom)
end
def fail_file_interp -> any
  file_interp = "#{file_interp}#{boom}"
end
def grow_file -> array<int>
  file_str += "!"
  file_concat = file_concat.concat("!")
  file_interp = "#{file_interp}!"
  [file_str.length, file_concat.length, file_interp.length, Boxed.grow_cvar]
end
def state -> array<int>
  [file_str.length, file_concat.length, file_interp.length, file_bal.cents, Boxed.cvar_cents]
end
"##
        .to_owned(),
    );

    let mut engine = Engine::new();
    engine.set_module_sources(files).unwrap();
    engine.declare_global("host_bal", "money").unwrap();
    engine.declare_global("host_buf", "string").unwrap();
    engine.declare_global("rec", "{ buf: money }").unwrap();

    let source = r##"
def interp_boom -> string
  raise "interp-boom"
end

class Holder
  getter bal: money
  getter proven: string
  def initialize
    @bal = money("3.00 USD")
    @proven = "ivar-p-" + ("p" * 30)
  end
  def fail_ivar -> any
    @bal += money("0.50 EUR")
  end
  def grow_ivar -> int
    @proven += "!"
    @proven.length
  end
end

class Cell
  getter v: money
  def initialize
    @v = money("8.50 USD")
  end
  def v=(val: money) -> money
    @v = val
  end
end

m = require("file_targets")
h = { bal: money("4.00 USD") }
hbuf = { buf: "hash-init-" + ("h" * 30) }
a: [money] = [money("5.00 USD")]
nested: { row: [money] } = { row: [money("6.00 USD")] }
cell = Cell.new
s_cat = "cat-init-" + ("c" * 30)
s_int = "int-init-" + ("i" * 30)
holder = Holder.new

saved_hash = h
saved_hash_fail = begin
  h["bal"] += money("0.50 EUR")
  0
rescue RuntimeError
  h["bal"].cents
end

ensured_arr = 0
begin
  a[0] += money("0.50 EUR")
rescue RuntimeError
  nil
ensure
  ensured_arr = a[0].cents
end
begin
  nested["row"][0] += money("0.50 EUR")
rescue RuntimeError
  nil
end
begin
  rec["buf"] += money("0.50 EUR")
rescue RuntimeError
  nil
end
begin
  cell.v += money("0.50 EUR")
rescue RuntimeError
  nil
end
begin
  host_bal += money("0.50 EUR")
rescue RuntimeError
  nil
end
begin
  host_buf += interp_boom
rescue RuntimeError
  nil
end
begin
  host_buf += "!"
rescue RuntimeError
  nil
end
begin
  holder.fail_ivar
rescue RuntimeError
  nil
end
begin
  m.fail_file_plus
rescue RuntimeError
  nil
end
begin
  m.fail_file_cvar
rescue RuntimeError
  nil
end
begin
  m.fail_file_concat
rescue RuntimeError
  nil
end
begin
  m.fail_file_interp
rescue RuntimeError
  nil
end
begin
  s_cat = s_cat.concat(interp_boom)
rescue RuntimeError
  nil
end
begin
  s_int = "#{s_int}#{interp_boom}"
rescue RuntimeError
  nil
end
hbuf["buf"] += "!"

[
  saved_hash_fail,
  saved_hash["bal"].cents,
  h["bal"].cents,
  hbuf["buf"].length,
  ensured_arr,
  a[0].cents,
  nested["row"][0].cents,
  rec["buf"].cents,
  cell.v.cents,
  host_bal.cents,
  host_buf.length,
  m.state,
  holder.bal.cents,
  holder.grow_ivar,
  s_cat.length,
  s_int.length,
  m.grow_file
]
"##;

    let options = CallOptions {
        globals: [
            ("host_bal".into(), Value::money(700, "USD").unwrap()),
            (
                "host_buf".into(),
                Value::bytes(
                    b"host-init-"
                        .iter()
                        .copied()
                        .chain([b'r'; 30])
                        .collect::<Vec<_>>(),
                ),
            ),
            (
                "rec".into(),
                Value::object(vec![(b"buf".to_vec(), Value::money(800, "USD").unwrap())]),
            ),
        ]
        .into(),
        ..CallOptions::default()
    };
    let output = engine.compile(source).unwrap().run(options).unwrap();
    let json: serde_json::Value = serde_json::from_slice(
        stringify_json(&output.value, CallOptions::default())
            .unwrap()
            .value
            .as_bytes()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        json,
        serde_json::json!([
            400,
            400,
            400,
            41,
            500,
            500,
            600,
            800,
            850,
            700,
            41,
            [40, 39, 39, 100, 200],
            300,
            38,
            39,
            39,
            [41, 40, 40, 41]
        ])
    );

    // Script LimitError (value nesting overflow) leaves every compound array target intact and readable
    // across rescue and ensure handlers.
    let depth_src = r##"
def make_deep -> array<any>
  x: array<any> = [1]
  i = 0
  while i < 9998
    x = [x]
    i += 1
  end
  x
end
class DeepHolder
  getter box: { arr: array<any> }
  @@cbox: { arr: array<any> } = { arr: [10, 20] }
  def initialize
    @box = { arr: [10, 20] }
  end
  def fail_ivar(deep: array<any>) -> int
    begin
      @box["arr"] += [deep]
      0
    rescue LimitError
      @box["arr"].length
    end
  end
  def self.fail_cvar(deep: array<any>) -> int
    begin
      @@cbox["arr"] += [deep]
      0
    rescue LimitError
      @@cbox["arr"].length
    end
  end
end
def run -> array<int>
  deep = make_deep
  h: { arr: array<any> } = { arr: [1, 2] }
  a: [array<any>] = [[1, 2]]
  nested: [{ arr: array<any> }] = [{ arr: [1, 2] }]
  dh = DeepHolder.new
  s1 = begin
    h["arr"] += [deep]
    0
  rescue LimitError
    h["arr"].length
  end
  s2 = 0
  begin
    a[0] += [deep]
  rescue LimitError
    nil
  ensure
    s2 = a[0].length
  end
  s3 = begin
    nested[0]["arr"] += [deep]
    0
  rescue LimitError
    nested[0]["arr"].length
  end
  [s1, s2, s3, dh.fail_ivar(deep), DeepHolder.fail_cvar(deep)]
end
"##;
    let depth_out = Engine::new()
        .compile(depth_src)
        .unwrap()
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(
        depth_out
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_int().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 2, 2, 2, 2]
    );
}

#[test]
fn file_binding_chained_addition_defers_publication_until_rhs_succeeds() {
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "chained_mod.vibe".to_owned(),
        r##"
s = "old"
t = "old"
u = "fresh"
def read_s -> string
  s
end
def read_t -> string
  t
end
def boom_tail -> string
  raise "tail-boom"
end
t = t + "x" + read_t
def top_t -> string
  t
end
def concat_read -> string
  s = s + "x" + read_s
end
def fail_tail -> string
  u = u + "x" + boom_tail
end
def u_val -> string
  u
end
"##
        .to_owned(),
    );

    let mut engine = Engine::new();
    engine.set_module_sources(files).unwrap();
    let script = engine
        .compile(
            r##"
m = require("chained_mod")
first = m.concat_read
after_fail = begin
  m.fail_tail
rescue RuntimeError
  m.u_val
end
[m.top_t, first, after_fail, m.u_val]
"##,
        )
        .unwrap();
    let out = script.run(CallOptions::default()).unwrap();
    let values = out
        .value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| std::str::from_utf8(v.as_bytes().unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(values, vec!["oldxold", "oldxold", "fresh", "fresh"]);
}

#[test]
fn concat_assignment_handles_unproven_union_and_preserves_target_on_failure() {
    let source = r##"
class Box
  getter text: string
  def initialize(text: string)
    @text = text
  end
  def concat(s: string) -> Box
    if s == "boom"
      raise "box-boom"
    end
    Box.new(@text + s)
  end
end
def boom_arg -> string
  raise "arg-boom"
end
def run(use_box: bool) -> array<any>
  x = if use_box
    Box.new("hi")
  else
    "hi"
  end
  x = x.concat("!")
  err = begin
    x = x.concat(boom_arg)
    "none"
  rescue RuntimeError
    if x.is_type?(:string)
      x
    else
      x.as(Box).text
    end
  end
  [err, if x.is_type?(:string); x; else; x.as(Box).text; end]
end
"##;
    let script = Engine::new().compile(source).unwrap();
    for use_box in [false, true] {
        let out = script
            .call("run", &[Value::boolean(use_box)], CallOptions::default())
            .unwrap();
        let encoded = stringify_json(&out.value, CallOptions::default()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
        assert_eq!(parsed, serde_json::json!(["hi!", "hi!"]));
    }
}

#[test]
fn nested_compound_add_respects_detached_depth_limit_and_restores_under_rescue() {
    let mut deep = Value::int(1);
    for _ in 0..9998 {
        deep = Value::array(vec![deep]);
    }
    let mut engine = Engine::new();
    engine.register("make_deep", move |ctx, _| ctx.import(&deep));
    let output = engine
        .compile(
            r#"
def run -> array<any>
  a: [[array<any>]] = [[[1, 2, 3, 4, 5]]]
  d = make_deep()
  msg = begin
    a[0][0] += [d]
    "ok"
  rescue LimitError => e
    e.message
  end
  [msg, a[0][0]]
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
