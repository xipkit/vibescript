use vibescript::{
    CallOptions, Engine, ErrorClass, ErrorKind, Limits, Value, parse_json, stringify_json,
};

const CAP: usize = 1 << 20;

#[test]
fn typed_json_mismatches_raise_type_error_with_the_existing_type_details() {
    for (schema, input, expected) in [
        ("int", "\"x\"", "int, got string"),
        ("{ id: int }", "{}", "{ id: int }, got {}"),
        (
            "{ id: int }",
            r#"{"id":1,"extra":true}"#,
            "{ id: int }, got { extra: bool, id: int }",
        ),
        (
            "{ rows: array<{ id: int }> }",
            r#"{"rows":[{"id":"wrong"}]}"#,
            "{ rows: array<{ id: int }> }, got { rows: array<{ id: string }> }",
        ),
        ("[int, string]", "[1,2]", "[int, string], got array<int>"),
        ("int | bool", "null", "int | bool, got nil"),
        ("Status", "\"unknown\"", "Status, got string"),
    ] {
        let script = Engine::new()
            .compile(&format!(
                "enum Status\nReady\nend\ndef parse(raw: string) -> any\nJSON.parse_as(raw, {schema})\nend"
            ))
            .unwrap();
        let error = script
            .call("parse", &[Value::bytes(input)], options())
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Type, "{schema}");
        assert_eq!(error.class(), Some(ErrorClass::Type), "{schema}");
        assert_eq!(
            error.message,
            format!("JSON.parse_as value expected {expected}")
        );
    }
}

