#[path = "../examples/footprint/allocations.rs"]
mod allocations;
#[path = "../examples/footprint/programs.rs"]
mod programs;

use std::hint::black_box;
use vibescript::{CallOptions, Engine, Limits, Value};

#[global_allocator]
static ALLOCATOR: allocations::Counting = allocations::Counting;

// The allocator counts every thread, including the harness's own as it
// reports a finished test, so each measure runs from this one test.
#[test]
fn service_footprint_stays_bounded() {
    let before = allocations::snapshot();
    let mut engine = black_box(Engine::new());
    let after = allocations::snapshot();
    assert!(after[0] - before[0] <= 16, "Engine::new allocation count");
    assert!(
        after[1] - before[1] <= 4096,
        "Engine::new allocation volume"
    );
    engine.set_output_writer(|_, _| Ok(()));
    engine.set_error_writer(|_, _| Ok(()));

    // A cold compile must neither parse the builtin tables nor keep a heap index.
    let before = allocations::snapshot();
    drop(engine.compile(programs::PROGRAMS[0].1).unwrap());
    let after = allocations::snapshot();
    assert!(
        after[0] - before[0] <= 3_000,
        "first compile allocation count"
    );
    let retained = after[2].saturating_sub(before[2]);
    assert!(
        retained <= 16 * 1024,
        "first compile retained {retained} bytes"
    );
    let before = allocations::snapshot();
    let scripts: Vec<_> = programs::PROGRAMS
        .iter()
        .map(|(name, source)| {
            engine
                .compile(source)
                .unwrap_or_else(|error| panic!("{name}: {error}"))
        })
        .collect();
    let retained = allocations::snapshot()[2] - before[2];
    assert!(
        retained <= 100 * 28 * 1024,
        "100 site scripts retain {retained} bytes"
    );
    drop(scripts);

    let script = engine
        .compile("def run(n: int) -> int\n  (\"x\" * n).bytesize\nend\n")
        .unwrap();
    drop(
        script
            .call("run", &[Value::int(1)], CallOptions::default())
            .unwrap(),
    );
    let before = allocations::snapshot();
    drop(
        script
            .call(
                "run",
                &[Value::int(4 * 1024 * 1024)],
                CallOptions::default(),
            )
            .unwrap(),
    );
    for _ in 0..1_000 {
        drop(
            script
                .call("run", &[Value::int(1)], CallOptions::default())
                .unwrap(),
        );
    }
    let after = allocations::snapshot();
    assert!(
        after[2] <= before[2] + 4096,
        "calls retain buffers after a large result is dropped"
    );

    engine.register("check_inline_storage", |ctx, _| {
        for (length, host, runtime) in [
            (0, 0, 0),
            (1, 0, 0),
            (13, 0, 0),
            (14, 0, 0),
            (15, 1, 1),
            (20, 1, 1),
            (21, 1, 1),
            (22, 1, 1),
            (23, 3, 2),
        ] {
            let data = black_box(&[0xff; 23][..length]);
            for constructor in [Value::bytes_from_slice, Value::symbol_from_slice] {
                let before = allocations::snapshot()[0];
                let value = black_box(constructor(data));
                let built = allocations::snapshot()[0];
                let imported = ctx.import(&value)?;
                let copy = black_box(imported.clone());
                assert_eq!(copy.as_bytes(), Some(data));
                drop((value, imported, copy));
                let after = allocations::snapshot()[0];
                assert_eq!(built - before, host);
                assert_eq!(after - built, usize::from(length > 14));
            }
            let before = allocations::snapshot();
            let value = ctx.bytes(data)?;
            let after = allocations::snapshot();
            assert_eq!(value.as_bytes(), Some(data));
            assert_eq!(after[0] - before[0], runtime);
            #[cfg(target_pointer_width = "64")]
            if (15..=22).contains(&length) {
                assert_eq!(after[2] - before[2] + size_of::<Value>(), 64);
            }
            drop(value);
            assert_eq!(allocations::snapshot()[2], before[2]);
        }
        Ok(Value::nil())
    });
    engine
        .compile("check_inline_storage()")
        .unwrap()
        .run(CallOptions::default())
        .unwrap();

    array_writes_grow_linearly(&engine);
    rescued_backtraces_escape_filenames_without_uncharged_copies();
}

