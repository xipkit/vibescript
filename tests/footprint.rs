#[path = "../examples/footprint/allocations.rs"]
mod allocations;
#[path = "../examples/footprint/programs.rs"]
mod programs;

use std::hint::black_box;
use vibescript::{CallOptions, Engine, Value};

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
        for length in [0, 1, 13, 14, 15] {
            let data = black_box(&[0xff; 15][..length]);
            for constructor in [Value::bytes_from_slice, Value::symbol_from_slice] {
                let before = allocations::snapshot()[0];
                let value = black_box(constructor(data));
                let built = allocations::snapshot()[0];
                let imported = ctx.import(&value)?;
                let copy = black_box(imported.clone());
                assert_eq!(copy.as_bytes(), Some(data));
                drop((value, imported, copy));
                let after = allocations::snapshot()[0];
                assert_eq!(built - before, if length <= 14 { 0 } else { 3 });
                assert_eq!(after - built, usize::from(length > 14));
            }
            let before = allocations::snapshot()[0];
            let value = ctx.bytes(data)?;
            assert_eq!(value.as_bytes(), Some(data));
            drop(value);
            assert_eq!(
                allocations::snapshot()[0] - before,
                if length <= 14 { 0 } else { 2 }
            );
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
    ] {
        check_array_growth(engine, body);
    }
}

fn check_array_growth(engine: &Engine, body: &str) {
    let script = engine
        .compile(&format!("def run(n: int) -> int\n {body}\nend"))
        .unwrap();
    let measure = |n: i64| {
        let before = allocations::snapshot();
        let result = script
            .call("run", &[Value::int(n)], CallOptions::default())
            .unwrap();
        let bytes = allocations::snapshot()[1] - before[1];
        assert_eq!(result.value.as_int(), Some(n * (n + 1) / 2));
        (bytes, result.stats.steps)
    };
    let (bytes, steps) = measure(1024);
    let (twice_bytes, twice_steps) = measure(2048);
    assert!(
        twice_bytes <= 3 * bytes,
        "{body}: {bytes} -> {twice_bytes} bytes"
    );
    assert!(
        twice_steps <= 3 * steps,
        "{body}: {steps} -> {twice_steps} steps"
    );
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