#[test]
fn typed_json_syntax_errors_remain_distinct_and_rescues_select_the_class() {
    let script = Engine::new()
        .compile(
            r#"
def parse(raw: string) -> string
  begin
    JSON.parse_as(raw, { id: int })
    "valid"
  rescue TypeError => error
    error.class
  rescue RuntimeError => error
    error.class
  end
end
"#,
        )
        .unwrap();
    for (input, expected) in [
        (r#"{"id":1}"#, "valid"),
        (r#"{"id":"wrong"}"#, "TypeError"),
        (r#"{"id":"wrong"} trailing"#, "RuntimeError"),
        ("{", "RuntimeError"),
    ] {
        let result = script
            .call("parse", &[Value::bytes(input)], options())
            .unwrap();
        assert_eq!(result.value.as_bytes(), Some(expected.as_bytes()));
    }
    let error = Engine::new()
        .compile("JSON.parse_as(\"{\", { id: int })")
        .unwrap()
        .run(options())
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Json);
    assert_eq!(error.class(), Some(ErrorClass::Runtime));
    assert!(error.message.starts_with("JSON.parse_as"));
}

fn options() -> CallOptions {
    CallOptions {
        limits: Limits {
            steps: Some(5_000_000),
            memory_bytes: Some(64 << 20),
            ..Limits::default()
        },
        ..CallOptions::default()
    }
}

#[test]
fn script_parse_limits_count_all_input_bytes_and_allow_the_exact_boundary() {
    for expression in ["JSON.parse(input)", "JSON.parse_as(input,int)"] {
        let script = Engine::new()
            .compile(&format!(
                "def parse(input: string) -> any\n{expression}\nend"
            ))
            .unwrap();
        let mut raw = vec![b' '; CAP - 1];
        raw.push(b'7');
        let result = script
            .call("parse", &[Value::bytes(raw.as_slice())], options())
            .unwrap();
        assert_eq!(result.value.as_int(), Some(7));
        assert_eq!(result.stats.retained_memory_bytes, 0);
        raw.push(b' ');
        assert_eq!(
            script
                .call("parse", &[Value::bytes(raw.as_slice())], options())
                .unwrap_err()
                .kind,
            ErrorKind::OutputLimit
        );
        assert_eq!(
            script
                .call("parse", &[Value::bytes(vec![b'?'; CAP + 1])], options())
                .unwrap_err()
                .kind,
            ErrorKind::OutputLimit
        );
    }
}

#[test]
fn script_stringify_limits_include_escapes_delimiters_and_hash_keys() {
    let script = Engine::new()
        .compile("def encode(input: any) -> string\nJSON.stringify(input)\nend")
        .unwrap();
    let cases = [
        (
            Value::bytes(vec![b'a'; CAP - 2]),
            Value::bytes(vec![b'a'; CAP - 1]),
        ),
        (
            Value::bytes([vec![b'\n'; (CAP - 6) / 2], b"aaaa".to_vec()].concat()),
            Value::bytes(vec![b'\n'; (CAP - 2) / 2]),
        ),
        (
            Value::bytes("é".repeat((CAP - 2) / 2)),
            Value::bytes("é".repeat(CAP / 2)),
        ),
        (
            Value::array(vec![Value::bytes(vec![b'a'; CAP - 4])]),
            Value::array(vec![Value::bytes(vec![b'a'; CAP - 3])]),
        ),
        (
            Value::hash(vec![(b"x".to_vec(), Value::bytes(vec![b'a'; CAP - 8]))]),
            Value::hash(vec![(b"x".to_vec(), Value::bytes(vec![b'a'; CAP - 7]))]),
        ),
    ];
    for (exact, too_large) in cases {
        let result = script.call("encode", &[exact], options()).unwrap();
        assert_eq!(result.value.as_bytes().unwrap().len(), CAP);
        assert!(result.stats.retained_memory_bytes < CAP + 1024);
        assert_eq!(
            script
                .call("encode", &[too_large], options())
                .unwrap_err()
                .kind,
            ErrorKind::OutputLimit
        );
    }
    // The reference needs six bytes of headroom even for a two-byte escape.
    assert_eq!(
        script
            .call(
                "encode",
                &[Value::bytes(vec![b'\n'; (CAP - 4) / 2])],
                options()
            )
            .unwrap_err()
            .kind,
        ErrorKind::OutputLimit
    );
    let mut escaped = vec![0; (CAP - 2) / 6];
    escaped.extend_from_slice(b"aa");
    let result = script
        .call("encode", &[Value::bytes(escaped.as_slice())], options())
        .unwrap();
    assert_eq!(result.value.as_bytes().unwrap().len(), CAP);
    escaped.push(b'a');
    assert_eq!(
        script
            .call("encode", &[Value::bytes(escaped)], options())
            .unwrap_err()
            .kind,
        ErrorKind::OutputLimit
    );
}

#[test]
fn host_json_helpers_use_their_independent_execution_budgets() {
    let input = Value::bytes(vec![b'a'; CAP]);
    let encoded = stringify_json(&input, options()).unwrap();
    assert_eq!(encoded.value.as_bytes().unwrap().len(), CAP + 2);
    let parsed = parse_json(encoded.value.as_bytes().unwrap(), options()).unwrap();
    assert_eq!(parsed.value.as_bytes().unwrap(), input.as_bytes().unwrap());
    let small = CallOptions {
        limits: Limits {
            memory_bytes: Some(1024),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    assert_eq!(
        stringify_json(&input, small.clone()).unwrap_err().kind,
        ErrorKind::Memory
    );
    assert_eq!(
        parse_json(encoded.value.as_bytes().unwrap(), small)
            .unwrap_err()
            .kind,
        ErrorKind::Memory
    );
}

#[test]
fn typed_json_duplicate_keys_scale_linearly_and_enforce_step_budgets() {
    let fields: Vec<_> = (0..64)
        .map(|i| format!("field_long_name_{i:03}?: int"))
        .collect();
    let schema = format!("array<{{ {}, box?: any }}>", fields.join(", "));
    let script = Engine::new()
        .compile(&format!(
            "def parse(raw: string) -> any\nJSON.parse_as(raw, {schema})\nend"
        ))
        .unwrap();
    let seed_row = format!(
        "{{{}}}",
        (0..64)
            .map(|i| format!("\"field_long_name_{i:03}\":1"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let make_doc = |dups: usize, entry: &str| {
        let mut raw = format!("[{seed_row},{{{}}}]", vec![entry; dups].join(","));
        if raw.len() < 4096 {
            raw.push_str(&" ".repeat(4096 - raw.len()));
        }
        Value::bytes(raw)
    };

    let scalar2000 = make_doc(2000, r#""field_long_name_000":1"#);
    let scalar4000 = make_doc(4000, r#""field_long_name_000":1"#);
    let r2000 = script
        .call("parse", std::slice::from_ref(&scalar2000), options())
        .unwrap();
    let r4000 = script.call("parse", &[scalar4000], options()).unwrap();
    assert!(
        r4000.stats.steps <= 2 * r2000.stats.steps,
        "scalar steps {} vs {}",
        r2000.stats.steps,
        r4000.stats.steps
    );
    assert_eq!(
        script
            .call(
                "parse",
                &[scalar2000],
                CallOptions {
                    limits: Limits {
                        steps: Some(r2000.stats.steps - 1),
                        memory_bytes: Some(64 << 20),
                        ..Limits::default()
                    },
                    ..CallOptions::default()
                },
            )
            .unwrap_err()
            .kind,
        ErrorKind::Steps
    );

    let container20 = make_doc(20, r#""box":{"x":1}"#);
    let container40 = make_doc(40, r#""box":{"x":1}"#);
    let c20 = script
        .call("parse", std::slice::from_ref(&container20), options())
        .unwrap();
    let c40 = script.call("parse", &[container40], options()).unwrap();
    assert!(
        c40.stats.steps <= 2 * c20.stats.steps,
        "container steps {} vs {}",
        c20.stats.steps,
        c40.stats.steps
    );
    assert_eq!(
        script
            .call(
                "parse",
                &[container20],
                CallOptions {
                    limits: Limits {
                        steps: Some(c20.stats.steps - 1),
                        memory_bytes: Some(64 << 20),
                        ..Limits::default()
                    },
                    ..CallOptions::default()
                },
            )
            .unwrap_err()
            .kind,
        ErrorKind::Steps
    );
}