fn array_writes_grow_linearly(engine: &Engine) {
    for body in [
        "out.push(i)",
        "out += [i]",
        "out = out + [i]",
        "out << i",
        "if i.even?\n out << i\nelse\n out.push(i)\nend",
    ] {
        check_array_growth(
            engine,
            &format!("out: array<int> = []\n for i in 1..n\n {body}\n end\n out.sum"),
        );
    }
    for body in [
        r#"groups: hash<string, array<int>> = {"k":[]}
           for i in 1..n
             groups["k"] << i
           end
           groups.fetch("k").sum"#,
        "rows = [(0...n).map { |i| 0 }]\n for i in 0...n\n rows[0][i] = i+1\n end\n rows.fetch(0).sum",
        r#"groups: hash<string, array<array<int>>> = {"k":[[]]}
           for i in 1..n
             groups["k"][0] << i
           end
           groups.fetch("k").fetch(0).sum"#,
        "out: array<int> = []\n if n > 0\n for i in 1..n\n out << i\n end\n end\n out.sum",
        "out: array<int> = []\n case n\n when 0\n nil\n else\n begin\n for i in 1..n\n out << i\n end\n end\n end\n out.sum",
        "out: array<int> = []\n for _ in 0...1\n for i in 1..n\n out << i\n end\n end\n out.sum",
        "out: array<int> = []\n 1.times {\n for i in 1..n\n out << i\n end\n }\n out.sum",
        "init: array<int> = []\n (1..n).reduce(init) { |acc, i| acc << i }.sum",
        "init: array<int> = []\n (1..n).reduce(init) { |acc: array<int>, i: int| acc << i }.sum",
    ] {
        check_array_growth(engine, body);
    }
    check_growth(
        engine,
        "def build(n: int) -> array<int>\n out: array<int> = []\n for i in 1..n\n out << i\n end\n out\nend\ndef run(n: int) -> int\n begin\n build(n).sum\n rescue\n 0\n end\nend",
        |n| n * (n + 1) / 2,
    );
    for body in [
        "out: array<int> = []\n begin\n for i in 1..n\n out << i\n end\n rescue\n nil\n end\n out.sum",
        "out: array<int> = []\n begin\n for i in 1..n\n out << i\n end\n ensure\n nil\n end\n out.sum",
        r#"groups: hash<string, array<int>> = {"k":[]}
           begin
             for i in 1..n
               groups["k"] << i
             end
           rescue
             nil
           end
           groups.fetch("k").sum"#,
        r#"groups: hash<string, array<array<int>>> = {"k":[[]]}
           begin
             for i in 1..n
               groups["k"][0] << i
             end
           rescue
             nil
           end
           groups.fetch("k").fetch(0).sum"#,
    ] {
        check_array_growth(engine, body);
    }
    check_nonlocal_root_growth();
    check_growth(
        engine,
        "def run(n: int) -> int\n (1..n).reduce(\"\") { |s, _| s += \"a\" }.length\nend",
        |n| n,
    );
}

