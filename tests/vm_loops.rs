use vibescript::{CallOptions, Engine, ErrorKind, Limits, Value};

#[test]
fn fused_instructions_preserve_step_boundaries_and_values() {
    // Counts come from the unfused VM, including entry and return work.
    for (source, steps, expected) in [
        (
            "def run -> int\ni=0\nwhile i<4\ni+=1\nnext if i==2\nbreak if i>=3\nend\ni\nend",
            84,
            Value::int(3),
        ),
        (
            "def run -> int\nn=0\n[1,2,3].each_with_index { |v,i| n+=v+i }\nn\nend",
            106,
            Value::int(9),
        ),
        (
            "def run -> bool\nx=9223372036854775807\nx+=1\nx>9223372036854775807 && x-1==9223372036854775807\nend",
            35,
            Value::boolean(true),
        ),
        (
            "def run -> bool\nx=0.0/0.0\nx<1.0 || x==x || x != x\nend",
            30,
            Value::boolean(true),
        ),
        (
            "def run -> int\n[1,2].each { |x|\n[3,4].map { |y| break y if y==4; x*y }\n}\n7\nend",
            152,
            Value::int(7),
        ),
        (
            "def run -> string\n s = \"abcdefghijklmn\"\n s += \"o\"\n saved = s\n s += \"pqrstuv\"\n s += \"w\"\n saved + s\nend",
            42,
            Value::bytes("abcdefghijklmnoabcdefghijklmnopqrstuvw"),
        ),
        (
            "def run -> string\n s = \"abcdefghijklmn\"\n s += \"o\"\n s += \"pqrstuv\"\n s += \"w\"\nend",
            30,
            Value::bytes("abcdefghijklmnopqrstuvw"),
        ),
    ] {
        let script = Engine::new().compile(source).unwrap();
        for limit in 0..=steps {
            let result = script.call(
                "run",
                &[],
                CallOptions {
                    limits: Limits {
                        steps: Some(limit),
                        ..Limits::default()
                    },
                    ..CallOptions::default()
                },
            );
            if limit < steps {
                let error = result.unwrap_err();
                assert_eq!(error.kind, ErrorKind::Steps, "{source}: {limit}");
                assert_eq!(error.message, format!("step quota exceeded ({limit})"));
            } else {
                let result = result.unwrap();
                assert_eq!(result.stats.steps, steps, "{source}");
                assert_eq!(result.value.as_int(), expected.as_int(), "{source}");
                assert_eq!(result.value.as_bytes(), expected.as_bytes(), "{source}");
                assert_eq!(result.value.type_name(), expected.type_name(), "{source}");
                assert_eq!(result.value.truthy(), expected.truthy(), "{source}");
            }
        }
    }
}

#[test]
fn array_loop_results_and_saved_snapshots_remain_values() {
    for (source, expected) in [
        (
            "out: array<int> = []\nfor i in 1..4\nout << i\nend",
            "[1,2,3,4]",
        ),
        (
            "out: array<int> = []\nsaved: array<array<int>> = []\nfor i in 1..4\nsaved << out\nout << i\nend\n[saved,out]",
            "[[[],[1],[1,2],[1,2,3]],[1,2,3,4]]",
        ),
        (
            "out: array<int> = []\nfor i in 0...10\nnext if i==2\nbreak if i==5\nout << i\nend\nout",
            "[0,1,3,4]",
        ),
        (
            "out: array<int> = []\nresult=for i in [1,2,3]\nout << i\nend\n[result,out]",
            "[[1,2,3],[1,2,3]]",
        ),
        (
            "out: array<int> = []\nfor i in 1..4\nfor j in 1..2\nout << i*j\nend\nend\nout",
            "[1,2,2,4,3,6,4,8]",
        ),
        (
            "out: array<int> = []\nbegin\nfor i in 1..4\nraise \"stop\" if i==3\nout << i\nend\nrescue\nout << 9\nend\nout",
            "[1,2,9]",
        ),
    ] {
        let script = Engine::new().compile(source).unwrap();
        let result = script.run(CallOptions::default()).unwrap();
        let json = vibescript::stringify_json(&result.value, CallOptions::default()).unwrap();
        assert_eq!(
            json.value.as_bytes().unwrap(),
            expected.as_bytes(),
            "{source}"
        );
    }
}

