use super::*;
use crate::{CallOptions, Engine, budget::CHUNK};

#[test]
fn local_addition_reuses_storage_with_a_pending_address() {
    let script = Engine::new().compile("nil").unwrap();
    let mut execution =
        Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
    let ctx = &mut execution.context;
    let storage = &mut execution.run.as_mut().unwrap().storage;
    let other = storage.locals.data.len();
    storage.locals.push(ctx, Some(Value::int(0))).unwrap();
    storage
        .addresses
        .push(ctx, Address::new(Some(other), Value::int(0)))
        .unwrap();

    let mut buffer = Buffer::with_capacity(ctx, 32).unwrap();
    buffer.extend(ctx, b"original string value").unwrap();
    let text = Value::from_bytes(ctx, buffer).unwrap();
    let original = text.as_bytes().unwrap().as_ptr();
    let slot = storage.locals.data.len();
    storage.locals.push(ctx, Some(text.clone())).unwrap();
    let result = add_local(ctx, storage, slot, text, Value::bytes("!")).unwrap();
    assert_eq!(result.as_bytes().unwrap(), b"original string value!");
    assert_eq!(result.as_bytes().unwrap().as_ptr(), original);
}

#[test]
fn rejected_additions_preserve_local_buffers() {
    let script = Engine::new().compile("nil").unwrap();
    let text = b"original string value";
    let one_chunk = CHUNK.div_ceil(64) as u64;
    for (kind, array) in [
        (ErrorKind::Type, false),
        (ErrorKind::Steps, false),
        (ErrorKind::Steps, true),
    ] {
        let mut execution =
            Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let ctx = &mut execution.context;
        let storage = &mut execution.run.as_mut().unwrap().storage;
        let slot = storage.locals.data.len();
        let (left, right) = match (kind, array) {
            (ErrorKind::Type, _) => (ctx.bytes(text).unwrap(), Value::nil()),
            (_, false) => (
                ctx.bytes(text).unwrap(),
                ctx.bytes(&[b'x'; 2 * CHUNK]).unwrap(),
            ),
            _ => (
                ctx.array(&[Value::int(7)]).unwrap(),
                ctx.array(&vec![Value::int(8); 2 * CHUNK / size_of::<Value>()])
                    .unwrap(),
            ),
        };
        storage.locals.push(ctx, Some(left.clone())).unwrap();
        if kind == ErrorKind::Steps {
            let depth_checks = right.as_array().map_or(0, |items| items.len() as u64);
            // Let the first chunk append before exhausting the next charge.
            ctx.options.limits.steps = Some(ctx.stats().steps + depth_checks + one_chunk);
        }
        let error = add_local(ctx, storage, slot, left, right).unwrap_err();
        assert_eq!(error.kind, kind);
        let preserved = storage.locals.at(slot).unwrap().as_ref().unwrap();
        if array {
            let items = preserved.as_array().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].as_int(), Some(7));
        } else {
            assert_eq!(preserved.as_bytes(), Some(text.as_slice()));
        }
    }
}

#[test]
fn concat_store_and_self_interpolation_preserve_semantics_and_linear_memory() {
    // Low peak memory confirms linear in-place growth for both paths and for required-file bindings.
    let source_concat = r#"
def run -> int
  s = ""
  for i in 0...4096
    s = s.concat("a")
  end
  s.length
end
run
"#;
    let concat_out = Engine::new()
        .compile(source_concat)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    assert_eq!(concat_out.value.as_int(), Some(4096));
    assert!(
        concat_out.stats.peak_memory_bytes < 64 * 1024,
        "peak too large: {}",
        concat_out.stats.peak_memory_bytes
    );

    let source_interp = r##"
def run -> int
  s = ""
  for i in 0...4096
    s = "#{s}a"
  end
  s.length
end
run
"##;
    let interp_out = Engine::new()
        .compile(source_interp)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    assert_eq!(interp_out.value.as_int(), Some(4096));
    assert!(
        interp_out.stats.peak_memory_bytes < 64 * 1024,
        "peak too large: {}",
        interp_out.stats.peak_memory_bytes
    );

    // Evaluation order, alias isolation, self-concat, nil/int/custom-to_s, and non-string concat.
    let semantics = r##"
class Builder
  @v: string
  def initialize(v: string)
    @v = v
  end
  def concat(tail: string) -> Builder
    Builder.new(@v + tail)
  end
  def to_s -> string
    @v
  end
end

alias_ref = "0123456789012345"
saved = alias_ref
alias_ref = alias_ref.concat("!")

order_c = "0123456789012345"
order_c = order_c.concat(begin
  order_c = "changed"
  "!"
end)

dbl = "abcd" * 5
dbl = dbl.concat(dbl)

interp_alias = "0123456789012345"
interp_saved = interp_alias
interp_alias = "#{interp_alias}!"

interp_order: any = "0123456789012345"
interp_order = "#{interp_order}#{begin
  interp_order = 123
  '!'
end}"

