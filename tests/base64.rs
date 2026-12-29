use vibescript::{CallOptions, Engine, ErrorClass, ErrorKind, Limits, Script, Value};

fn codec() -> Script {
    Engine::new()
        .compile(
            r#"
def encode(data: string) -> string
  Base64.encode(data)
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
    let options = CallOptions {
        limits: Limits {
            steps: Some(1_000_000),
            memory_bytes: Some(4 << 20),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let bytes = (0..=255).cycle().take(512 * 1024 + 1).collect::<Vec<u8>>();
    let input = Value::bytes(bytes);
    let result = script
        .call("round_trip", std::slice::from_ref(&input), options)
        .unwrap();
    assert_eq!(result.value.as_bytes(), input.as_bytes());
}
