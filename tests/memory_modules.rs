use vibescript::{CallOptions, Engine, ErrorKind, Limits};

#[test]
fn memory_modules_keep_snapshots_and_independent_call_state() {
    let mut engine = Engine::new();
    engine
        .set_module_sources(
            [(
                "counter.vibe".into(),
                "n = 0\ndef increment -> int\n n += 1\nend".into(),
            )]
            .into(),
        )
        .unwrap();
    let script = engine
        .compile("require('counter').increment + require('counter').increment")
        .unwrap();
    engine
        .set_module_sources(
            [(
                "counter.vibe".into(),
                "def increment -> int\n 99\nend".into(),
            )]
            .into(),
        )
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            script.run(CallOptions::default()).unwrap().value.as_int(),
            Some(3)
        );
    }
    assert_eq!(
        engine
            .compile("require('counter').increment")
            .unwrap()
            .run(CallOptions::default())
            .unwrap()
            .value
            .as_int(),
        Some(99)
    );
}

#[test]
fn memory_module_names_and_relative_escapes_are_rejected() {
    for name in [
        "../secret.vibe",
        "/secret.vibe",
        "a/../b.vibe",
        "x",
        "./x.vibe",
        "a\\b.vibe",
        "C:secret.vibe",
        "a\0.vibe",
    ] {
        assert!(
            Engine::new()
                .set_module_sources([(name.into(), "1".into())].into())
                .is_err(),
            "{name}"
        );
    }
    let mut engine = Engine::new();
    engine
        .set_module_sources([("a.vibe".into(), "require('../secret')".into())].into())
        .unwrap();
    assert!(engine.compile("require('a')").is_err());
    assert!(engine.compile("require('Cargo.toml')").is_err());
}