nil_s: any = nil
nil_s = "#{nil_s}ok"

int_s: any = 42
int_s = "#{int_s}!"

b_interp: Builder | string = Builder.new("pre")
b_interp = "#{b_interp}!"

b_concat = Builder.new("b")
b_concat = b_concat.concat("!")

single = "solo"
single = "#{single}"

[saved, alias_ref, order_c, dbl.length, interp_saved, interp_alias, interp_order, nil_s, int_s, b_interp, b_concat.to_s, single]
"##;
    let out = Engine::new()
        .compile(semantics)
        .unwrap()
        .run(CallOptions::default())
        .unwrap();
    let arr = out.value.as_array().unwrap();
    assert_eq!(arr[0].as_bytes().unwrap(), b"0123456789012345");
    assert_eq!(arr[1].as_bytes().unwrap(), b"0123456789012345!");
    assert_eq!(arr[2].as_bytes().unwrap(), b"0123456789012345!");
    assert_eq!(arr[3].as_int(), Some(40));
    assert_eq!(arr[4].as_bytes().unwrap(), b"0123456789012345");
    assert_eq!(arr[5].as_bytes().unwrap(), b"0123456789012345!");
    assert_eq!(arr[6].as_bytes().unwrap(), b"0123456789012345!");
    assert_eq!(arr[7].as_bytes().unwrap(), b"ok");
    assert_eq!(arr[8].as_bytes().unwrap(), b"42!");
    assert_eq!(arr[9].as_bytes().unwrap(), b"pre!");
    assert_eq!(arr[10].as_bytes().unwrap(), b"b!");
    assert_eq!(arr[11].as_bytes().unwrap(), b"solo");
}