fn check_nonlocal_root_growth() {
    let sum_expected = |n: i64| n * (n + 1) / 2;

    // Root::Binding (host-declared globals) under begin..rescue and begin..ensure.
    {
        let mut binding_engine = Engine::new();
        binding_engine.declare_global("out", "array<int>").unwrap();
        binding_engine
            .declare_global("groups", "hash<string, array<int>>")
            .unwrap();
        binding_engine
            .declare_global("deep_groups", "hash<string, array<array<int>>>")
            .unwrap();
        let make_binding_opts = || CallOptions {
            globals: [
                ("out".to_owned(), Value::array(Vec::new())),
                (
                    "groups".to_owned(),
                    Value::hash(vec![(b"k".to_vec(), Value::array(Vec::new()))]),
                ),
                (
                    "deep_groups".to_owned(),
                    Value::hash(vec![(
                        b"k".to_vec(),
                        Value::array(vec![Value::array(Vec::new())]),
                    )]),
                ),
            ]
            .into(),
            ..CallOptions::default()
        };
        for source in [
            "def run(n: int) -> int\n begin\n for i in 1..n\n out << i\n end\n rescue\n nil\n end\n out.sum\nend",
            "def run(n: int) -> int\n begin\n for i in 1..n\n out << i\n end\n ensure\n nil\n end\n out.sum\nend",
            "def run(n: int) -> int\n begin\n for i in 1..n\n groups[\"k\"] << i\n end\n rescue\n nil\n end\n groups.fetch(\"k\").sum\nend",
            "def run(n: int) -> int\n begin\n for i in 1..n\n deep_groups[\"k\"][0] << i\n end\n rescue\n nil\n end\n deep_groups.fetch(\"k\").fetch(0).sum\nend",
        ] {
            check_growth_with(
                &binding_engine,
                source,
                make_binding_opts,
                sum_expected,
                true,
            );
        }
    }

    // Root::Field (module class variables) under begin..rescue and begin..ensure.
    let field_engine = Engine::new();
    for source in [
        "module Store\n @@out: array<int> = []\n def self.run(n: int) -> int\n begin\n for i in 1..n\n @@out << i\n end\n rescue\n nil\n end\n @@out.sum\n end\nend\ndef run(n: int) -> int\n Store.run(n)\nend",
        "module Store\n @@out: array<int> = []\n def self.run(n: int) -> int\n begin\n for i in 1..n\n @@out << i\n end\n ensure\n nil\n end\n @@out.sum\n end\nend\ndef run(n: int) -> int\n Store.run(n)\nend",
        "module Store\n @@groups: hash<string, array<int>> = {\"k\":[]}\n def self.run(n: int) -> int\n begin\n for i in 1..n\n @@groups[\"k\"] << i\n end\n rescue\n nil\n end\n @@groups.fetch(\"k\").sum\n end\nend\ndef run(n: int) -> int\n Store.run(n)\nend",
        "module Store\n @@groups: hash<string, array<array<int>>> = {\"k\":[[]]}\n def self.run(n: int) -> int\n begin\n for i in 1..n\n @@groups[\"k\"][0] << i\n end\n rescue\n nil\n end\n @@groups.fetch(\"k\").fetch(0).sum\n end\nend\ndef run(n: int) -> int\n Store.run(n)\nend",
    ] {
        check_growth(&field_engine, source, sum_expected);
    }

    // Root::Object (instance variables): bytes grow linearly; Data::map read walk
    // is tracked separately in VIBE-284 (so raise the step cap for N=2048).
    let object_options = || CallOptions {
        limits: Limits {
            steps: Some(10_000_000),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let object_engine = Engine::new();
    for source in [
        "class Box\n @out: array<int>\n def initialize\n @out = []\n end\n def run(n: int) -> int\n begin\n for i in 1..n\n @out << i\n end\n rescue\n nil\n end\n @out.sum\n end\nend\ndef run(n: int) -> int\n Box.new.run(n)\nend",
        "class Box\n @out: array<int>\n def initialize\n @out = []\n end\n def run(n: int) -> int\n begin\n for i in 1..n\n @out << i\n end\n ensure\n nil\n end\n @out.sum\n end\nend\ndef run(n: int) -> int\n Box.new.run(n)\nend",
        "class Box\n @groups: hash<string, array<int>>\n def initialize\n @groups = {\"k\":[]}\n end\n def run(n: int) -> int\n begin\n for i in 1..n\n @groups[\"k\"] << i\n end\n rescue\n nil\n end\n @groups.fetch(\"k\").sum\n end\nend\ndef run(n: int) -> int\n Box.new.run(n)\nend",
        "class Box\n @groups: hash<string, array<array<int>>>\n def initialize\n @groups = {\"k\":[[]]}\n end\n def run(n: int) -> int\n begin\n for i in 1..n\n @groups[\"k\"][0] << i\n end\n rescue\n nil\n end\n @groups.fetch(\"k\").fetch(0).sum\n end\nend\ndef run(n: int) -> int\n Box.new.run(n)\nend",
    ] {
        check_growth_with(&object_engine, source, object_options, sum_expected, false);
    }

    // Root::Environment (required file top-level bindings): bytes grow linearly;
    // Data::map read walk is tracked separately in VIBE-284.
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "env_growth.vibe".to_owned(),
        r#"
out: array<int> = []
groups: hash<string, array<int>> = {"k":[]}
deep_groups: hash<string, array<array<int>>> = {"k":[[]]}
def run_rescue(n: int) -> int
  begin
    for i in 1..n
      out << i
    end
  rescue
    nil
  end
  out.sum
end
def run_ensure(n: int) -> int
  begin
    for i in 1..n
      out << i
    end
  ensure
    nil
  end
  out.sum
end
def run_nested(n: int) -> int
  begin
    for i in 1..n
      groups["k"] << i
    end
  rescue
    nil
  end
  groups.fetch("k").sum
end
def run_deep(n: int) -> int
  begin
    for i in 1..n
      deep_groups["k"][0] << i
    end
  rescue
    nil
  end
  deep_groups.fetch("k").fetch(0).sum
end
"#
        .to_owned(),
    );
    let mut env_engine = Engine::new();
    env_engine.set_module_sources(files).unwrap();
    for method in ["run_rescue", "run_ensure", "run_nested", "run_deep"] {
        let source =
            format!("def run(n: int) -> int\n m = require(\"env_growth\")\n m.{method}(n)\nend");
        check_growth_with(&env_engine, &source, object_options, sum_expected, false);
    }
}

fn check_array_growth(engine: &Engine, body: &str) {
    check_growth(
        engine,
        &format!("def run(n: int) -> int\n {body}\nend"),
        |n| n * (n + 1) / 2,
    );
}

fn check_growth(engine: &Engine, source: &str, expected: impl Fn(i64) -> i64) {
    check_growth_with(engine, source, CallOptions::default, expected, true);
}

fn check_growth_with(
    engine: &Engine,
    source: &str,
    options: impl Fn() -> CallOptions,
    expected: impl Fn(i64) -> i64,
    check_steps: bool,
) {
    let script = engine.compile(source).unwrap();
    let measure = |n: i64| {
        let opts = options();
        let before = allocations::snapshot();
        let result = script.call("run", &[Value::int(n)], opts).unwrap();
        let bytes = allocations::snapshot()[1] - before[1];
        assert_eq!(result.value.as_int(), Some(expected(n)), "{source}");
        (bytes, result.stats.steps)
    };
    let (bytes, steps) = measure(1024);
    let (twice_bytes, twice_steps) = measure(2048);
    assert!(
        twice_bytes <= 3 * bytes,
        "{source}: {bytes} -> {twice_bytes} bytes"
    );
    if check_steps {
        assert!(
            twice_steps <= 3 * steps,
            "{source}: {steps} -> {twice_steps} steps"
        );
    }
}

fn rescued_backtraces_escape_filenames_without_uncharged_copies() {
    // Each bell prints as `\u{7}`, as wide as five plain letters, so both
    // names render the same number of bytes.
    let escaped = format!("{}.vibe", "\x07".repeat(16 * 1024));
    let plain = format!("{}.vibe", "a".repeat(5 * 16 * 1024));
    let mut sources = std::collections::BTreeMap::new();
    for name in [&escaped, &plain] {
        sources.insert(name.clone(), "def fail\n  1 % 0\nend\n".to_owned());
    }
    let mut engine = Engine::new();
    engine.set_module_sources(sources).unwrap();
    let measure = |name: &str| {
        let name = name.trim_end_matches(".vibe").replace('\x07', "\\a");
        let script = engine
            .compile(&format!(
                "m = require(\"{name}\")\nbegin\n  m.fail\nrescue => e\n  e.backtrace.fetch(0).bytesize\nend\n"
            ))
            .unwrap();
        let first = script.run(CallOptions::default()).unwrap();
        let before = allocations::snapshot();
        let output = script.run(CallOptions::default()).unwrap();
        let bytes = allocations::snapshot()[1] - before[1];
        assert_eq!(output.value.as_int(), first.value.as_int());
        (first.value.as_int().unwrap(), bytes)
    };
    let (escaped_size, escaped_bytes) = measure(&escaped);
    let (plain_size, plain_bytes) = measure(&plain);
    assert_eq!(escaped_size, plain_size);
    assert!(
        escaped_bytes <= plain_bytes + 16 * 1024,
        "escaping allocated {escaped_bytes} bytes against {plain_bytes}"
    );
}