#[test]
fn discarded_array_results_preserve_snapshots_and_trim_escaping_values() {
    let script = Engine::new()
        .compile(
            "def run -> array<array<int>>\n out: array<int> = []\n saved: array<int> = []\n for i in 1..11\n saved = out if i == 6\n out.push(i)\n end\n [saved, out]\nend",
        )
        .unwrap();
    let exact = Engine::new()
        .compile("def run -> array<array<int>>\n [[1,2,3,4,5], [1,2,3,4,5,6,7,8,9,10,11]]\nend")
        .unwrap()
        .call("run", &[], CallOptions::default())
        .unwrap();
    let result = script.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(format!("{:?}", result.value), format!("{:?}", exact.value));
    assert_eq!(
        result.stats.retained_memory_bytes,
        exact.stats.retained_memory_bytes
    );
}

#[test]
fn escaping_arrays_trim_spare_slots_regardless_of_the_loop_result() {
    let engine = Engine::new();
    let run = |body: &str| {
        engine
            .compile(&format!("def run -> array<int>\n {body}\n out\nend"))
            .unwrap()
            .call("run", &[], CallOptions::default())
            .unwrap()
    };
    let exact = run("out = [1,2,3,4,5]");
    for body in [
        "out = [1,2,3,4]\n out.push(5)",
        "out = [1,2,3,4]\n out << 5",
        "out: array<int> = []\n for i in 1..5\n out.push(i)\n nil\n end",
    ] {
        let result = run(body);
        let json = vibescript::stringify_json(&result.value, CallOptions::default()).unwrap();
        assert_eq!(json.value.as_bytes().unwrap(), b"[1,2,3,4,5]");
        assert_eq!(
            result.stats.retained_memory_bytes, exact.stats.retained_memory_bytes,
            "{body}"
        );
    }
}

#[test]
fn typed_array_additions_preserve_live_aliases_with_and_without_checks() {
    let source = r#"
        def run -> array<array<int>>
          out: array<int> = [1]
          saved = out
          out += [2]
          second = out
          out = out + out
          out += [out.fetch(1)]
          [saved, second, out]
        end
    "#;
    let mut retained = Vec::new();
    for checks in [false, true] {
        let mut engine = Engine::new();
        engine.set_keep_type_checks(checks);
        let script = engine.compile(source).unwrap();
        let result = script.call("run", &[], CallOptions::default()).unwrap();
        let json = vibescript::stringify_json(&result.value, CallOptions::default()).unwrap();
        assert_eq!(json.value.as_bytes().unwrap(), b"[[1],[1,2],[1,2,1,2,2]]");
        retained.push(result.stats.retained_memory_bytes);
    }
    assert_eq!(retained[0], retained[1]);
}

#[test]
fn pooled_iterator_block_turns_preserve_step_and_memory_boundaries_and_control_flow() {
    for (source, expected) in [
        (
            "def run -> array<int>\n(1..4).map { |x| x * 10 }\nend",
            "[10,20,30,40]",
        ),
        (
            "def run -> array<int>\n[1,2,3,4,5].select { |x| x % 2 == 1 }\nend",
            "[1,3,5]",
        ),
        (
            "def run -> int\n[1,2,3,4].reduce(10) { |acc, x| acc + x }\nend",
            "20",
        ),
        (
            "def run -> int\nsum = 0\n4.times { |i| next if i == 1; sum += i }\nsum\nend",
            "5",
        ),
        (
            "def run -> array<int>\nout: array<int> = []\n1.upto(3) { |a| 2.downto(1) { |b| out << a * 10 + b } }\nout\nend",
            "[12,11,22,21,32,31]",
        ),
        (
            "def run -> int\nbegin\n[1,2,3].map { |x| raise \"boom\" if x == 3; x * 2 }\n0\nrescue\n42\nend\nend",
            "42",
        ),
    ] {
        let script = Engine::new().compile(source).unwrap();
        let baseline = script.call("run", &[], CallOptions::default()).unwrap();
        let json = vibescript::stringify_json(&baseline.value, CallOptions::default()).unwrap();
        assert_eq!(
            json.value.as_bytes().unwrap(),
            expected.as_bytes(),
            "{source}"
        );
        for limit in 0..=baseline.stats.steps {
            let result = script.call(
                "run",
                &[],
                CallOptions {
                    limits: Limits {
                        steps: Some(limit),
                        ..Limits::default()
                    },
                    ..CallOptions::default()
                },
            );
            if limit < baseline.stats.steps {
                let error = result.unwrap_err();
                assert_eq!(error.kind, ErrorKind::Steps, "{source}: {limit}");
            } else {
                let result = result.unwrap();
                assert_eq!(result.stats.steps, baseline.stats.steps, "{source}");
                assert_eq!(
                    result.stats.peak_memory_bytes, baseline.stats.peak_memory_bytes,
                    "{source}"
                );
            }
        }
    }
}