#[test]
fn in_place_add_helpers_reuse_unique_buffers_and_preserve_on_type_and_step_failures() {
    #[derive(Clone, Copy)]
    enum Outcome {
        Ok,
        Type,
        Steps,
    }
    let cases = [Outcome::Ok, Outcome::Type, Outcome::Steps];
    let text = b"0123456789abcdefghij";
    let one_chunk = CHUNK.div_ceil(64) as u64;

    // 1. concat_local reuses unique buffer and preserves on Type/Steps failures.
    let script = Engine::new().compile("nil").unwrap();
    for kind in cases {
        let mut execution =
            Execution::new(&script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let ctx = &mut execution.context;
        let storage = &mut execution.run.as_mut().unwrap().storage;
        let slot = storage.locals.data.len();
        let mut buf = Buffer::with_capacity(ctx, 64).unwrap();
        buf.extend(ctx, text).unwrap();
        let left = Value::from_bytes(ctx, buf).unwrap();
        let ptr = left.as_bytes().unwrap().as_ptr();
        storage.locals.push(ctx, Some(left.clone())).unwrap();
        match kind {
            Outcome::Ok => {
                let tail = ctx.bytes(b"!").unwrap();
                let updated = concat_local(ctx, storage, slot, left, &[tail]).unwrap();
                assert_eq!(updated.as_bytes().unwrap(), b"0123456789abcdefghij!");
                assert_eq!(updated.as_bytes().unwrap().as_ptr(), ptr);
            }
            Outcome::Type => {
                let err = concat_local(ctx, storage, slot, left, &[Value::int(5)]).unwrap_err();
                assert_eq!(err.kind, ErrorKind::Type);
                assert_eq!(
                    storage
                        .locals
                        .at(slot)
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
            Outcome::Steps => {
                let big = ctx.bytes(&[b'x'; 2 * CHUNK]).unwrap();
                ctx.options.limits.steps = Some(ctx.stats().steps + one_chunk);
                let err = concat_local(ctx, storage, slot, left, &[big]).unwrap_err();
                assert_eq!(err.kind, ErrorKind::Steps);
                assert_eq!(
                    storage
                        .locals
                        .at(slot)
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
        }
    }

    // 2. Host root binding (requires::add / requires::concat) and VM global (add_global).
    let glob_script = Engine::new().compile("format(\"x\")").unwrap();
    for kind in cases {
        let mut execution =
            Execution::new(&glob_script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let ctx = &mut execution.context;
        let run = execution.run.as_mut().unwrap();
        let storage = &mut run.storage;
        let program = storage.programs.at(0).unwrap().program.clone();
        let mut req_buf = Buffer::with_capacity(ctx, 64).unwrap();
        req_buf.extend(ctx, text).unwrap();
        let left_req = Value::from_bytes(ctx, req_buf).unwrap();
        let ptr_req = left_req.as_bytes().unwrap().as_ptr();
        requires::set(ctx, storage, "root_buf", &left_req).unwrap();

        let mut glob_buf = Buffer::with_capacity(ctx, 64).unwrap();
        glob_buf.extend(ctx, text).unwrap();
        let left_glob = Value::from_bytes(ctx, glob_buf).unwrap();
        let ptr_glob = left_glob.as_bytes().unwrap().as_ptr();
        let gslot = 0usize;
        if storage.globals.data.is_empty() {
            storage.globals.push(ctx, Some(left_glob.clone())).unwrap();
        } else {
            *storage.globals.at_mut(gslot).unwrap() = Some(left_glob.clone());
        }
        match kind {
            Outcome::Ok => {
                let out =
                    requires::add(ctx, storage, "root_buf", left_req, Value::bytes("!")).unwrap();
                assert_eq!(out.as_bytes().unwrap(), b"0123456789abcdefghij!");
                assert_eq!(out.as_bytes().unwrap().as_ptr(), ptr_req);

                let tail = ctx.bytes(b"?").unwrap();
                let cat = requires::concat(ctx, storage, "root_buf", out, &[tail]).unwrap();
                assert_eq!(cat.as_bytes().unwrap(), b"0123456789abcdefghij!?");
                assert_eq!(cat.as_bytes().unwrap().as_ptr(), ptr_req);

                let g_out = add_global(&program, ctx, storage, gslot, left_glob, Value::bytes("!"))
                    .unwrap();
                assert_eq!(g_out.as_bytes().unwrap(), b"0123456789abcdefghij!");
                assert_eq!(g_out.as_bytes().unwrap().as_ptr(), ptr_glob);
            }
            Outcome::Type => {
                assert_eq!(
                    requires::add(ctx, storage, "root_buf", left_req.clone(), Value::nil())
                        .unwrap_err()
                        .kind,
                    ErrorKind::Type
                );
                let mut reader = CallContext::new(CallOptions::default());
                assert_eq!(
                    requires::get(&mut reader, storage, "root_buf")
                        .unwrap()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
                assert_eq!(
                    requires::concat(ctx, storage, "root_buf", left_req, &[Value::int(1)])
                        .unwrap_err()
                        .kind,
                    ErrorKind::Type
                );
                let mut reader = CallContext::new(CallOptions::default());
                assert_eq!(
                    requires::get(&mut reader, storage, "root_buf")
                        .unwrap()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
                assert_eq!(
                    add_global(&program, ctx, storage, gslot, left_glob, Value::nil())
                        .unwrap_err()
                        .kind,
                    ErrorKind::Type
                );
                assert_eq!(
                    storage
                        .globals
                        .at(gslot)
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
            Outcome::Steps => {
                let big = ctx.bytes(&[b'x'; 2 * CHUNK]).unwrap();
                ctx.options.limits.steps = Some(ctx.stats().steps + one_chunk + 2);
                assert_eq!(
                    requires::add(ctx, storage, "root_buf", left_req, big)
                        .unwrap_err()
                        .kind,
                    ErrorKind::Steps
                );
                let mut reader = CallContext::new(CallOptions::default());
                assert_eq!(
                    requires::get(&mut reader, storage, "root_buf")
                        .unwrap()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
        }
    }

    // 3. Instance slots (objects::add_slot / objects::add_named) and class vars (namespaces::add).
    let class_script = Engine::new()
        .compile("class Box\n  @s: string\n  @@c: string = \"0123456789abcdefghij\"\n  def initialize\n    @s = \"0123456789abcdefghij\"\n  end\n  def read -> string\n    @s\n  end\n  def self.c -> string\n    @@c\n  end\nend\nBox.new")
        .unwrap();
    for kind in cases {
        let mut execution =
            Execution::new(&class_script, "__main__", &[], &[], CallOptions::default()).unwrap();
        let instance_val = execution
            .run
            .as_mut()
            .unwrap()
            .run(&mut execution.context)
            .unwrap();
        let Kind::Instance(instance) = instance_val.0 else {
            panic!("expected instance");
        };
        let ctx = &mut execution.context;
        let run = execution.run.as_mut().unwrap();
        let storage = &mut run.storage;
        let program = storage.programs.at(0).unwrap().program.clone();
        let module = instance.class().definition.index;
        let ivar_before = crate::objects::get_slot(ctx, &instance, 0).unwrap();
        let cvar_before = namespaces::field(&program, ctx, storage, module, "c")
            .unwrap()
            .unwrap();
        match kind {
            Outcome::Ok => {
                let ok_ivar =
                    crate::objects::add_slot(ctx, &instance, 0, ivar_before, &Value::bytes("!"))
                        .unwrap()
                        .unwrap();
                assert_eq!(ok_ivar.as_bytes().unwrap(), b"0123456789abcdefghij!");
                assert_eq!(
                    crate::objects::get_slot(ctx, &instance, 0)
                        .unwrap()
                        .as_bytes()
                        .unwrap(),
                    b"0123456789abcdefghij!"
                );

                let ok_cvar = namespaces::add(
                    &program,
                    ctx,
                    storage,
                    module,
                    "c",
                    cvar_before,
                    Value::bytes("!"),
                )
                .unwrap();
                assert_eq!(ok_cvar.as_bytes().unwrap(), b"0123456789abcdefghij!");
                assert_eq!(
                    namespaces::field(&program, ctx, storage, module, "c")
                        .unwrap()
                        .unwrap()
                        .as_bytes()
                        .unwrap(),
                    b"0123456789abcdefghij!"
                );
            }
            Outcome::Type => {
                assert_eq!(
                    crate::objects::add_slot(ctx, &instance, 0, ivar_before, &Value::nil())
                        .unwrap_err()
                        .kind,
                    ErrorKind::Type
                );
                let mut reader = CallContext::new(CallOptions::default());
                assert_eq!(
                    crate::objects::get_slot(&mut reader, &instance, 0)
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
                assert_eq!(
                    namespaces::add(
                        &program,
                        ctx,
                        storage,
                        module,
                        "c",
                        cvar_before,
                        Value::nil()
                    )
                    .unwrap_err()
                    .kind,
                    ErrorKind::Type
                );
                assert_eq!(
                    namespaces::field(&program, ctx, storage, module, "c")
                        .unwrap()
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
            Outcome::Steps => {
                let big = ctx.bytes(&[b'x'; 2 * CHUNK]).unwrap();
                ctx.options.limits.steps = Some(ctx.stats().steps + one_chunk + 2);
                assert_eq!(
                    crate::objects::add_slot(ctx, &instance, 0, ivar_before, &big)
                        .unwrap_err()
                        .kind,
                    ErrorKind::Steps
                );
                let mut reader = CallContext::new(CallOptions::default());
                assert_eq!(
                    crate::objects::get_slot(&mut reader, &instance, 0)
                        .unwrap()
                        .as_bytes(),
                    Some(text.as_slice())
                );
            }
        }
    }
}

#[test]
fn concat_store_encodes_concat_member_slot_and_preserves_instance_on_failure() {
    let body = r##"
class Box
  getter text: string
  def initialize(text: string)
    @text = text
  end
  def concat(s: string) -> Box
    if s == "boom"
      raise "concat-boom"
    end
    Box.new(@text + s)
  end
end
def run(iters: int) -> array<any>
  b = Box.new("a")
  i = 0
  while i < iters
    b = b.concat("b")
    i += 1
  end
  recovered = begin
    b = b.concat("boom")
    "unexpected"
  rescue RuntimeError
    b.text
  end
  [b.text.length, recovered.length]
end
"##;
    let build = |pad_count: usize| {
        let mut padding = String::from("class Pad\n");
        for idx in 0..pad_count {
            padding.push_str(&format!("  def m_{idx} -> int\n    0\n  end\n"));
        }
        padding.push_str("end\ndef dead_members(x: Pad) -> int\n  if false\n");
        for idx in 0..pad_count {
            padding.push_str(&format!("    x.m_{idx}\n"));
        }
        padding.push_str("  end\n  0\nend\n");
        format!("{padding}{body}")
    };

    let baseline = Engine::new().compile(&build(1)).unwrap();
    let baseline_short = baseline
        .call("run", &[Value::int(16)], CallOptions::default())
        .unwrap();
    let baseline_long = baseline
        .call("run", &[Value::int(128)], CallOptions::default())
        .unwrap();
    assert_eq!(
        baseline_long
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_int().unwrap())
            .collect::<Vec<_>>(),
        vec![129, 129]
    );

    // Place 5,000 distinct member names before `concat` so `concat` sits at a large
    // member slot, then verify `ConcatStore` encodes that slot directly (no scan).
    let padded = Engine::new().compile(&build(5_000)).unwrap();
    let padded_short = padded
        .call("run", &[Value::int(16)], CallOptions::default())
        .unwrap();
    let padded_long = padded
        .call("run", &[Value::int(128)], CallOptions::default())
        .unwrap();
    assert_eq!(
        padded_long
            .value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_int().unwrap())
            .collect::<Vec<_>>(),
        vec![129, 129]
    );
    assert_eq!(
        padded_long.stats.steps - padded_short.stats.steps,
        baseline_long.stats.steps - baseline_short.stats.steps
    );

    let program = &padded.inner.code.program;
    let concat_slot = program
        .extended
        .iter()
        .find_map(|ext| match *ext {
            crate::bytecode::Extended::ConcatStore(_, name, _, _) => Some(name),
            _ => None,
        })
        .expect("expected ConcatStore opcode for b = b.concat(...)");
    assert!(concat_slot >= 5_000, "unexpected slot {concat_slot}");
    assert_eq!(program.members.get(concat_slot as usize), Some("concat"));

    // Proven string receivers must not emit Op::PrepareMember on ConcatStore, so
    // an iteration takes one fewer step than an unproven union holding a string.
    let string_script = Engine::new()
        .compile(
            r#"
class Box
  def concat(s: string) -> Box
    self
  end
end
def grow_proven(n: int) -> string
  s = "a"
  i = 0
  while i < n
    s = s.concat("b")
    i += 1
  end
  s
end
def grow_union(flag: bool, n: int) -> Box | string
  s = if flag
    Box.new
  else
    "a"
  end
  i = 0
  while i < n
    s = s.concat("b")
    i += 1
  end
  s
end
"#,
        )
        .unwrap();
    let proven_16 = string_script
        .call("grow_proven", &[Value::int(16)], CallOptions::default())
        .unwrap();
    let proven_128 = string_script
        .call("grow_proven", &[Value::int(128)], CallOptions::default())
        .unwrap();
    let union_16 = string_script
        .call(
            "grow_union",
            &[Value::boolean(false), Value::int(16)],
            CallOptions::default(),
        )
        .unwrap();
    let union_128 = string_script
        .call(
            "grow_union",
            &[Value::boolean(false), Value::int(128)],
            CallOptions::default(),
        )
        .unwrap();
    assert_eq!(proven_128.value.as_bytes().unwrap().len(), 129);
    assert_eq!(union_128.value.as_bytes().unwrap().len(), 129);
    assert_eq!(
        (union_128.stats.steps - union_16.stats.steps)
            - (proven_128.stats.steps - proven_16.stats.steps),
        112
    );

    // An unproven hash missing `concat` must reject in Op::PrepareMember before
    // evaluating arguments, leaving the binding and side effects untouched.
    let hash_source = r#"
def run -> array<any>
  log = []
  x = { a: 1 }
  caught = begin
    x = x.concat(begin
      log << "arg-evaluated"
      raise "arg-boom"
    end)
    "unexpected"
  rescue RuntimeError => e
    e.message
  end
  [caught, x, log]
end
"#;
    let shell = Engine::new().compile("nil").unwrap();
    let crate::ScriptInner {
        code,
        loader,
        strict_effects,
        random_source,
        output_writer,
        error_writer,
    } = Arc::try_unwrap(shell.inner).ok().unwrap();
    let mut code = Arc::try_unwrap(code).ok().unwrap();
    code.program = crate::bytecode::compile(hash_source, Vec::new(), &()).unwrap();
    let hash_script = crate::Script {
        inner: Arc::new(crate::ScriptInner {
            code: Arc::new(code),
            loader,
            strict_effects,
            random_source,
            output_writer,
            error_writer,
        }),
    };
    let hash_out = hash_script
        .call("run", &[], CallOptions::default())
        .unwrap();
    let encoded = crate::stringify_json(&hash_out.value, CallOptions::default()).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(encoded.value.as_bytes().unwrap()).unwrap();
    let items = parsed.as_array().unwrap();
    let message = items[0].as_str().unwrap();
    assert!(message.contains("concat"), "unexpected error: {message}");
    assert_ne!(message, "arg-boom");
    assert_eq!(items[1], serde_json::json!({ "a": 1 }));
    assert_eq!(items[2], serde_json::json!([]));
}
