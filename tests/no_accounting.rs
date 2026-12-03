use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use vibescript::{
    CallOptions, CancellationToken, CompileBudget, Engine, ErrorKind, Limits, Value, parse_json,
    stringify_json,
};

fn unlimited(accounting: bool) -> CallOptions {
    CallOptions {
        limits: Limits {
            steps: None,
            memory_bytes: None,
            recursion: 256,
        },
        accounting,
        ..CallOptions::default()
    }
}

fn json_of(value: &Value) -> String {
    let encoded = stringify_json(value, CallOptions::default()).unwrap().value;
    String::from_utf8(encoded.as_bytes().unwrap().to_vec()).unwrap()
}

#[test]
fn identical_results_and_zero_counters_when_accounting_is_disabled() {
    let engine = Engine::new();
    let programs: &[(&str, &str)] = &[
        (
            "aoc_style_submarine",
            r##"
def run -> int
  aim = 0
  horiz = 0
  depth = 0
  i = 0
  while i < 1057
    op = i % 3
    x = (i % 9) + 1
    if op == 0
      horiz += x
      depth += aim * x
    elsif op == 1
      aim += x
    else
      aim -= x
    end
    i += 1
  end
  horiz * depth
end
"##,
        ),
        (
            "strings_and_inplace_append",
            r##"
def run -> string
  out = ""
  i = 0
  while i < 80
    out = out + "item-" + i.to_s + ";"
    i += 1
  end
  "#{out.length}:#{out[0, 18]}"
end
"##,
        ),
        (
            "collections_records_json_and_regex",
            r##"
def run -> string
  rows = (1..40).map { |i| { name: "row_#{i}", price: i * 17, active: i % 3 != 0 } }
  kept = rows.select { |r| r["active"] }
  encoded = JSON.stringify(kept)
  decoded = JSON.parse_as(encoded, array<{ name: string, price: int, active: bool }>)
  total = 0
  decoded.each { |item| total += item["price"] }
  matches = "alpha-12 beta-34 gamma-56".scan(/[a-z]+-\d+/)
  "#{total}:#{matches.length}:#{matches.join(",")}"
end
"##,
        ),
        (
            "rescued_and_reraised_errors",
            r##"
def run -> string
  caught = ""
  begin
    begin
      raise "boom"
    rescue => err
      caught = err.message
      raise
    end
  rescue => err2
    caught + "|" + err2.message
  end
end
"##,
        ),
        (
            "classes_and_closures",
            r##"
class Accumulator
  @total: int

  def initialize(start: int)
    @total = start
  end

  def add(delta: int) -> int
    @total += delta
    @total
  end
end

def run -> int
  acc = Accumulator.new(10)
  sum = 0
  [1, 2, 3, 4, 5].each { |n| sum = acc.add(n * n) }
  sum
end
"##,
        ),
    ];

    for &(label, source) in programs {
        let script = engine.compile(source).unwrap();
        let tracked = script.call("run", &[], unlimited(true)).unwrap();
        let untracked = script.call("run", &[], unlimited(false)).unwrap();
        assert_eq!(
            json_of(&tracked.value),
            json_of(&untracked.value),
            "{label}"
        );
        assert!(tracked.stats.steps > 0, "{label} should count steps");
        assert!(
            tracked.stats.peak_memory_bytes > 0,
            "{label} should count tracked peak bytes"
        );
        assert_eq!(untracked.stats.steps, 0, "{label}");
        assert_eq!(untracked.stats.peak_memory_bytes, 0, "{label}");
        assert_eq!(untracked.stats.retained_memory_bytes, 0, "{label}");

        let (value, stats) = script.call_with_stats("run", &[], unlimited(false));
        assert_eq!(
            json_of(&value.unwrap()),
            json_of(&tracked.value),
            "{label} call_with_stats"
        );
        assert_eq!(stats.steps, 0, "{label} call_with_stats");
        assert_eq!(stats.peak_memory_bytes, 0, "{label} call_with_stats");
        assert_eq!(stats.retained_memory_bytes, 0, "{label} call_with_stats");
    }

    // Top-level run_bindings and host JSON helpers match too.
    let top = engine
        .compile("a = [1, 2, 3]\nb = a.map { |x| x * 2 }\nb")
        .unwrap();
    let (tracked_out, tracked_bindings) = top.run_bindings(unlimited(true)).unwrap();
    let (untracked_out, untracked_bindings) = top.run_bindings(unlimited(false)).unwrap();
    assert_eq!(json_of(&tracked_out.value), json_of(&untracked_out.value));
    let tracked_json: BTreeMap<_, _> = tracked_bindings
        .iter()
        .map(|(k, v)| (k.clone(), json_of(v)))
        .collect();
    let untracked_json: BTreeMap<_, _> = untracked_bindings
        .iter()
        .map(|(k, v)| (k.clone(), json_of(v)))
        .collect();
    assert_eq!(tracked_json, untracked_json);
    assert_eq!(untracked_out.stats.steps, 0);
    assert_eq!(untracked_out.stats.peak_memory_bytes, 0);
    assert_eq!(untracked_out.stats.retained_memory_bytes, 0);

    let raw = br#"{"users":[{"id":1,"name":"ada"},{"id":2,"name":"grace"}]}"#;
    let parsed_tracked = parse_json(raw, unlimited(true)).unwrap();
    let parsed_untracked = parse_json(raw, unlimited(false)).unwrap();
    assert_eq!(
        json_of(&parsed_tracked.value),
        json_of(&parsed_untracked.value)
    );
    assert!(parsed_tracked.stats.steps > 0);
    assert!(parsed_tracked.stats.peak_memory_bytes > 0);
    assert_eq!(parsed_untracked.stats.steps, 0);
    assert_eq!(parsed_untracked.stats.peak_memory_bytes, 0);
    assert_eq!(parsed_untracked.stats.retained_memory_bytes, 0);

    let encoded_tracked = stringify_json(&parsed_tracked.value, unlimited(true)).unwrap();
    let encoded_untracked = stringify_json(&parsed_untracked.value, unlimited(false)).unwrap();
    assert_eq!(
        encoded_tracked.value.as_bytes(),
        encoded_untracked.value.as_bytes()
    );
    assert_eq!(encoded_untracked.stats.steps, 0);
    assert_eq!(encoded_untracked.stats.peak_memory_bytes, 0);
    assert_eq!(encoded_untracked.stats.retained_memory_bytes, 0);

    let mut budget = CompileBudget::new(&unlimited(false));
    let _ = budget
        .compile(&engine, "def f(x: int) -> int\n  x + 1\nend")
        .unwrap();
    let _ = budget.declaration_names("def g -> int; 1; end").unwrap();
    let _ = budget
        .type_check(&engine, "def h(n: int) -> int; n * 2; end")
        .unwrap();
    assert_eq!(budget.stats().steps, 0);
    assert_eq!(budget.stats().peak_memory_bytes, 0);
    assert_eq!(budget.stats().retained_memory_bytes, 0);
}