#[test]
fn string_in_place_append_preserves_values_aliases_and_exact_retained_bytes() {
    let header = vibescript::Engine::new()
        .compile("def run -> string\n\"0123456789\" + \"abcdefghijklmn\"\nend")
        .unwrap()
        .call("run", &[], CallOptions::default())
        .unwrap()
        .stats
        .retained_memory_bytes
        - 24;

    // Returned string grown via += shrinks back to exact retained capacity.
    let script = Engine::new()
        .compile(
            "def run -> string\ns = \"\"\ni = 0\nwhile i < 64\ns += \"abc\"\ni += 1\nend\ns\nend",
        )
        .unwrap();
    let outcome = script.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(
        outcome.value.as_bytes().unwrap(),
        "abc".repeat(64).as_bytes()
    );
    assert_eq!(outcome.stats.retained_memory_bytes, 192 + header);

    // Grown strings returned inside an array, hash, and instance also shrink.
    let container = Engine::new()
        .compile(
            "class Box\n@v: string\ndef initialize(v: string)\n@v = v\nend\ndef v -> string\n@v\nend\nend\n\
             def build(tag: string) -> string\ns = tag\ni = 0\nwhile i < 30\ns += \"xy\"\ni += 1\nend\ns\nend\n\
             def run -> array<any>\n[build(\"a-\"), { k: build(\"b-\") }, Box.new(build(\"c-\"))]\nend",
        )
        .unwrap();
    let exact = Engine::new()
        .compile(
            "class Box\n@v: string\ndef initialize(v: string)\n@v = v\nend\ndef v -> string\n@v\nend\nend\n\
             def run -> array<any>\n[\"a-\" + \"xy\" * 30, { k: \"b-\" + \"xy\" * 30 }, Box.new(\"c-\" + \"xy\" * 30)]\nend",
        )
        .unwrap();
    let grown_out = container.call("run", &[], CallOptions::default()).unwrap();
    let exact_out = exact.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(
        grown_out.stats.retained_memory_bytes,
        exact_out.stats.retained_memory_bytes
    );

    // Self-append (s += s) and saved snapshots must never alias-corrupt.
    let aliased = Engine::new()
        .compile(
            "def run -> array<string>\ns = \"0123456789abcdef\"\nsaved: array<string> = [s]\ns += s\nsaved << s\ns += \"!\"\nsaved << s\nsaved\nend",
        )
        .unwrap();
    let out = aliased.call("run", &[], CallOptions::default()).unwrap();
    let items = out.value.as_array().unwrap();
    assert_eq!(items[0].as_bytes().unwrap(), b"0123456789abcdef");
    assert_eq!(
        items[1].as_bytes().unwrap(),
        b"0123456789abcdef0123456789abcdef"
    );
    assert_eq!(
        items[2].as_bytes().unwrap(),
        b"0123456789abcdef0123456789abcdef!"
    );

    // Tight memory limit: amortized growth clamps to remaining headroom so a
    // script that fits under exact growth does not fail early.
    let tight_src = "def run -> string\ns = \"0123456789abcdef\"\ns += \"0123456789abcdef\"\ns += \"0123456789abcdef\"\ns\nend";
    let tight = Engine::new().compile(tight_src).unwrap();
    // Exact peak for the final 32 -> 48 append is below the 2x (32 -> 64) peak.
    let unlimited = tight.call("run", &[], CallOptions::default()).unwrap();
    let tight_limit = unlimited.stats.peak_memory_bytes - 16;
    let clamped = tight
        .call(
            "run",
            &[],
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(tight_limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        clamped.value.as_bytes().unwrap(),
        b"0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    assert_eq!(clamped.stats.retained_memory_bytes, 48 + header);
}

#[test]
fn interpolation_scratch_reuse_handles_nesting_custom_to_s_and_unwind() {
    let script = Engine::new()
        .compile(
            "class Tag\n\
             @n: int\n\
             def initialize(n: int)\n\
               @n = n\n\
             end\n\
             def to_s -> string\n\
               \"tag(#{@n})\"\n\
             end\n\
             end\n\
             def fail_text -> string\n\
               raise \"boom\"\n\
               \"never\"\n\
             end\n\
             def run -> array<any>\n\
               out: array<string> = []\n\
               i = 0\n\
               while i < 10\n\
                 out << \"k-#{i}\"\n\
                 i += 1\n\
               end\n\
               nested = \"outer-[#{\"mid-#{42}\"}]-#{Tag.new(7)}-#{true}-#{nil}-#{:sym}\"\n\
               rescued = begin\n\
                 \"before-#{fail_text}\"\n\
               rescue\n\
                 \"after-#{123}\"\n\
               end\n\
               broken = [0, 1, 2].map { |j| \"x-#{j}\" }\n\
               [out.join(\",\"), nested, rescued, broken.join(\"|\")]\n\
             end",
        )
        .unwrap();
    let outcome = script.call("run", &[], CallOptions::default()).unwrap();
    let items = outcome.value.as_array().unwrap();
    assert_eq!(
        items[0].as_bytes().unwrap(),
        b"k-0,k-1,k-2,k-3,k-4,k-5,k-6,k-7,k-8,k-9"
    );
    assert_eq!(
        items[1].as_bytes().unwrap(),
        b"outer-[mid-42]-tag(7)-true--sym"
    );
    assert_eq!(items[2].as_bytes().unwrap(), b"after-123");
    assert_eq!(items[3].as_bytes().unwrap(), b"x-0|x-1|x-2");
}

#[test]
fn chained_string_add_store_preserves_self_reads_calls_and_handlers() {
    let script = Engine::new()
        .compile(
            "def piece(i: int) -> string\n\
               \"p\" + i.to_s\n\
             end\n\
             def boom -> string\n\
               raise \"boom\"\n\
               \"\"\n\
             end\n\
             def run -> array<string>\n\
               # Normal chained append with a function call in the tail.\n\
               song = \"\"\n\
               for i in 0..4\n\
                 if song == \"\"\n\
                   song = piece(i)\n\
                 else\n\
                   song = song + \"-\" + piece(i)\n\
                 end\n\
               end\n\
               # Self-read in tail must read pre-statement x, not x + \"-\".\n\
               dup = \"0123456789abcdef\"\n\
               dup = dup + \"-\" + dup\n\
               guarded = \"0123456789abcdef\"\n\
               begin\n\
                 guarded = guarded + \"-\" + boom\n\
               rescue\n\
                 nil\n\
               end\n\
               ensured = \"0123456789abcdef\"\n\
               seen = \"\"\n\
               begin\n\
                 begin\n\
                   raise \"first\"\n\
                 rescue\n\
                   ensured = ensured + \"-\" + boom\n\
                 ensure\n\
                   seen = ensured\n\
                 end\n\
               rescue\n\
                 nil\n\
               end\n\
               [song, dup, guarded, seen]\n\
             end",
        )
        .unwrap();
    let outcome = script.call("run", &[], CallOptions::default()).unwrap();
    let items = outcome.value.as_array().unwrap();
    assert_eq!(items[0].as_bytes().unwrap(), b"p0-p1-p2-p3-p4");
    assert_eq!(
        items[1].as_bytes().unwrap(),
        b"0123456789abcdef-0123456789abcdef"
    );
    assert_eq!(items[2].as_bytes().unwrap(), b"0123456789abcdef");
    assert_eq!(items[3].as_bytes().unwrap(), b"0123456789abcdef");
}

#[test]
fn shrink_grown_strings_uses_bounded_accounted_traversal() {
    // Deeply nested container (> inline frame depth 16) with a grown string leaf
    // shrinks back to exact retained bytes when headroom allows, and succeeds
    // cleanly when memory is too tight for the overflow traversal buffer.
    let deep_grown = Engine::new()
        .compile(
            "def run -> any\n\
               s = \"0123456789abcdef\"\n\
               i = 0\n\
               while i < 21\n\
                 s += \"abc\"\n\
                 i += 1\n\
               end\n\
               v: any = s\n\
               j = 0\n\
               while j < 200\n\
                 v = [v]\n\
                 j += 1\n\
               end\n\
               v\n\
             end",
        )
        .unwrap();
    let deep_exact = Engine::new()
        .compile(
            "def run -> any\n\
               v: any = \"0123456789abcdef\" + \"abc\" * 21\n\
               j = 0\n\
               while j < 200\n\
                 v = [v]\n\
                 j += 1\n\
               end\n\
               v\n\
             end",
        )
        .unwrap();
    let grown_out = deep_grown.call("run", &[], CallOptions::default()).unwrap();
    let exact_out = deep_exact.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(
        grown_out.stats.retained_memory_bytes,
        exact_out.stats.retained_memory_bytes
    );
    assert!(
        grown_out.stats.peak_memory_bytes > exact_out.stats.peak_memory_bytes,
        "overflow traversal storage should contribute to peak memory"
    );

    // Tight limit: leave enough headroom to build the nested container, but not
    // enough for the overflow traversal stack; completion must still succeed.
    let tight_limit = grown_out.stats.peak_memory_bytes - 64;
    let tight_out = deep_grown
        .call(
            "run",
            &[],
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(tight_limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert!(tight_out.stats.peak_memory_bytes <= tight_limit);
    assert!(
        tight_out.stats.retained_memory_bytes > exact_out.stats.retained_memory_bytes,
        "optional deep shrink should be skipped when overflow storage does not fit"
    );

    // Wide flat array of strings plus a hash with grown key and value: traversal
    // stays inline (zero heap overflow) and shrinks every grown string.
    let wide_and_hash = Engine::new()
        .compile(
            "def build(seed: string) -> string\n\
               s = seed\n\
               i = 0\n\
               while i < 12\n\
                 s += \"xy\"\n\
                 i += 1\n\
               end\n\
               s\n\
             end\n\
             def run -> array<any>\n\
               items: array<any> = []\n\
               i = 0\n\
               while i < 200\n\
                 items << \"item-\" + i.to_s\n\
                 i += 1\n\
               end\n\
               k = build(\"key-0123456789ab-\")\n\
               v = build(\"val-0123456789ab-\")\n\
               h: hash<string, string> = {}\n\
               h[k] = v\n\
               items << h\n\
               items\n\
             end",
        )
        .unwrap();
    let wide_exact = Engine::new()
        .compile(
            "def run -> array<any>\n\
               items: array<any> = []\n\
               i = 0\n\
               while i < 200\n\
                 items << \"item-\" + i.to_s\n\
                 i += 1\n\
               end\n\
               h: hash<string, string> = {}\n\
               h[\"key-0123456789ab-\" + \"xy\" * 12] = \"val-0123456789ab-\" + \"xy\" * 12\n\
               items << h\n\
               items\n\
             end",
        )
        .unwrap();
    let wide_grown_out = wide_and_hash
        .call("run", &[], CallOptions::default())
        .unwrap();
    let wide_exact_out = wide_exact.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(
        wide_grown_out.stats.retained_memory_bytes,
        wide_exact_out.stats.retained_memory_bytes
    );
}

#[test]
fn unused_loop_discards_previous_result_when_switching_to_string() {
    // When an unused loop yields a large array on iteration 0 and switches to
    // yielding a string on iteration 1, the previous loop result must be
    // released immediately rather than staying pinned in `state.last`.
    let single = Engine::new()
        .compile(
            "def make_big -> array<int>\n\
               a: array<int> = []\n\
               i = 0\n\
               while i < 400\n\
                 a << i\n\
                 i += 1\n\
               end\n\
               a\n\
             end\n\
             def run -> int\n\
               big = make_big\n\
               big.length\n\
             end",
        )
        .unwrap();
    let one_array_peak = single
        .call("run", &[], CallOptions::default())
        .unwrap()
        .stats
        .peak_memory_bytes;

    let loop_switch = Engine::new()
        .compile(
            "def make_big -> array<int>\n\
               a: array<int> = []\n\
               i = 0\n\
               while i < 400\n\
                 a << i\n\
                 i += 1\n\
               end\n\
               a\n\
             end\n\
             def run -> int\n\
               s = \"0123456789abcdef\"\n\
               for step in 0..2\n\
                 if step == 0\n\
                   make_big\n\
                 elsif step == 1\n\
                   s += \"-next\"\n\
                 else\n\
                   # If iteration 0's array were still retained in state.last,\n\
                   # this allocation would require holding two 400-int arrays.\n\
                   make_big\n\
                 end\n\
               end\n\
               s.length\n\
             end",
        )
        .unwrap();
    // Allow modest loop/string overhead, but strictly less than two live arrays.
    let limit = one_array_peak + one_array_peak / 2;
    let outcome = loop_switch
        .call(
            "run",
            &[],
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(limit),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.value.as_int(), Some(21));
    assert!(outcome.stats.peak_memory_bytes <= limit);
}

#[test]
fn nested_pop_and_push_pop_hysteresis_stay_linear_in_steps() {
    let nested_pop = Engine::new()
        .compile(
            "def run -> int\n\
               s: array<array<int>> = []\n\
               for i in 0...512; s << [i]; end\n\
               total = 0\n\
               while s.length > 0\n\
                 total += s.pop.as(array<int>).fetch(0)\n\
               end\n\
               total\n\
             end",
        )
        .unwrap();
    let flat_pop = Engine::new()
        .compile(
            "def run -> int\n\
               s: array<int> = []\n\
               for i in 0...512; s << i; end\n\
               total = 0\n\
               while s.length > 0\n\
                 total += s.pop.as(int)\n\
               end\n\
               total\n\
             end",
        )
        .unwrap();
    let nested = nested_pop.call("run", &[], CallOptions::default()).unwrap();
    let flat = flat_pop.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(nested.value.as_int(), Some(512 * 511 / 2));
    assert_eq!(flat.value.as_int(), Some(512 * 511 / 2));
    // Without at_max tracking, nested pop takes >130k rescan steps (~6x flat at N=512).
    assert!(
        nested.stats.steps < flat.stats.steps * 2,
        "nested={} flat={}",
        nested.stats.steps,
        flat.stats.steps
    );

    let thrash = Engine::new()
        .compile(
            "def run -> int\n\
               a = (0...512).to_a\n\
               n = 0\n\
               while a.length >= 2\n\
                 a.push(0)\n\
                 a.pop\n\
                 a.pop\n\
                 n += 1\n\
               end\n\
               n\n\
             end",
        )
        .unwrap();
    let out = thrash.call("run", &[], CallOptions::default()).unwrap();
    assert_eq!(out.value.as_int(), Some(511));
    // Without shrink hysteresis, 511 iterations copy O(N^2) elements (>150k steps).
    assert!(out.stats.steps < 30_000, "steps={}", out.stats.steps);
}

#[test]
fn array_fill_insert_and_shift_stay_linear_and_preserve_aliases() {
    // 1-element Array#fill loop stays O(N) in steps and peak memory.
    let fill_script = Engine::new()
        .compile(
            "def run -> int\n\
               a = (0...1024).to_a\n\
               for i in 0...1024\n\
                 a.fill(i * 2, i, 1)\n\
               end\n\
               a.fetch(1023)\n\
             end",
        )
        .unwrap();
    let out = fill_script
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(out.value.as_int(), Some(2046));
    // Before VIBE-290 this took >2M steps for N=1024.
    assert!(out.stats.steps < 60_000, "fill steps={}", out.stats.steps);

    // Array#insert(-1, i) delegates to push_capacity and stays O(N).
    let insert_script = Engine::new()
        .compile(
            "def run -> int\n\
               a: array<int> = []\n\
               for i in 0...1024\n\
                 a.insert(-1, i)\n\
               end\n\
               a.length\n\
             end",
        )
        .unwrap();
    let out = insert_script
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(out.value.as_int(), Some(1024));
    // Before VIBE-290 this took >650k steps for N=1024.
    assert!(out.stats.steps < 60_000, "insert steps={}", out.stats.steps);

    // Array#shift FIFO draining and steady-state queue both stay O(N).
    let shift_script = Engine::new()
        .compile(
            "def run -> int\n\
               q = (0...1024).to_a\n\
               s = 0\n\
               while q.length > 0\n\
                 v = q.shift\n\
                 if v != nil; s += v; end\n\
               end\n\
               s\n\
             end",
        )
        .unwrap();
    let out = shift_script
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(out.value.as_int(), Some(1024 * 1023 / 2));
    // Before VIBE-290 this took >550k steps for N=1024.
    assert!(out.stats.steps < 80_000, "shift steps={}", out.stats.steps);

    // Shifted array with head > 0 works across indexing, iteration, equality,
    // ordering, formatting, JSON, nested writes, fill, insert, prepend, delete,
    // and trims back to exact retained bytes on return.
    let consumers = Engine::new()
        .compile(
            "def run -> array<any>\n\
               a = [10, 20, 30, 40, 50, 60, 70, 80]\n\
               a.shift\n\
               a.shift\n\
               b = a\n\
               a.fill(99, 1, 2)\n\
               a.insert(1, 35)\n\
               a.prepend(25)\n\
               sum = 0\n\
               for x in a; sum += x; end\n\
               rev: array<int> = []\n\
               a.reverse_each { |x| rev << x }\n\
               [\n\
                 b,\n\
                 a,\n\
                 a == [25, 30, 35, 99, 99, 60, 70, 80],\n\
                 b.uniq == [30, 40, 50, 60, 70, 80],\n\
                 a.fetch(0),\n\
                 a.values_at(0, -1),\n\
                 sum,\n\
                 rev,\n\
                 JSON.stringify(b),\n\
                 b.to_s,\n\
                 b.inspect\n\
               ]\n\
             end",
        )
        .unwrap();
    let out = consumers.call("run", &[], CallOptions::default()).unwrap();
    let items = out.value.as_array().unwrap();
    assert_eq!(
        items[0]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_int)
            .collect::<Vec<_>>(),
        vec![30, 40, 50, 60, 70, 80]
    );
    assert_eq!(
        items[1]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_int)
            .collect::<Vec<_>>(),
        vec![25, 30, 35, 99, 99, 60, 70, 80]
    );
    assert_eq!(items[2].type_name(), "bool");
    assert!(items[2].truthy());
    assert_eq!(items[3].type_name(), "bool");
    assert!(items[3].truthy());
    assert_eq!(items[4].as_int(), Some(25));
    assert_eq!(
        items[5]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_int)
            .collect::<Vec<_>>(),
        vec![25, 80]
    );
    assert_eq!(
        items[6].as_int(),
        Some(25 + 30 + 35 + 99 + 99 + 60 + 70 + 80)
    );
    assert_eq!(
        items[7]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_int)
            .collect::<Vec<_>>(),
        vec![80, 70, 60, 99, 99, 35, 30, 25]
    );
    assert_eq!(items[8].as_bytes().unwrap(), b"[30,40,50,60,70,80]");
    assert_eq!(items[9].as_bytes().unwrap(), b"[30, 40, 50, 60, 70, 80]");
    assert_eq!(items[10].as_bytes().unwrap(), b"[30, 40, 50, 60, 70, 80]");

    // Returned shifted array trims to exact retained bytes (head compacted to 0).
    let shifted_ret = Engine::new()
        .compile("def run -> array<int>\na = [1, 2, 3, 4, 5, 6, 7, 8]\na.shift\na.shift\na\nend")
        .unwrap()
        .call("run", &[], CallOptions::default())
        .unwrap();
    let exact_ret = Engine::new()
        .compile("def run -> array<int>\n[3, 4, 5, 6, 7, 8]\nend")
        .unwrap()
        .call("run", &[], CallOptions::default())
        .unwrap();
    assert_eq!(
        shifted_ret.stats.retained_memory_bytes,
        exact_ret.stats.retained_memory_bytes
    );
}
