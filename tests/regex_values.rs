mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use vibescript::{
    CallOptions, CancellationToken, Engine, ErrorKind, Limits, Value, stringify_json,
};

fn json(value: &Value) -> serde_json::Value {
    let output = stringify_json(value, CallOptions::default()).unwrap();
    serde_json::from_slice(output.value.as_bytes().unwrap()).unwrap()
}

#[test]
fn reused_regex_workspace_preserves_matches_and_releases_on_every_exit() {
    let script = Engine::new()
        .compile(
            r#"
hits = 0
for text in ["AAB", "ab", "x", "aaab"]
  hits += 1 if text.match?(/\A[a]+b\z/i)
  match = text.match(/\A(a+)(b)\z/)
  hits += match.captures[0].as(string).length if match != nil
  hits += 1 if text.match?(/ab/)
end
hits
"#,
        )
        .unwrap();
    let expected = script.run(CallOptions::default()).unwrap();
    assert_eq!(expected.value.as_int(), Some(9));
    assert_eq!(expected.stats.retained_memory_bytes, 0);
    let unaccounted = script
        .run(CallOptions {
            accounting: false,
            limits: Limits {
                steps: None,
                memory_bytes: None,
                ..Limits::default()
            },
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(unaccounted.value.as_int(), expected.value.as_int());
    assert_eq!(unaccounted.stats.steps, 0);
    assert_eq!(unaccounted.stats.peak_memory_bytes, 0);
    assert_eq!(unaccounted.stats.retained_memory_bytes, 0);
    for limit in [expected.stats.steps, expected.stats.steps - 1] {
        let (result, stats) = script.call_with_stats(
            "__main__",
            &[],
            CallOptions {
                limits: Limits {
                    steps: Some(limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        );
        if limit == expected.stats.steps {
            assert_eq!(result.unwrap().as_int(), expected.value.as_int());
        } else {
            assert_eq!(result.unwrap_err().kind, ErrorKind::Steps);
        }
        assert_eq!(stats.steps, expected.stats.steps);
        assert_eq!(stats.retained_memory_bytes, 0);
    }
}

#[test]
fn match_fetch_selects_required_numbered_and_named_captures() {
    let source = r#"
m = /(?<x>a)(b)?(?<missing>z)?()/.match("ab").as(match_data)
n = /(?<x>a)|(?<x>b)/.match("a").as(match_data)
p = /(?<x>a)(?<x>b)/.match("ab").as(match_data)
fields = /(?<captures>a)(?<to_s>b)(?<fetch>c)/.match("abc").as(match_data)
name = "x"
[m.fetch(0), m.fetch(1), m.fetch(-3), m.fetch(1.9), m.fetch("x"),
 m.fetch(name), m.fetch(-1), n.fetch("x"), p.fetch("x"),
 fields.fetch("captures"), fields.fetch("to_s"), fields.fetch("fetch"),
 fields["captures"], fields["to_s"], m[3], m[99], m["missing"], m["unknown"]]
"#;
    let result = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    assert_eq!(
        json(&result.value),
        serde_json::json!([
            "ab",
            "a",
            "b",
            "a",
            "a",
            "a",
            "",
            "a",
            "b",
            "a",
            "b",
            "c",
            ["a", "b", "c"],
            "abc",
            null,
            null,
            null,
            null
        ])
    );
}

#[test]
fn match_fetch_missing_captures_raise_like_collection_fetch() {
    for (group, message) in [
        (
            "3",
            "match_data.fetch index 3 outside of capture bounds: -3...3",
        ),
        (
            "-4",
            "match_data.fetch index -4 outside of capture bounds: -3...3",
        ),
        ("2", "match_data.fetch capture 2 did not participate"),
        ("-1", "match_data.fetch capture -1 did not participate"),
        ("\"missing\"", "match_data.fetch key not found: \"missing\""),
        ("\"unknown\"", "match_data.fetch key not found: \"unknown\""),
    ] {
        let source = format!("/(?<x>a)(?<missing>b)?/.match(\"a\").as(match_data).fetch({group})");
        let error = Engine::new()
            .compile(&source)
            .unwrap()
            .run(CallOptions::default())
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Argument, "{group}");
        assert_eq!(
            error.class(),
            Some(vibescript::ErrorClass::Runtime),
            "{group}"
        );
        assert_eq!(error.message, message, "{group}");
        let rescued = format!("begin; {source}; rescue RuntimeError => e; e.message; end");
        let value = Engine::new()
            .compile(&rescued)
            .unwrap()
            .run(CallOptions::default())
            .unwrap()
            .value;
        assert_eq!(value.as_bytes(), Some(message.as_bytes()));
    }
}

#[test]
fn regex_values_preserve_flags_operators_and_literal_boundaries() {
    assert_eq!(size_of::<Value>(), 16);
    let host = Value::regex(b"a.b", "mi").unwrap();
    assert_eq!(host.as_regex(), Some((&b"a.b"[..], "im")));
    for flags in ["ii", "mm", "x", "s"] {
        assert_eq!(
            Value::regex(b"a", flags).unwrap_err().kind,
            ErrorKind::Argument
        );
    }
    let script = Engine::new()
        .compile(
            r##"
def take(*args: array<int | regex>) -> array<string>
 args.map {|v| "#{v}"}
end
def run(r: regex) -> array<bool | int | string | array<string> | nil>
 [r.source,r.flags,r.match?("A\nB"),"éA\nB" =~ r,r !~ "ab",
  r === "A\nB",r === 7,/a/i == Regex.new("a"),/a/ == Regex.new("a"),
  Regex.union("a.b", "c?").match?("xxc?yy"),Regex.escape("a+b/c"),
  take(/#/,7),take(/[/]/),"#{/a\/b/im}",12//3//2]
end
"##,
        )
        .unwrap();
    let output = script.call("run", &[host], CallOptions::default()).unwrap();
    assert_eq!(
        json(&output.value),
        serde_json::json!([
            "a.b",
            "im",
            true,
            1,
            true,
            true,
            false,
            false,
            true,
            true,
            "a\\+b/c",
            ["/#/", "7"],
            ["/[\\/]/"],
            "/a\\/b/im",
            2
        ])
    );
    let script = Engine::new()
        .compile("def take(x: regex,y: int) -> array<int | string>;[x.source,y];end\ntake /#/,7")
        .unwrap();
    assert_eq!(
        json(&script.run(CallOptions::default()).unwrap().value),
        serde_json::json!(["#", 7])
    );
    assert_eq!(
        Engine::new().compile("Regexp::begin").err().unwrap().kind,
        ErrorKind::Syntax
    );
    assert_eq!(
        stringify_json(&Value::regex(b"a", "").unwrap(), CallOptions::default())
            .unwrap_err()
            .kind,
        ErrorKind::Json
    );
}

#[test]
fn match_data_has_named_captures_character_offsets_and_detached_windows() {
    let script = Engine::new()
        .compile(
            r##"
m="éab!".match(/(?<x>a)(b)?(?<missing>z)?/).as(match_data)
n="a".match(/(?<x>a)|(?<x>b)/).as(match_data)
[m[0],m[-1],m[-2],m[9],m["x"],m["missing"],m.captures,m.named_captures,
 m.pre_match,m.post_match,m.to_s,"#{m}",m.begin(0),m.end(0),m.begin(1),m.end(1),
 m.begin(3),m.end(-1),n["x"],"éab".match("a",-2).as(match_data)[0],"éab".match("$",99).as(match_data)[0],
 "éab".match("a",-9),"a\xffb".match(/(.)b/).as(match_data)[1].as(string).bytes]
"##,
        )
        .unwrap();
    let result = script.run(CallOptions::default()).unwrap();
    assert_eq!(
        json(&result.value),
        serde_json::json!([
            "ab",null,"b",null,"a",null,["a","b",null],{"x":"a","missing":null},
            "é","!","ab","ab",1,3,1,2,null,null,"a","a","",null,[255]
        ])
    );
}

#[test]
fn empty_match_fields_copy_on_write_and_preserve_host_shape() {
    let script = Engine::new()
        .compile(
            r#"
m="a".match(/a/).as(match_data)
n="b".match(/b/).as(match_data)
captures=m.captures
captures.push("x")
named=m.named_captures
named["x"]="y"
pre=m.pre_match
pre+="prefix"
post=m.post_match
post+="suffix"
[captures,named,pre,post,m.captures,m.named_captures,m.pre_match,m.post_match,
 n.captures,n.named_captures,n.pre_match,n.post_match]
def matched -> match_data
 "".match(/()/).as(match_data)
end
def read(m: match_data) -> array<any>
 [m.fetch(0),m.fetch(1),m.begin(0),m.end(1),m.pre_match,m.post_match,m.captures]
end
"#,
        )
        .unwrap();
    assert_eq!(
        json(&script.run(CallOptions::default()).unwrap().value),
        serde_json::json!([["x"], {"x":"y"}, "prefix", "suffix", [], {}, "", "", [], {}, "", ""])
    );
    let matched = script
        .call("matched", &[], CallOptions::default())
        .unwrap()
        .value;
    let fields = matched.as_hash().unwrap();
    assert_eq!(
        fields
            .iter()
            .map(|(key, _)| key.as_bytes().unwrap())
            .collect::<Vec<_>>(),
        [
            b"begin".as_slice(),
            b"captures",
            b"end",
            b"named_captures",
            b"post_match",
            b"pre_match",
            b"to_s"
        ]
    );
    assert_eq!(matched.to_string(), "");
    assert!(format!("{matched:?}").starts_with("Value(Object({"));
    assert_eq!(
        json(
            &script
                .call("read", &[matched], CallOptions::default())
                .unwrap()
                .value
        ),
        serde_json::json!(["", "", 0, 0, "", "", [""]])
    );
}

#[test]
fn scans_preserve_match_shapes_and_refuse_blocks() {
    let script = Engine::new()
        .compile(
            r##"
["abc".scan(/a*/),"éa".scan(//),"ab cd".scan(/\b[a-z]{2}/),
 "ab".scan(/(a)|(b)/),"aaa".scan(/(a){0}/),"ab ab".scan(/(a)(b)/)]
"##,
        )
        .unwrap();
    let result = script.run(CallOptions::default()).unwrap();
    assert_eq!(
        json(&result.value),
        serde_json::json!([
            ["a", "", ""],
            ["", "", ""],
            ["ab", "cd"],
            [["a", null], [null, "b"]],
            [[null], [null], [null], [null]],
            [["a", "b"], ["a", "b"]]
        ])
    );
    // scan and match take no block; iterate their results instead.
    for source in [
        "def early -> int\n \"abab\".scan(/ab/) {return 41}\n 9\nend",
        "\"ab ab\".scan(/(a)(b)/) {|a,b| a}",
        "/a/.match(\"ab\") {1}",
        "\"aba\".scan(/a/) {break 17}",
        "\"aba\".scan(/a/) {next 7}",
        "\"ab\".match(/a/) {|m| m.to_s+\"!\"}",
        "\"ab\".match(/z/) {17}",
    ] {
        let error = vibescript::Engine::new().compile(source).err().unwrap();
        assert_eq!(common::codes(&error), ["V0305"], "{source}");
    }
}

#[test]
fn match_accessors_are_calls_and_small_matches_detach() {
    // An accessor is called, not read as a value.
    for (source, expected) in [
        (
            "m=\"xA\".match(/A/);f=m[:begin];f(0)",
            &["V0107", "V0409", "V0310"][..],
        ),
        (
            "m=\"xA\".match(/A/).as(match_data);f=m[\"begin\"];f(0)",
            &["V0310", "V0310"],
        ),
    ] {
        let error = vibescript::Engine::new().compile(source).err().unwrap();
        assert_eq!(common::codes(&error), expected, "{source}");
    }
    let script = Engine::new()
        .compile("def run(text: string) -> int?\ntext.match(/A/).as(match_data).begin(0)\nend")
        .unwrap();
    let mut subject = vec![b'x'; 1 << 20];
    subject[17] = b'A';
    let output = script
        .call(
            "run",
            &[Value::bytes(subject)],
            CallOptions {
                limits: Limits {
                    steps: None,
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(json(&output.value), serde_json::json!(17));
    assert_eq!(output.stats.retained_memory_bytes, 0);
    let script = Engine::new()
        .compile("def run(text: string) -> string?\ntext.match(/A/).as(match_data)[0]\nend")
        .unwrap();
    let output = script
        .call(
            "run",
            &[Value::bytes(b"xA".repeat(32768))],
            CallOptions::default(),
        )
        .unwrap();
    assert_eq!(output.value.as_bytes(), Some(&b"A"[..]));
    assert!(output.stats.retained_memory_bytes < 1024);
}

#[test]
fn protected_fields_and_bad_accessors_stop_later_host_effects() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let mut engine = Engine::new();
    engine.register("effect", move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(Value::nil())
    });
    // Match data protects its fields at run time.
    for operation in [
        "m.captures.push(\"x\")",
        "m.captures[0]=\"x\"",
        "m.named_captures[\"x\"]=\"q\"",
        "m.dup.captures.push(\"x\")",
        "m.dup.captures[0]=\"x\"",
        "m.dup.named_captures[\"x\"]=\"x\"",
        "m.dup.captures.delete_if{effect().as(bool)}",
        "m.captures.clear",
        "\"a\".match(/(a)/).as(match_data).captures.push(\"x\")",
        "m.begin(-4)",
        "m.end(2)",
    ] {
        let source = format!("m=\"a\".match(/(a)/).as(match_data);{operation};effect()");
        assert!(
            engine
                .compile(&source)
                .unwrap()
                .run(CallOptions::default())
                .is_err(),
            "{operation}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // Writes through match data, hash members it lacks and bad accessor
    // calls are refused before anything runs.
    let mut checked = vibescript::Engine::new();
    checked.register("effect", |_, _| panic!("effect ran"));
    for (operation, expected) in [
        ("m[\"to_s\"]=7", &["V0112"][..]),
        ("m.dup.clear", &["V0203"]),
        ("[m].dup[0].clear", &["V0203"]),
        ("m.to_s=7", &["V0203"]),
        ("m.clear", &["V0203"]),
        ("m.replace({})", &["V0203"]),
        ("m.delete(\"absent\")", &["V0203"]),
        ("m.store(\"x\",1)", &["V0203"]),
        ("m.keep_if {effect()}", &["V0203"]),
        ("m.delete_if {effect()}", &["V0203"]),
        ("m.begin", &["V0301"]),
        ("m.begin(0,extra:1)", &["V0302"]),
        ("m.begin(0){effect()}", &["V0305"]),
        ("f=m[\"begin\"];f(nil)", &["V0310", "V0310"]),
        ("f=m[\"begin\"];f", &["V0310"]),
        ("Time=m[\"begin\"];Time", &["V0102", "V0310"]),
    ] {
        let source = format!("m=\"a\".match(/(a)/).as(match_data);{operation};effect()");
        let error = checked.compile(&source).err().unwrap();
        assert_eq!(common::codes(&error), expected, "{operation}");
    }
}

#[test]
fn streaming_matches_observe_limits_and_cancellation() {
    for source in ["\"a\".match(/(a?){1000}/)", "\"a\".scan(/(a?){1000}/)"] {
        let script = Engine::new().compile(source).unwrap();
        let error = script
            .run(CallOptions {
                limits: Limits {
                    steps: Some(500),
                    ..Limits::default()
                },
                ..CallOptions::default()
            })
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Steps);
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let token = CancellationToken::new();
    let cancel = token.clone();
    let mut engine = Engine::new();
    engine.register("stop", move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        cancel.cancel();
        Ok(Value::nil())
    });
    let error = engine
        .compile("\"aaa\".scan(/a/).each {|m| stop()}")
        .unwrap()
        .run(CallOptions {
            cancellation: token,
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn selected_regex_policies_preserve_anchors_and_match_data_identity() {
    let copy = Engine::new()
        .compile("m=\"a\".match(/(a)/).as(match_data);x=m.captures.dup.push(\"x\");[x,m.captures,m.dup.to_s]")
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    assert_eq!(
        json(&copy.value),
        serde_json::json!([["a", "x"], ["a"], "a"])
    );
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("../docs/compatibility-cases.json")).unwrap();
    for case in cases.as_array().unwrap() {
        if !matches!(
            case["policy"].as_str(),
            Some("honor_regex_anchors" | "protected_match_data")
        ) {
            continue;
        }
        let source = case["source"].as_str().unwrap();
        let name = case["name"].as_str().unwrap();
        let Some(engine) = common::fixture_engine(case.get("static_error"), source, name) else {
            continue;
        };
        let script = engine.compile(source).unwrap();
        let result = script.call("run", &[Value::nil()], CallOptions::default());
        if case.get("expected_error").is_some() {
            assert_eq!(
                result.unwrap_err().kind,
                ErrorKind::Argument,
                "{}",
                case["name"]
            );
        } else {
            assert_eq!(
                json(&result.unwrap().value),
                case["expected"],
                "{}",
                case["name"]
            );
        }
    }
    let source = r##"m="ab".match(/(?<x>a)(b)/).as(match_data);alias=m;captures=m.captures;captures.push("x");[captures,m.captures,alias.captures,m.dup.to_s,"#{m.dup}"]"##;
    let value = Engine::new()
        .compile(source)
        .unwrap()
        .run(CallOptions::default())
        .unwrap()
        .value;
    assert_eq!(
        json(&value),
        serde_json::json!([["a", "b", "x"], ["a", "b"], ["a", "b"], "ab", "ab"])
    );
}

#[test]
fn growing_and_exact_regex_outputs_agree_at_quota_boundaries() {
    let script = Engine::new()
        .compile(
            r#"
def run(text: string) -> any
  [text.scan(/(a+)|(é)/), text.gsub(/(a+)|(é)/, "<\\1\\2>"),
   Regex.replace_all(text, "(a+)|(é)", "<$1$2>"),
   text.gsub("ab", "xyz"), text.gsub("é", ""), text.gsub("", "!")]
end
"#,
        )
        .unwrap();
    let input = Value::bytes("aabé".repeat(100));
    let run = |memory, steps| {
        script.call_with_stats(
            "run",
            std::slice::from_ref(&input),
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(memory),
                    steps,
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
    };
    let (grown, fast) = run(16 << 20, None);
    let (exact, tight) = run(128 << 10, None);
    let grown = json(&grown.unwrap());
    assert_eq!(grown, json(&exact.unwrap()));
    assert_eq!(grown[1], "<aa>b<é>".repeat(100));
    assert_eq!(grown[2], grown[1]);
    assert_eq!(grown[3], "axyzé".repeat(100));
    assert_eq!(grown[4], "aab".repeat(100));
    assert_eq!(grown[5], format!("!{}", "a!a!b!é!".repeat(100)));
    assert!(fast.steps < tight.steps);
    for (memory, steps) in [(16 << 20, fast.steps), (128 << 10, tight.steps)] {
        assert!(run(memory, Some(steps)).0.is_ok());
        let (failed, stats) = run(memory, Some(steps - 1));
        assert_eq!(failed.unwrap_err().kind, ErrorKind::Steps);
        assert_eq!(stats.retained_memory_bytes, 0);
    }
    let (failed, stats) = run(8 << 10, None);
    assert_eq!(failed.unwrap_err().kind, ErrorKind::Memory);
    assert_eq!(stats.retained_memory_bytes, 0);
}

#[test]
fn scans_enforce_fixed_output_caps_and_release_discarded_iteration_results() {
    let script = Engine::new()
        .compile("def run(text: string) -> int\ntext.scan(/^a+$/).length\nend")
        .unwrap();
    let options = || CallOptions {
        limits: Limits {
            steps: None,
            memory_bytes: Some(3 << 20),
            ..Limits::default()
        },
        ..CallOptions::default()
    };
    let result = script
        .call(
            "run",
            &[Value::bytes(vec![b'a'; (1 << 20) - 112])],
            options(),
        )
        .unwrap();
    assert_eq!(json(&result.value), serde_json::json!(1));
    let error = script
        .call(
            "run",
            &[Value::bytes(vec![b'a'; (1 << 20) - 111])],
            options(),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutputLimit);
    let script = Engine::new()
        .compile(
            "def run(text: string) -> string\ntext.scan(/a/).each {|m| \"x\"*65536}\ntext\nend",
        )
        .unwrap();
    let result = script
        .call(
            "run",
            &[Value::bytes(vec![b'a'; 128])],
            CallOptions {
                limits: Limits {
                    steps: None,
                    memory_bytes: Some(160 << 10),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(result.value.as_bytes().unwrap(), &[b'a'; 128]);
    assert!(result.stats.retained_memory_bytes < 1024);
}
