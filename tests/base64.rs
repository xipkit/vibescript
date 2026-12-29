use vibescript::{CallOptions, Engine, ErrorClass, ErrorKind, Limits, Script, Value};

fn codec() -> Script {
    Engine::new()
        .compile(
            r#"
def encode(data: string) -> string
  Base64.encode(data)
end
def wrap(data: string, width: int?) -> string
  Base64.encode(data, line_width: width)
end
def decode(text: string) -> string
  Base64.decode(text)
end
def urlsafe_encode(data: string) -> string
  Base64.urlsafe_encode(data)
end
def urlsafe_decode(text: string) -> string
  Base64.urlsafe_decode(text)
end
"#,
        )
        .unwrap()
}

#[test]
fn standard_and_urlsafe_vectors() {
    let script = codec();
    for (raw, standard, urlsafe) in [
        (b"".as_slice(), "", ""),
        (b"f", "Zg==", "Zg"),
        (b"fo", "Zm8=", "Zm8"),
        (b"foo", "Zm9v", "Zm9v"),
        (b"foob", "Zm9vYg==", "Zm9vYg"),
        (b"fooba", "Zm9vYmE=", "Zm9vYmE"),
        (b"foobar", "Zm9vYmFy", "Zm9vYmFy"),
        (b"\xfb\xff", "+/8=", "-_8"),
        (b"\xff\x00\xfe\x00", "/wD+AA==", "_wD-AA"),
    ] {
        let padded = standard.replace('+', "-").replace('/', "_");
        for (name, input, expected) in [
            ("encode", raw, standard.as_bytes()),
            ("decode", standard.as_bytes(), raw),
            ("urlsafe_encode", raw, urlsafe.as_bytes()),
            ("urlsafe_decode", urlsafe.as_bytes(), raw),
            ("urlsafe_decode", padded.as_bytes(), raw),
        ] {
            let result = script
                .call(name, &[Value::bytes(input)], CallOptions::default())
                .unwrap();
            assert_eq!(
                result.value.as_bytes().unwrap(),
                expected,
                "{name}: {input:?}"
            );
        }
    }
}

#[test]
fn standard_encoding_wraps_only_between_lines() {
    let script = codec();
    let line = "Zm9v".repeat(19);
    for (input, width, expected) in [
        (String::new(), 76, String::new()),
        ("fo".into(), 76, "Zm8=".into()),
        ("foo".repeat(19), 76, line.clone()),
        ("foo".repeat(38), 76, format!("{line}\r\n{line}")),
        (
            "foo".repeat(38) + "f",
            76,
            format!("{line}\r\n{line}\r\nZg=="),
        ),
        ("f".into(), 3, "Zg=\r\n=".into()),
        ("f".into(), 1, "Z\r\ng\r\n=\r\n=".into()),
    ] {
        let result = script
            .call(
                "wrap",
                &[Value::bytes(input), Value::int(width)],
                CallOptions::default(),
            )
            .unwrap();
        assert_eq!(result.value.as_bytes().unwrap(), expected.as_bytes());
    }
}

#[test]
fn nil_and_oversized_widths_leave_standard_encoding_unwrapped() {
    Engine::new()
        .compile(
            r#"
data = "foo" * 38
assert Base64.encode(data, line_width: nil) == Base64.encode(data)
assert Base64.encode(data, line_width: 9223372036854775808) == Base64.encode(data)
"#,
        )
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
}

#[test]
fn nonpositive_widths_are_argument_errors_even_for_empty_input() {
    for width in ["0", "-1", "-9223372036854775809"] {
        let error = Engine::new()
            .compile(&format!(r#"Base64.encode("", line_width: {width})"#))
            .unwrap()
            .run(CallOptions::default())
            .unwrap_err();
        assert_eq!(error.class(), Some(ErrorClass::Argument));
        assert_eq!(error.message, "Base64.encode line_width must be positive");
    }
}

#[test]
fn malformed_input_reports_a_byte_offset_without_echoing_the_data() {
    let script = codec();
    for (method, input, offset) in [
        ("decode", b"AA".as_slice(), 2),
        ("decode", b"AAA", 3),
        ("decode", b"-_8=", 0),
        ("decode", b"A_AA", 1),
        ("urlsafe_decode", b"+/8=", 0),
        ("urlsafe_decode", b"A/AA", 1),
        ("urlsafe_decode", b"AB", 1),
        ("urlsafe_decode", b"ABC", 2),
    ] {
        check_error(&script, method, input, offset);
    }
    for (input, offset) in [
        (b"A".as_slice(), 0),
        (b"AAAAA", 4),
        (b"QQ=", 2),
        (b"A===", 1),
        (b"QQ==QQ==", 2),
        (b"AA=A", 2),
        (b"AB==", 1),
        (b"ABC=", 2),
        (b"Zm 9v", 2),
        (b"Zg==\n", 2),
        (b"Zm9v\r\n", 4),
        (b"Zm\x009", 2),
        (b"A\xffAA!", 1),
    ] {
        for method in ["decode", "urlsafe_decode"] {
            check_error(&script, method, input, offset);
        }
    }
}

fn check_error(script: &Script, method: &str, input: &[u8], offset: usize) {
    let error = script
        .call(method, &[Value::bytes(input)], CallOptions::default())
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Argument);
    assert_eq!(error.class(), Some(ErrorClass::Argument));
    assert_eq!(
        error.message,
        format!("Base64.{method}: invalid base64 at byte {offset}"),
        "{input:?}"
    );
}

fn xip_limits() -> CallOptions {
    CallOptions {
        limits: Limits {
            steps: Some(1_000_000),
            memory_bytes: Some(4 << 20),
            ..Limits::default()
        },
        ..CallOptions::default()
    }
}

#[test]
fn wrapped_attachment_fits_in_a_urlsafe_json_payload_under_xip_limits() {
    use ::base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let script = Engine::new()
        .compile(
            r#"
def payload(data: string) -> string
  body = Base64.encode(data, line_width: 76)
  JSON.stringify({raw: Base64.urlsafe_encode(body)})
end
"#,
        )
        .unwrap();
    let input = Value::bytes(b"\xff\x00\xfe".repeat(19 * 9200 + 1));
    let result = script.call("payload", &[input], xip_limits()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(result.value.as_bytes().unwrap()).unwrap();
    let expected = ("/wD+".repeat(19) + "\r\n").repeat(9200) + "/wD+";
    let mut decoded = vec![0; expected.len()];
    let written = URL_SAFE_NO_PAD
        .decode_slice(json["raw"].as_str().unwrap(), &mut decoded)
        .unwrap();
    assert_eq!(written, expected.len());
    assert_eq!(decoded, expected.as_bytes());
}

#[test]
fn binary_attachment_round_trips_through_both_encodings_under_xip_limits() {
    let script = Engine::new()
        .compile(
            r#"
def round_trip(data: string) -> string
  body = Base64.encode(data)
  message = Base64.urlsafe_encode(body)
  Base64.decode(Base64.urlsafe_decode(message))
end
"#,
        )
        .unwrap();
    let bytes = (0..=255).cycle().take(512 * 1024 + 1).collect::<Vec<u8>>();
    let input = Value::bytes(bytes);
    let result = script
        .call("round_trip", std::slice::from_ref(&input), xip_limits())
        .unwrap();
    assert_eq!(result.value.as_bytes(), input.as_bytes());
}