#[test]
fn rejects_disabling_accounting_with_finite_step_or_memory_quotas() {
    let engine = Engine::new();
    let script = engine.compile("def run -> int\n  1 + 1\nend").unwrap();

    let invalid_cases = [
        CallOptions {
            accounting: false,
            ..CallOptions::default()
        },
        CallOptions {
            limits: Limits {
                steps: Some(1_000),
                memory_bytes: None,
                recursion: 256,
            },
            accounting: false,
            ..CallOptions::default()
        },
        CallOptions {
            limits: Limits {
                steps: None,
                memory_bytes: Some(1 << 20),
                recursion: 256,
            },
            accounting: false,
            ..CallOptions::default()
        },
    ];

    for options in invalid_cases {
        let err = script.call("run", &[], options.clone()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);
        assert!(err.message.contains("accounting"), "{}", err.message);

        let err = script.run(options.clone()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        let (result, stats) = script.call_with_stats("run", &[], options.clone());
        assert_eq!(result.unwrap_err().kind, ErrorKind::Argument);
        assert_eq!(stats.steps, 0);
        assert_eq!(stats.peak_memory_bytes, 0);

        let err = script.run_bindings(options.clone()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        let err = parse_json(b"1", options.clone()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        let err = stringify_json(&Value::int(1), options.clone()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Argument);

        let err = engine
            .compile_with_options("1 + 1", &options)
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::Argument);

        let mut budget = CompileBudget::new(&options);
        assert_eq!(
            budget.declaration_names("def f; 1; end").unwrap_err().kind,
            ErrorKind::Argument
        );
        assert_eq!(
            budget.type_check(&engine, "1 + 1").unwrap_err().kind,
            ErrorKind::Argument
        );
    }
}

#[test]
fn preserves_recursion_limit_cancellation_deadline_and_fixed_guards() {
    let engine = Engine::new();

    // Recursion limit still fires.
    let recursive = engine
        .compile("def down(n: int) -> int\n  down(n + 1)\nend\n")
        .unwrap();
    let mut rec_opts = unlimited(false);
    rec_opts.limits.recursion = 6;
    let (result, stats) = recursive.call_with_stats("down", &[Value::int(0)], rec_opts);
    let err = result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Recursion);
    assert_eq!(stats.steps, 0);
    assert_eq!(stats.peak_memory_bytes, 0);

    // Already-expired deadline stops immediately.
    let endless = engine
        .compile("def run\n  while true\n  end\nend\n")
        .unwrap();
    let mut expired = unlimited(false);
    expired.deadline = Some(Instant::now());
    let err = endless.call("run", &[], expired).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Deadline);

    // Live deadline interrupts an infinite loop.
    let mut live_deadline = unlimited(false);
    live_deadline.deadline = Some(Instant::now() + Duration::from_millis(25));
    let (result, stats) = endless.call_with_stats("run", &[], live_deadline);
    assert_eq!(result.unwrap_err().kind, ErrorKind::Deadline);
    assert_eq!(stats.steps, 0);
    assert_eq!(stats.peak_memory_bytes, 0);

    // Already-cancelled token stops immediately (including on single-threaded WASI).
    let precancelled = CancellationToken::new();
    precancelled.cancel();
    let mut precancel_opts = unlimited(false);
    precancel_opts.cancellation = precancelled;
    let (result, stats) = endless.call_with_stats("run", &[], precancel_opts);
    assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(stats.steps, 0);
    assert_eq!(stats.peak_memory_bytes, 0);

    // Cooperative cancellation interrupts an infinite loop from another thread.
    #[cfg(not(target_os = "wasi"))]
    {
        let token = CancellationToken::new();
        let cancel = token.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            cancel.cancel();
        });
        let mut cancel_opts = unlimited(false);
        cancel_opts.cancellation = token;
        let (result, stats) = endless.call_with_stats("run", &[], cancel_opts);
        handle.join().unwrap();
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        assert_eq!(stats.steps, 0);
        assert_eq!(stats.peak_memory_bytes, 0);
    }

    // Fixed language guards (e.g. 1 MiB JSON.parse input limit) still enforce.
    let oversized = engine
        .compile("def run(s: string) -> any\n  JSON.parse(s)\nend\n")
        .unwrap();
    let big = Value::bytes(vec![b' '; (1 << 20) + 1]);
    let (result, stats) = oversized.call_with_stats("run", &[big], unlimited(false));
    let err = result.unwrap_err();
    assert_eq!(err.kind, ErrorKind::OutputLimit);
    assert_eq!(stats.steps, 0);
    assert_eq!(stats.peak_memory_bytes, 0);
}