#[test]
fn call_stats_match_existing_success_counters_and_survive_failures() {
    let engine = Engine::new();
    let script = engine.compile("[1, 2, 3].map { |n| n + 1 }").unwrap();
    let existing = script.run(CallOptions::default()).unwrap();
    let (value, stats) = script.call_with_stats("__main__", &[], CallOptions::default());
    assert_eq!(value.unwrap().to_string(), existing.value.to_string());
    assert_eq!(
        (
            stats.steps,
            stats.peak_memory_bytes,
            stats.retained_memory_bytes
        ),
        (
            existing.stats.steps,
            existing.stats.peak_memory_bytes,
            existing.stats.retained_memory_bytes
        )
    );
    let script = engine.compile("loop { }").unwrap();
    let options = CallOptions {
        limits: Limits {
            steps: Some(100),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let (result, stats) = script.call_with_stats("__main__", &[], options);
    assert_eq!(result.unwrap_err().kind, ErrorKind::Steps);
    assert!(stats.steps >= 100);
    let (result, stats) = script.call_with_stats("absent", &[], CallOptions::default());
    assert_eq!(result.unwrap_err().kind, ErrorKind::Name);
    assert_eq!(stats.steps, 0);
}

fn check_like_pairs(engine: &Engine, source: &str, names: &[&str]) -> vibescript::Result<()> {
    let expected = names.iter().try_for_each(|name| {
        let literal = serde_json::to_string(name).unwrap().replace("#{", "\\#{");
        engine
            .compile(&format!("{source}\nrequire({literal})\n"))
            .map(drop)
    });
    let found = engine.check_modules(source, names);
    assert_eq!(found, expected, "{source:?} with {names:?}");
    found
}

#[test]
fn module_checks_keep_file_spans_and_stop_at_the_first_failed_pair() {
    let mut engine = Engine::new();
    engine
        .set_module_sources(
            [
                ("ok.vibe".into(), "raise \"never run\"".into()),
                ("pkg/one.vibe".into(), "require('./two')".into()),
                ("pkg/two.vibe".into(), "require('./bad')".into()),
                (
                    "pkg/bad.vibe".into(),
                    "# 🦆\n\ndef bad -> int\n  \"no\"\nend\nmissing\n".into(),
                ),
                ("syntax.vibe".into(), "\n\ndef incomplete(\n".into()),
                ("cycle.vibe".into(), "require('cycle')".into()),
                ("removed.vibe".into(), "1.nil?".into()),
            ]
            .into(),
        )
        .unwrap();
    for source in [
        "",
        "def main; 42; end\n# café",
        "x = 1\r\nif x == nil\r\n  x = 2\r\nend\r\n",
        "def bad -> int; false; end",
        "def incomplete(",
        "require = 0",
    ] {
        for failed in [
            "pkg/one", "syntax", "cycle", "removed", "missing", "./ok", "../ok", "",
        ] {
            check_like_pairs(&engine, source, &["ok", failed, "missing_later"]).unwrap_err();
        }
    }
    let error = check_like_pairs(&engine, "# café\n42", &["ok", "missing"]).unwrap_err();
    let diagnostic = error.diagnostic.unwrap();
    assert_eq!(diagnostic.position.line, 3);
    assert!(diagnostic.code_frame.contains("require(\"missing\")"));
    let error = check_like_pairs(&engine, "", &["ok", "pkg/one"]).unwrap_err();
    let first = &error.diagnostics()[0];
    assert_eq!(first.file.as_deref(), Some(b"pkg/bad.vibe".as_slice()));
    assert_eq!(
        first.span.position(first.source.as_deref().unwrap()).line,
        4
    );
}

#[test]
fn module_checks_isolate_exports_including_names_that_change_main() {
    let mut engine = Engine::new();
    engine
        .set_module_sources(
            [
                ("empty.vibe".into(), "".into()),
                ("int.vibe".into(), "def f -> int; 1; end".into()),
                ("string.vibe".into(), "def f -> string; \"s\"; end".into()),
                ("shadow.vibe".into(), "def puts(x: int); x; end".into()),
                ("state.vibe".into(), "enum State; Ready; end".into()),
                ("other.vibe".into(), "enum State; Done; end".into()),
                ("inner.vibe".into(), "require('int')\nf".into()),
            ]
            .into(),
        )
        .unwrap();
    check_like_pairs(&engine, "def bad(", &[]).unwrap();
    check_like_pairs(&engine, "", &["int", "string", "state", "other", "inner"]).unwrap();
    check_like_pairs(
        &engine,
        "require('int')\nx: int = f",
        &["empty", "int", "int.vibe", "string"],
    )
    .unwrap();
    for (source, first, second) in [
        ("x: int = f", "int", "string"),
        ("x: int = f", "int", "empty"),
        (
            "def test(x: int = require('int.vibe').f); x; end\nrequire('int')",
            "int.vibe",
            "empty",
        ),
        ("puts(\"hi\")", "empty", "shadow"),
        ("x = \"#{puts('hi')}\"", "empty", "shadow"),
        ("x: State = State::Ready", "state", "other"),
        ("State = 1", "empty", "state"),
        ("x = require('int', as: 'State')", "empty", "state"),
    ] {
        check_like_pairs(&engine, source, &[first]).unwrap();
        check_like_pairs(&engine, source, &[first, second]).unwrap_err();
    }
}

#[test]
fn module_names_are_literal_and_use_the_configured_engine() {
    let names = [
        "first.vibe",
        "#{missing}.vibe",
        "café\"#\n\t.vibe",
        "last#.vibe",
    ];
    let mut engine = Engine::new();
    engine.declare_global("seed", "int").unwrap();
    engine.register("notify", |_, _| panic!("must not execute a callback"));
    engine
        .set_module_sources(
            names
                .iter()
                .map(|name| (name.to_string(), "notify(seed + 1)".to_string()))
                .collect(),
        )
        .unwrap();
    check_like_pairs(&engine, "notify(1)", &names).unwrap();
    for name in [
        "../no",
        "missing\\name",
        "a\0b",
        "\x08\x0c\r\x1f",
        "#{missing}.other",
        "\" )\ninvalid(",
    ] {
        check_like_pairs(&engine, "notify(1)", &[names[0], name]).unwrap_err();
    }
}

#[test]
fn module_checks_enforce_the_source_limit_on_each_pair() {
    let mut engine = Engine::new();
    engine
        .set_module_sources([("ok.vibe".into(), "".into())].into())
        .unwrap();
    let large = "a".repeat(8 << 20);
    let error = check_like_pairs(&engine, "42", &["ok", &large]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Syntax);
}
