use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use vibescript::{
    CallOptions, CancellationToken, Engine, ErrorKind, Limits, Value, parse_json, stringify_json,
};

#[test]
fn step_memory_recursion_and_deadline_limits() {
    let engine = Engine::new();
    let forever = engine.compile("while true\n 1\nend").unwrap();
    let options = CallOptions {
        limits: Limits {
            steps: Some(100),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(forever.run(options).unwrap_err().kind, ErrorKind::Steps);
    let options = CallOptions {
        deadline: Some(Instant::now() - Duration::from_secs(1)),
        ..CallOptions::default()
    };
    assert_eq!(forever.run(options).unwrap_err().kind, ErrorKind::Deadline);
    let recursive = engine
        .compile("def f(n: int) -> any\n f(n+1)\nend\nf(0)")
        .unwrap();
    let options = CallOptions {
        limits: Limits {
            recursion: 32,
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        recursive.run(options).unwrap_err().kind,
        ErrorKind::Recursion
    );
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(8192),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        engine
            .compile("\"x\" * 1000000")
            .unwrap()
            .run(options)
            .unwrap_err()
            .kind,
        ErrorKind::Memory
    );
}

#[test]
fn cancelled_before_import_never_invokes_host() {
    let entered = Arc::new(AtomicBool::new(false));
    let flag = entered.clone();
    let mut engine = Engine::new();
    engine.register("host", move |_, _| {
        flag.store(true, Ordering::SeqCst);
        Ok(Value::nil())
    });
    let script = engine
        .compile("def run(x: any) -> any\n host()\nend")
        .unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let options = CallOptions {
        cancellation: token,
        limits: Limits {
            memory_bytes: Some(1),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        script
            .call("run", &[Value::bytes(vec![b'a'; 100_000])], options)
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(!entered.load(Ordering::SeqCst));
}

#[test]
fn shared_inputs_charge_spare_capacity_and_release_it_for_small_results() {
    let mut bytes = Vec::with_capacity(65536);
    bytes.extend_from_slice(b"hello, long input with spare capacity");
    let capacity = bytes.capacity();
    let input = Value::bytes(bytes);
    let script = Engine::new()
        .compile("def identity(s: string) -> string\n s\nend\ndef first(s: string) -> string?\n s[0]\nend")
        .unwrap();
    let mut short = Vec::with_capacity(capacity);
    short.extend_from_slice(b"hello, long input");
    let compact = script
        .call("identity", &[Value::bytes(short)], CallOptions::default())
        .unwrap();
    assert_eq!(
        compact.value.as_bytes(),
        Some(b"hello, long input".as_slice())
    );
    assert!(compact.stats.retained_memory_bytes < 1024);

    let result = script
        .call(
            "identity",
            std::slice::from_ref(&input),
            CallOptions::default(),
        )
        .unwrap();
    assert_eq!(result.value.as_bytes(), input.as_bytes());
    assert_eq!(
        result.value.as_bytes().unwrap().as_ptr(),
        input.as_bytes().unwrap().as_ptr()
    );
    assert!(result.stats.retained_memory_bytes >= capacity);
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(capacity - 1),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        script
            .call("identity", std::slice::from_ref(&input), options)
            .unwrap_err()
            .kind,
        ErrorKind::Memory
    );
    let first = script
        .call("first", &[input], CallOptions::default())
        .unwrap();
    assert_eq!(first.value.as_bytes(), Some(b"h".as_slice()));
    assert!(first.stats.retained_memory_bytes < 1024);
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn running_script_observes_cancellation() {
    let token = CancellationToken::new();
    let signal = token.clone();
    let (started, ready) = std::sync::mpsc::channel();
    let mut engine = Engine::new();
    engine.register("started", move |_, _| {
        started.send(()).unwrap();
        Ok(Value::nil())
    });
    let script = engine.compile("started()\nwhile true\n 1\nend").unwrap();
    let handle = std::thread::spawn(move || {
        script.run(CallOptions {
            cancellation: token,
            limits: Limits {
                steps: None,
                ..Limits::default()
            },
            ..CallOptions::default()
        })
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    signal.cancel();
    assert_eq!(
        handle.join().unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
}

#[test]
fn temporary_buffers_and_returned_frames_are_reclaimed() {
    let script=Engine::new().compile("def temporary(s: string) -> string\n s.upcase(:ascii)\nend\ndef run(s: string) -> int\n i=0\n while i<200\n  temporary(s)\n  i+=1\n end\n 7\nend").unwrap();
    let result = script
        .call(
            "run",
            &[Value::bytes(vec![b'a'; 16384])],
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(80_000),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.value.as_int(), Some(7));
    assert_eq!(result.stats.retained_memory_bytes, 0);
    assert!(result.stats.peak_memory_bytes < 80_000);
}

#[test]
fn tiny_json_result_does_not_retain_large_source_or_siblings() {
    let raw = format!("{{\"large\":\"{}\",\"tiny\":\"x\"}}", "a".repeat(200_000));
    let script = Engine::new()
        .compile(
            "def run(s: string) -> string?\n JSON.parse(s).as(hash<string, string>)[\"tiny\"]\nend",
        )
        .unwrap();
    let result = script
        .call(
            "run",
            &[Value::bytes(raw.into_bytes())],
            CallOptions::default(),
        )
        .unwrap();
    assert_eq!(result.value.as_bytes(), Some(b"x".as_slice()));
    assert!(result.stats.retained_memory_bytes < 1024);
    assert!(result.stats.peak_memory_bytes > 200_000);
}

#[test]
fn unescaped_json_strings_fit_without_repeated_buffer_growth() {
    let text = "a".repeat(65536);
    let input = format!("\"{text}\"");
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(70000),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let parsed = parse_json(input.as_bytes(), options).unwrap();
    assert_eq!(parsed.value.as_bytes(), Some(text.as_bytes()));
    assert!(parsed.stats.peak_memory_bytes < 70000);
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(140000),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let encoded = stringify_json(&Value::bytes(text), options.clone()).unwrap();
    assert_eq!(encoded.value.as_bytes(), Some(input.as_bytes()));
    assert!(encoded.stats.peak_memory_bytes < 140000);
    let object = Value::hash(vec![(b"payload".to_vec(), Value::bytes(vec![b'a'; 65536]))]);
    let encoded = stringify_json(&object, options).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
    assert_eq!(parsed["payload"].as_str().unwrap().len(), 65536);
    assert!(encoded.stats.peak_memory_bytes < 140000);
}

#[test]
fn imported_host_arrays_and_deep_constructed_values_are_bounded() {
    let script = Engine::new()
        .compile("def run(x: any) -> any\n x\nend")
        .unwrap();
    let input = Value::array((0..1000).map(Value::int).collect());
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(2048),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        script.call("run", &[input], options).unwrap_err().kind,
        ErrorKind::Memory
    );
    let script = Engine::new()
        .compile("x: array<any> = []\ni = 0\nwhile i < 10001\n x = [x]\n i += 1\nend")
        .unwrap();
    assert_eq!(
        script.run(CallOptions::default()).unwrap_err().kind,
        ErrorKind::Recursion
    );
    let raw = format!("{}0{}", "[".repeat(10_001), "]".repeat(10_001));
    assert_eq!(
        parse_json(raw.as_bytes(), CallOptions::default())
            .unwrap_err()
            .kind,
        ErrorKind::Recursion
    );
}

#[test]
fn unaliased_array_growth_has_bounded_work_and_memory() {
    let script = Engine::new()
        .compile("a: array<int> =[]\ni=0\nwhile i<2000\n a.push(i)\n i+=1\nend\na.sum")
        .unwrap();
    let result = script
        .run(CallOptions {
            limits: Limits {
                steps: Some(150_000),
                memory_bytes: Some(256 << 10),
                ..Limits::default()
            },
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(result.value.as_int(), Some(1_999_000));
    assert_eq!(result.stats.retained_memory_bytes, 0);
}

#[test]
fn array_mutation_keeps_depth_limits_accurate() {
    let engine = Engine::new();
    let result = engine
        .compile("x: array<any> =[]\ni=0\nwhile i<80\n x=[x]\n i+=1\nend\na: array<any> =[x]\na[0]=0\ni=0\nwhile i<100\n a=[a]\n i+=1\nend\na.length")
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    assert_eq!(result.value.as_int(), Some(1));
    let mut value = Value::int(0);
    for _ in 0..9_999 {
        value = Value::array(vec![value]);
    }
    let script = engine
        .compile("def once(a: array<any>) -> array<any>; a << a; end; def twice(a: array<any>) -> array<any>; a << a; a << a; end")
        .unwrap();
    let accepted = script
        .call("once", std::slice::from_ref(&value), CallOptions::default())
        .unwrap();
    assert_eq!(accepted.value.as_array().unwrap().len(), 2);
    let error = script
        .call("twice", &[value], CallOptions::default())
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Recursion);
}

#[test]
fn children_do_not_cancel_their_parent() {
    let parent = CancellationToken::new();
    let child = parent.child_token();
    child.cancel();
    assert!(!parent.is_cancelled());
    let other = parent.child_token();
    parent.cancel();
    assert!(other.is_cancelled());
}

#[test]
fn ignored_host_memory_failure_is_not_recoverable() {
    let entered = Arc::new(AtomicBool::new(false));
    let flag = entered.clone();
    let mut engine = Engine::new();
    engine.register("host", move |ctx, _| {
        flag.store(true, Ordering::SeqCst);
        assert_eq!(ctx.bytes(&[0; 8192]).unwrap_err().kind, ErrorKind::Memory);
        assert_eq!(ctx.bytes(b"x").unwrap_err().kind, ErrorKind::Memory);
        Ok(Value::int(1))
    });
    let options = CallOptions {
        limits: Limits {
            memory_bytes: Some(4096),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        engine
            .compile("host()")
            .unwrap()
            .run(options)
            .unwrap_err()
            .kind,
        ErrorKind::Memory
    );
    assert!(entered.load(Ordering::SeqCst));
}

#[test]
fn memory_limits_do_not_change_step_accounting() {
    let mut engine = Engine::new();
    engine.register("echo", |_, values| Ok(values[0].clone()));
    for source in [
        "def run(x: any) -> any; echo(x); end",
        "def run(x: any) -> any; x; end",
        "class C; @n: int; def initialize(@n: int); end; def n -> int; @n; end; end; def run(x: any) -> any; echo(C.new(3)); end",
        "module M; N = 3; end; def run(x: any) -> any; echo(M); end",
        "def run(x: any) -> any; echo(/abc/i); end",
        "def run(x: any) -> any; echo(Time.parse('2026-01-01T00:00:00Z')); end",
    ] {
        let script = engine.compile(source).unwrap();
        let argument = Value::object(vec![(
            b"items".to_vec(),
            Value::array(vec![Value::bytes("payload"), Value::int(42)]),
        )]);
        let run = |memory_bytes| {
            script
                .call(
                    "run",
                    std::slice::from_ref(&argument),
                    CallOptions {
                        limits: Limits {
                            memory_bytes,
                            ..Limits::default()
                        },
                        ..CallOptions::default()
                    },
                )
                .unwrap()
        };
        let limited = run(Some(16 << 20));
        let unlimited = run(None);
        assert_eq!(
            limited.value.to_string(),
            unlimited.value.to_string(),
            "{source}"
        );
        assert_eq!(limited.stats.steps, unlimited.stats.steps, "{source}");
    }
}

/// Nested `begin`s around assignments of distinct locals, each narrowed
/// before them: every level's rescue and ensure forget what the levels
/// inside assign, so checking takes work proportional to the depth times
/// the locals, which the compile budget must be able to stop.
fn nested_begins(levels: usize, locals: usize) -> String {
    let mut source: String = (0..locals).map(|i| format!("x{i}: int? = 1\n")).collect();
    source.push_str(&"begin\n".repeat(levels));
    source.extend((0..locals).map(|i| format!("x{i} = nil\n")));
    source.push_str(&"rescue\nc = 1\nensure\nc = 2\nend\n".repeat(levels));
    source
}

#[test]
fn type_checking_stops_at_the_compile_budget() {
    // WASI checks syntax at most 128 levels tall.
    let (levels, locals) = if cfg!(target_os = "wasi") {
        (100, 8_000)
    } else {
        (400, 2_000)
    };
    let source = nested_begins(levels, locals);
    let engine = Engine::new();
    let checked = engine.type_check(&source).unwrap();
    assert!(checked.steps > 4 * Limits::default().steps.unwrap());
    // The default step quota fails the compilation, and so do a deadline
    // that has passed and a cancellation without one. That the check
    // itself stops within its budget's work, long before it would end, is
    // measured in steps by the checker's own tests rather than by a clock.
    assert_compile_stops(&engine, &source);
}

/// Compiles `source` under the default step quota, which it must pass,
/// and without a step quota once its deadline has passed and once it is
/// cancelled, each failing with its own error.
fn assert_compile_stops(engine: &Engine, source: &str) {
    let error = engine
        .compile_with_options(source, &CallOptions::default())
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Steps, "{error}");
    let unlimited = Limits {
        steps: None,
        ..Limits::default()
    };
    let options = CallOptions {
        limits: unlimited.clone(),
        deadline: Some(Instant::now()),
        ..CallOptions::default()
    };
    let error = engine.compile_with_options(source, &options).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Deadline, "{error}");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let options = CallOptions {
        limits: unlimited,
        cancellation,
        ..CallOptions::default()
    };
    let error = engine.compile_with_options(source, &options).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
}

/// Two unions of shapes with optional fields, which a value of one may fit
/// in any alternative of the other, so relating them compares every pair.
fn loose_unions(arms: usize) -> String {
    let union = |prefix: &str, extra: &str| {
        (0..arms)
            .map(|i| format!("{{{prefix}{i}?: int{extra}}}"))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    format!(
        "type A = {}\ntype B = {}\ndef f(x: A, y: B?) -> B?\n  z: A? = x\n  y\nend\ndef g(x: A) -> B\n  x\nend\n",
        union("a", ""),
        union("b", ", x: int")
    )
}

#[test]
fn type_operations_stop_at_the_compile_budget() {
    let source = loose_unions(1_000);
    let engine = Engine::new();
    let checked = engine.type_check(&source).unwrap();
    assert!(checked.steps > 2 * Limits::default().steps.unwrap());
    // The step quota stops the comparison inside one assignment, as the
    // checker's own tests measure.
    assert_compile_stops(&engine, &source);
}

#[test]
fn the_checkers_memory_counts_every_table_it_keeps() {
    // The checker's type table stays small here, but each wrong call keeps
    // a diagnostic rendering the wide type, which the default memory quota
    // must bound as it grows.
    let arms = (0..1_000)
        .map(|i| format!("{{a{i}: int}}"))
        .collect::<Vec<_>>()
        .join(" | ");
    let calls = if cfg!(target_os = "wasi") { 500 } else { 2_000 };
    let source = format!(
        "type Wide = {arms}\ndef f(x: Wide) -> int\n  1\nend\n{}",
        "f(1)\n".repeat(calls)
    );
    let engine = Engine::new();
    assert!(engine.type_check(&source).unwrap().peak_bytes > 16 << 20);
    let options = CallOptions {
        limits: Limits {
            steps: None,
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let error = engine
        .compile_with_options(&source, &options)
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Memory);
}

#[test]
fn a_union_past_its_bound_fails_before_it_is_related() {
    // The shape of Codex's witness: a 5,000-arm union of shapes, an
    // optional of it, and an ensure that narrows it.
    let arms = (0..5_000)
        .map(|i| format!("{{a{i}: int}}"))
        .collect::<Vec<_>>()
        .join(" | ");
    let source = format!(
        "type Wide = {arms}\ndef f(x: Wide?) -> Wide?\n  begin\n    1\n  ensure\n    return nil if x == nil\n  end\n  x\nend\n"
    );
    let error = Engine::new()
        .compile_with_options(&source, &CallOptions::default())
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    let codes: Vec<String> = error
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.code.to_string())
        .collect();
    assert_eq!(codes, ["V0124"]);
}

/// Union indexes nested `depth` deep on a parameter of type `receiver`,
/// each adding the length of a `width`-element literal before the next.
/// Checking an index on a union's first alternative records the types of
/// everything under it for the others to replay, and sets aside the record
/// of the index around it while it does.
fn nested_indexes(receiver: &str, depth: usize, width: usize) -> String {
    let wide = format!("[{}].length", vec!["1"; width].join(", "));
    let mut index = "0".to_owned();
    for _ in 0..depth {
        index = format!("u[{wide} + g({index})]");
    }
    format!(
        "def g(v: int | float | nil) -> int\n  0\nend\ndef f(u: {receiver}) -> int\n  x = {index}\n  0\nend\n"
    )
}

#[test]
fn nested_union_indexes_count_the_records_they_set_aside() {
    // WASI checks syntax at most 128 levels tall.
    let (depth, width) = if cfg!(target_os = "wasi") {
        (20, 500)
    } else {
        (50, 400)
    };
    let plain = nested_indexes("array<int>", depth, width);
    let union = nested_indexes("array<int> | array<float>", depth, width);
    let engine = Engine::new();
    let peak = |source: &str| engine.type_check(source).unwrap().peak_bytes;
    let (alone, nested) = (peak(&plain), peak(&union));
    // The records set aside at the innermost index hold about as much as
    // the literals' types in the plain check's tables.
    assert!(nested > alone * 5 / 4, "{nested} nested, {alone} alone");
    let compiles = |source: &str, quota: usize| {
        let options = CallOptions {
            limits: Limits {
                steps: None,
                memory_bytes: Some(quota),
                ..Limits::default()
            },
            ..CallOptions::default()
        };
        engine
            .compile_with_options(source, &options)
            .map(|_| ())
            .map_err(|error| error.kind)
    };
    // The least quota the plain source compiles under, to within a
    // sixteenth of what its check holds.
    let mut quota = alone;
    while compiles(&plain, quota).is_err() {
        quota *= 2;
    }
    let mut least = quota / 2;
    while quota - least > alone / 16 {
        let middle = least + (quota - least) / 2;
        if compiles(&plain, middle).is_ok() {
            quota = middle;
        } else {
            least = middle;
        }
    }
    // The records count toward the union's checker peak, which passes
    // before the surface pass starts; the pass, whose footprint the wide
    // literals make larger than the records, holds as much beside either
    // source's tables. A quota that leaves the plain source an eighth of
    // its check to spare fits the union's too, as it fits what the union
    // holds at once, and its checker peak stays within it.
    let quota = quota + alone / 8;
    assert_eq!(compiles(&plain, quota), Ok(()));
    assert!(
        nested < quota,
        "{nested} at the checker's peak, {quota} allowed"
    );
    assert_eq!(compiles(&union, quota), Ok(()));
}

#[test]
fn a_required_files_parse_counts_toward_the_check() {
    // Parsing a file costs the checker more steps than checking it, and
    // the steps of both count toward the compile budget.
    let file: String = (0..2_000)
        .map(|i| format!("x{i} = [{i}, {i}].length\n"))
        .collect();
    let mut engine = Engine::new();
    engine
        .set_module_sources(std::collections::BTreeMap::from([(
            "big.vibe".to_owned(),
            file.clone(),
        )]))
        .unwrap();
    let checked = engine.type_check(&file).unwrap().steps;
    let required = engine.type_check("require(\"big\")\n").unwrap().steps;
    assert!(
        required > 2 * checked,
        "{required} steps requiring it, {checked} checking it"
    );
}

#[test]
fn diagnostics_spell_out_bounded_lists_and_types() {
    // An unknown symbol for, and a `case` missing, members of a wide enum
    // name the first members and count the rest.
    let members = if cfg!(target_os = "wasi") {
        20_000
    } else {
        100_000
    };
    let source = format!(
        "enum E\n{}end\ndef f(e: E) -> int\n  case e\n  when E::M0 then 0\n  end\nend\np(f(:nope))\n",
        (0..members)
            .map(|i| format!("  M{i}\n"))
            .collect::<String>()
    );
    // A quota that admits the enum itself.
    let options = CallOptions {
        limits: Limits {
            steps: None,
            memory_bytes: Some(128 << 20),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let error = Engine::new()
        .compile_with_options(&source, &options)
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    let messages: Vec<&str> = error
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[0].ends_with(&format!(
        "`E::M20` and {} more; add a `when` for each, or an `else`",
        members - 21
    )));
    assert!(messages[2].ends_with(&format!(":m19 and {} more", members - 20)));
    // A shape whose fields are shapes, through aliases, is spelled out up to
    // a bound rather than 8^6 times over.
    let mut source = format!(
        "type T0 = {{ {} }}\n",
        (0..8)
            .map(|i| format!("x{i}: int"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for depth in 1..7 {
        source.push_str(&format!(
            "type T{depth} = {{ {} }}\n",
            (0..8)
                .map(|i| format!("f{i}: T{}", depth - 1))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    source.push_str("x: T6 = 1\n");
    let error = Engine::new()
        .compile_with_options(&source, &CallOptions::default())
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    let message = &error.diagnostics()[0].message;
    assert!(message.len() < 64 << 10, "{} bytes", message.len());
    assert!(message.contains("..."), "{message}");
}

#[test]
fn a_long_chain_of_aliases_is_checked_within_the_stack() {
    // The checker resolves an alias through the alias it names, so a long
    // chain of them recursed as deep as it is long, past the stack a WASI
    // build checks on; it now resolves no deeper than the compiler accepts,
    // and the rest is unknown.
    let renames: String = (1..4_000)
        .map(|k| format!("type R{k} = R{}\n", k - 1))
        .collect();
    let nested: String = (1..1_000)
        .map(|k| format!("type N{k} = {{ a: int }} | array<N{}>\n", k - 1))
        .collect();
    let source = format!(
        "type R0 = int\n{renames}type N0 = int\n{nested}def f(x: R3999, y: N999) -> int\n  y\nend\np(1)\n"
    );
    let checked = Engine::new()
        .type_check(&source)
        .expect("the source parses");
    assert!(!checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
}

#[test]
fn a_deeply_nested_inferred_type_is_refused_within_the_stack() {
    // Each local wraps the one before it in an array, so the last one's
    // inferred type nests as deep as the chain is long, though no line of
    // the source is deeper than a few levels; relating and displaying it
    // recursed as deep as it nests, past the stack a WASI build checks on.
    // The checker now refuses a type nesting deeper than it relates.
    let depth = 5_000;
    let wraps: String = (1..=depth)
        .map(|k| format!("a{k} = [a{}]\n", k - 1))
        .collect();
    let source = format!("a0 = 1\n{wraps}x: int = a{depth}\np(1)\n");
    let checked = Engine::new()
        .type_check(&source)
        .expect("the source parses");
    let codes: Vec<String> = checked
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.to_string())
        .collect();
    assert!(codes.iter().any(|code| code == "V0124"), "{codes:?}");
}

#[test]
fn missing_entry_names_past_the_cap_rank_no_suggestions() {
    let declared = "f".repeat(300);
    let script = Engine::new()
        .compile(&format!(
            "def run() -> int\n1\nend\ndef {declared}() -> int\n2\nend\n"
        ))
        .unwrap();
    let small = || CallOptions {
        limits: Limits {
            steps: Some(1),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let error = script.call("rum", &[], small()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Name);
    assert_eq!(
        error.message,
        "function rum not found (did you mean \"run\"?)"
    );
    // A case-only mismatch would rank first, but a name this long is never
    // ranked against the declarations.
    for name in [declared.to_uppercase(), "F".repeat(1 << 20)] {
        let error = script.call(&name, &[], small()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Name);
        assert_eq!(error.message, format!("function {name} not found"));
    }
}