#[test]
fn preserves_allocation_ownership_and_host_value_isolation() {
    let mut engine = Engine::new();
    engine.declare_global("shared", "array<int>").unwrap();
    let script = engine
        .compile(
            r#"
def run(arg: array<int>) -> array<int>
  arg.push(99)
  shared.push(77)
  local = [1, 2]
  alias = local
  alias.push(3)
  [arg.length, shared.length, local.length, alias.length]
end
"#,
        )
        .unwrap();

    let host_arg = parse_json(b"[10, 20]", CallOptions::default())
        .unwrap()
        .value;
    let host_global = parse_json(b"[1, 2, 3]", CallOptions::default())
        .unwrap()
        .value;

    let mut globals = BTreeMap::new();
    globals.insert("shared".to_owned(), host_global.clone());
    let mut tracked_opts = unlimited(true);
    tracked_opts.globals = globals.clone();
    let tracked = script
        .call("run", std::slice::from_ref(&host_arg), tracked_opts)
        .unwrap();

    let mut opts = unlimited(false);
    opts.globals = globals;

    let outcome = script
        .call("run", std::slice::from_ref(&host_arg), opts)
        .unwrap();
    assert_eq!(json_of(&outcome.value), "[3,4,2,3]");
    assert_eq!(json_of(&outcome.value), json_of(&tracked.value));
    assert_eq!(outcome.stats.steps, 0);
    assert_eq!(outcome.stats.peak_memory_bytes, 0);
    assert_eq!(outcome.stats.retained_memory_bytes, 0);

    // Host inputs were not mutated.
    assert_eq!(json_of(&host_arg), "[10,20]");
    assert_eq!(json_of(&host_global), "[1,2,3]");
}

#[cfg(feature = "tokio")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_runner_respects_no_accounting_and_rejects_finite_quotas() {
    let engine = Engine::new();
    let script = engine
        .compile("def run(n: int) -> int\n  i = 0\n  s = 0\n  while i < n\n    s += i\n    i += 1\n  end\n  s\nend\n")
        .unwrap();
    let runner = vibescript::asynchronous::Runner::new(1).unwrap();

    let tracked = runner
        .call(
            script.clone(),
            "run".into(),
            vec![Value::int(200)],
            unlimited(true),
        )
        .await
        .unwrap();
    let untracked = runner
        .call(
            script.clone(),
            "run".into(),
            vec![Value::int(200)],
            unlimited(false),
        )
        .await
        .unwrap();
    assert_eq!(tracked.value.as_int(), untracked.value.as_int());
    assert_eq!(untracked.stats.steps, 0);
    assert_eq!(untracked.stats.peak_memory_bytes, 0);
    assert_eq!(untracked.stats.retained_memory_bytes, 0);

    let invalid = CallOptions {
        accounting: false,
        ..CallOptions::default()
    };
    let err = runner
        .call(script, "run".into(), vec![Value::int(10)], invalid)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Argument);
}
