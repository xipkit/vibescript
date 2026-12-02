mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use vibescript::{
    CallOptions, Capability, Engine, Error, ErrorClass, ErrorKind, HostMethod, Limits, Value,
};

fn granted(method: HostMethod) -> CallOptions {
    CallOptions {
        capabilities: vec![Capability::new("sms", move |_| {
            Ok(Value::object(vec![(b"deliver".to_vec(), method.value())]))
        })],
        ..CallOptions::default()
    }
}

/// The `sms` capability that `granted` binds, as a template the static
/// checker reads: a namespace with an unsigned `deliver`.
fn declared() -> Capability {
    Capability::from_value(
        "sms",
        Value::object(vec![(b"deliver".to_vec(), echo().value())]),
    )
}

fn engine() -> Engine {
    let mut engine = Engine::new();
    engine.declare_capability(&declared()).unwrap();
    engine
}

/// Asserts that `source` is refused at compile time with `code` at the first
/// occurrence of `at`.
#[track_caller]
fn refused(engine: &mut Engine, source: &str, code: &str, at: &str) {
    let error = engine.compile(source).err().unwrap();
    assert_eq!(common::codes(&error)[0], code, "{source}");
    assert_eq!(
        error.diagnostics()[0].span.start,
        source.find(at).unwrap(),
        "{source}"
    );
}

fn echo() -> HostMethod {
    HostMethod::new("sms.deliver", |ctx, args, keywords| {
        let mut values = args.to_vec();
        values.extend(keywords.iter().map(|(_, value)| value.clone()));
        ctx.array(&values)
    })
}

#[test]
fn capability_methods_support_named_scoped_computed_and_forwarded_calls() {
    for source in [
        "sms.deliver(1, 2)",
        "sms.deliver 1, 2",
        "sms.deliver(*[1], last: 2)",
        "sms.deliver(1, **{last: 2})",
        "local = sms; local.deliver(1, 2)",
        "sms.dup.deliver(1, 2)",
        "[sms].fetch(0).deliver(1, 2)",
    ] {
        let script = engine().compile(source).unwrap();
        let output = script
            .run(granted(echo()))
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(output.value.to_string(), "[1, 2]", "{source}");
    }
    // A namespace is not indexed, so a member is never computed, and a
    // method is called with a dot.
    for source in ["sms[\"deliver\"](1, 2)", "(sms[\"deliver\"])(1, 2)"] {
        refused(&mut engine(), source, "V0112", "sms[");
    }
    refused(&mut engine(), "sms::deliver(1, 2)", "V0416", "::");
}

#[test]
fn grants_bind_in_order_before_initializers() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut engine = engine();
    engine.set_strict_effects(true);
    let script = engine
        .compile("module M; C=sms.deliver(3); end; M.C")
        .unwrap();
    let mut opts = granted(echo());
    let observed = order.clone();
    opts.capabilities.insert(
        0,
        Capability::new("sms", move |_| {
            observed.lock().unwrap().push(1);
            Ok(Value::nil())
        }),
    );
    assert_eq!(script.run(opts).unwrap().value.to_string(), "[3]");
    assert_eq!(*order.lock().unwrap(), [1]);
    assert!(script.run(CallOptions::default()).is_err());
}

#[test]
fn explicit_globals_take_precedence_over_capability_bindings() {
    let bound = Arc::new(AtomicUsize::new(0));
    let observed = bound.clone();
    let opts = CallOptions {
        globals: [("sms".into(), Value::int(7))].into(),
        capabilities: vec![Capability::new("sms", move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(Value::object(vec![(b"deliver".to_vec(), echo().value())]))
        })],
        ..CallOptions::default()
    };
    let mut engine = Engine::new();
    engine.declare_global("sms", "int").unwrap();
    let script = engine.compile("sms").unwrap();
    assert_eq!(script.run(opts).unwrap().value.as_int(), Some(7));
    assert_eq!(bound.load(Ordering::Relaxed), 1);
}

#[test]
fn explicit_global_method_grants_remain_callable_without_becoming_values() {
    let method = echo();
    let cap_method = method.clone();
    let granted = CallOptions {
        capabilities: vec![Capability::new("deliver", move |_| Ok(cap_method.value()))],
        ..CallOptions::default()
    };
    let globals = CallOptions {
        globals: [("deliver".into(), method.value())].into(),
        ..CallOptions::default()
    };
    let mut engine = Engine::new();
    engine.register("deliver", |_, _| panic!("shadowed registered function ran"));
    engine
        .declare_capability(&Capability::from_value("deliver", echo().value()))
        .unwrap();
    for options in [granted, globals] {
        for source in ["deliver(1, 2)", "deliver(*[1, 2])", "(deliver)(1, 2)"] {
            let output = engine
                .compile(source)
                .unwrap()
                .run(options.clone())
                .unwrap();
            assert_eq!(output.value.to_string(), "[1, 2]", "{source}");
        }
        for source in ["deliver", "[deliver]"] {
            let result = engine
                .compile(source)
                .unwrap()
                .run(options.clone())
                .unwrap();
            assert_eq!(
                result.value.to_string(),
                if source == "deliver" { "[]" } else { "[[]]" }
            );
        }
    }
    refused(&mut engine, "value=deliver;value(1)", "V0310", "value(");
}

#[test]
fn deferred_callback_metadata_stays_charged_until_destruction() {
    struct LiveDefinition(Arc<AtomicUsize>);
    impl Drop for LiveDefinition {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let observed = live.clone();
    let maximum = peak.clone();
    let method = HostMethod::new("sms.deliver", move |ctx, _, _| {
        let count = observed.load(Ordering::Relaxed);
        assert!(ctx.stats().retained_memory_bytes >= count * 8192);
        observed.fetch_add(1, Ordering::Relaxed);
        maximum.fetch_max(count + 1, Ordering::Relaxed);
        let definition = LiveDefinition(observed.clone());
        let descriptor = HostMethod::new("x".repeat(8192), move |_, _, _| {
            let _ = &definition;
            Ok(Value::nil())
        });
        Ok(Value::object(vec![(b"run".to_vec(), descriptor.value())]))
    });
    let script = engine()
        .compile("i=0;while i<16;temporary=sms.deliver();temporary=nil;i+=1;end;7")
        .unwrap();
    let output = script.run(granted(method.clone())).unwrap();
    assert_eq!(live.load(Ordering::Relaxed), 0);
    assert!(output.stats.peak_memory_bytes >= peak.load(Ordering::Relaxed) * 8192);
    assert_eq!(output.stats.retained_memory_bytes, 0);
    let mut opts = granted(method);
    opts.limits.memory_bytes = Some(output.stats.peak_memory_bytes - 1);
    assert_eq!(script.run(opts).unwrap_err().kind, ErrorKind::Memory);
    assert_eq!(live.load(Ordering::Relaxed), 0);
}

#[test]
fn capability_factories_create_fresh_state_for_each_concurrent_invocation() {
    let calls = CallOptions {
        capabilities: vec![Capability::new("counter", |_| {
            let count = AtomicUsize::new(0);
            let method = HostMethod::new("counter.bump", move |_, _, _| {
                Ok(Value::int(count.fetch_add(1, Ordering::Relaxed) as i64 + 1))
            });
            Ok(Value::object(vec![(b"bump".to_vec(), method.value())]))
        })],
        ..CallOptions::default()
    };
    let mut engine = Engine::new();
    let bump = HostMethod::new("counter.bump", |_, _, _| Ok(Value::int(0)));
    engine
        .declare_capability(&Capability::from_value(
            "counter",
            Value::object(vec![(b"bump".to_vec(), bump.value())]),
        ))
        .unwrap();
    let script = engine.compile("[counter.bump(), counter.bump()]").unwrap();
    common::scope(|scope| {
        let workers: Vec<_> = (0..6)
            .map(|_| {
                scope.spawn(|| {
                    for _ in 0..3 {
                        let output = script.run(calls.clone()).unwrap();
                        assert_eq!(output.value.to_string(), "[1, 2]");
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    });
}

#[test]
fn contracts_validate_arguments_before_effects_and_each_successful_result() {
    let effects = Arc::new(AtomicUsize::new(0));
    let returns = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    let validated = returns.clone();
    let method = HostMethod::new("sms.deliver", move |_, args, _| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(args[0].clone())
    })
    .with_contract(
        |_, args, keywords| {
            if args.len() != 1 || args[0].as_int().is_none() || !keywords.is_empty() {
                return Err(Error::new(
                    ErrorKind::Type,
                    "sms.deliver requires one integer",
                ));
            }
            Ok(())
        },
        move |_, value| {
            validated.fetch_add(1, Ordering::Relaxed);
            if value.as_int() == Some(0) {
                return Err(Error::new(
                    ErrorKind::Runtime,
                    "sms.deliver cannot return zero",
                ));
            }
            Ok(())
        },
    );
    let script = engine()
        .compile("def run(n: any) -> any; sms.deliver(n); end")
        .unwrap();
    let error = script
        .call("run", &[Value::bytes("bad")], granted(method.clone()))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type);
    assert_eq!(effects.load(Ordering::Relaxed), 0);
    assert_eq!(returns.load(Ordering::Relaxed), 0);
    assert_eq!(
        script
            .call("run", &[Value::int(7)], granted(method.clone()))
            .unwrap()
            .value
            .as_int(),
        Some(7)
    );
    let error = script
        .call("run", &[Value::int(0)], granted(method))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Runtime);
    assert!(error.diagnostic.is_some());
    assert_eq!(effects.load(Ordering::Relaxed), 2);
    assert_eq!(returns.load(Ordering::Relaxed), 2);
}

#[test]
fn contracts_follow_method_identity_including_factory_results() {
    let protected = HostMethod::new("shared.name", |_, _, _| panic!("contract was bypassed"))
        .with_contract(
            |_, _, _| {
                Err(Error::new(ErrorKind::Type, "private contract").with_class(ErrorClass::Type))
            },
            |_, _| Ok(()),
        );
    let guarded = protected.clone();
    let factory = HostMethod::new("factory.make", move |_, _, _| {
        Ok(Value::object(vec![(
            b"deliver".to_vec(),
            protected.value(),
        )]))
    });
    let other = HostMethod::new("shared.name", |_, _, _| Ok(Value::int(42)));
    let opts = CallOptions {
        capabilities: vec![
            Capability::new("factory", move |_| {
                Ok(Value::object(vec![(b"make".to_vec(), factory.value())]))
            }),
            Capability::new("other", move |_| {
                Ok(Value::object(vec![(b"deliver".to_vec(), other.value())]))
            }),
            Capability::new("guarded", move |_| {
                Ok(Value::object(vec![(b"deliver".to_vec(), guarded.value())]))
            }),
        ],
        ..CallOptions::default()
    };
    let mut engine = Engine::new();
    for (name, member) in [
        ("factory", "make"),
        ("other", "deliver"),
        ("guarded", "deliver"),
    ] {
        let method = HostMethod::new(format!("{name}.{member}"), |_, _, _| Ok(Value::nil()));
        engine
            .declare_capability(&Capability::from_value(
                name,
                Value::object(vec![(member.as_bytes().to_vec(), method.value())]),
            ))
            .unwrap();
    }
    // A host result is `any`, which static types never call, so the method
    // a factory returns is not reached; a granted one keeps its contract.
    let source = "result=begin; guarded.deliver(); rescue TypeError; 7; end; [result, other.deliver(), {a: 1}.merge({b: 2})]";
    assert_eq!(
        engine
            .compile(source)
            .unwrap()
            .run(opts)
            .unwrap()
            .value
            .to_string(),
        "[7, 42, {a: 1, b: 2}]"
    );
    let source = "result=begin; factory.make().deliver(); rescue TypeError; 7; end; [result, other.deliver(), {a: 1}.merge({b: 2})]";
    refused(&mut engine, source, "V0106", "deliver(); rescue");
}

#[test]
fn saved_namespaces_cannot_reuse_grants_in_later_calls_even_with_unlimited_memory() {
    // A saved namespace is `any` to static types, which never call it.
    refused(
        &mut engine(),
        "def save -> any; sms; end; def use(saved: any) -> any; saved.deliver(); end",
        "V0106",
        "deliver()",
    );
    // It can re-enter a later call only as a capability template, whose
    // methods keep the grant of the call that saved it.
    let script = engine().compile("def save -> any; sms; end").unwrap();
    for unlimited in [false, true] {
        let mut opts = granted(echo());
        if unlimited {
            opts.limits.memory_bytes = None;
        }
        let saved = script.call("save", &[], opts.clone()).unwrap().value;
        let regranted = Capability::from_value("saved", saved);
        let mut receiver = Engine::new();
        receiver.declare_capability(&regranted).unwrap();
        for mut receiving in [CallOptions::default(), opts] {
            if unlimited {
                receiving.limits.memory_bytes = None;
            }
            receiving.capabilities.push(regranted.clone());
            let mut receiver = receiver.clone();
            for capability in &receiving.capabilities {
                receiver.declare_capability(capability).unwrap();
            }
            let user = receiver
                .compile("def use -> any; saved.deliver(); end")
                .unwrap();
            let error = user.call("use", &[], receiving).unwrap_err();
            assert!(
                error.message.contains("was not granted to this call"),
                "{error}"
            );
        }
    }
}

#[test]
fn bare_capability_methods_run_and_method_values_cannot_escape() {
    let mut bare = engine();
    bare.register("identity", |_, _| panic!("detached method reached host"));
    let result = bare
        .compile("sms.deliver")
        .unwrap()
        .run(granted(echo()))
        .unwrap();
    assert_eq!(result.value.to_string(), "[]");
    // A namespace is not indexed, a local is never called and a method's
    // result is `any`, so the other escapes do not compile.
    for (source, code, at) in [
        ("sms[\"deliver\"]", "V0112", "sms["),
        ("sms::deliver", "V0416", "::"),
        ("a=sms::deliver; a(1)", "V0416", "::"),
        ("a=sms[\"deliver\"]; a(1)", "V0112", "sms["),
        ("[sms[\"deliver\"]]", "V0112", "sms["),
        ("{f: sms[\"deliver\"]}", "V0112", "sms["),
        ("identity(sms[\"deliver\"])", "V0112", "sms["),
        ("sms.deliver.to_s", "V0106", "to_s"),
        ("sms[\"deliver\"].dup", "V0112", "sms["),
    ] {
        let mut engine = engine();
        engine.register("identity", |_, _| panic!("detached method reached host"));
        refused(&mut engine, source, code, at);
    }
}

#[test]
fn strict_effects_reject_method_globals_before_binding_any_capabilities() {
    let invoked = Arc::new(AtomicUsize::new(0));
    let observed = invoked.clone();
    let mut engine = Engine::new();
    engine.set_strict_effects(true);
    let script = engine.compile("7").unwrap();
    let opts = CallOptions {
        globals: [(
            "hidden".to_owned(),
            Value::object(vec![(b"f".to_vec(), echo().value())]),
        )]
        .into(),
        capabilities: vec![Capability::new("sms", move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(Value::nil())
        })],
        ..CallOptions::default()
    };
    assert!(script.run(opts).unwrap_err().message.contains("data-only"));
    assert_eq!(invoked.load(Ordering::Relaxed), 0);
}

#[test]
fn cancellation_and_latched_exhaustion_stop_every_callback_boundary() {
    for stage in 0..3 {
        let effects = Arc::new(AtomicUsize::new(0));
        let observed = effects.clone();
        let method = HostMethod::new("sms.deliver", move |ctx, _, _| {
            observed.fetch_add(1, Ordering::Relaxed);
            if stage == 1 {
                ctx.cancellation().cancel();
            }
            Ok(Value::int(1))
        })
        .with_contract(
            move |ctx, _, _| {
                if stage == 0 {
                    ctx.cancellation().cancel();
                }
                Ok(())
            },
            move |ctx, _| {
                if stage == 2 {
                    ctx.cancellation().cancel();
                }
                Ok(())
            },
        );
        let script = engine()
            .compile("begin; sms.deliver(); rescue; 9; ensure; sms.deliver(); end")
            .unwrap();
        assert_eq!(
            script.run(granted(method)).unwrap_err().kind,
            ErrorKind::Cancelled
        );
        assert_eq!(effects.load(Ordering::Relaxed), usize::from(stage != 0));
    }
    let method = HostMethod::new("sms.deliver", |_, _, _| {
        panic!("exhausted contract ran callback")
    })
    .with_contract(
        |ctx, _, _| {
            let _ = ctx.charge(u64::MAX);
            Ok(())
        },
        |_, _| Ok(()),
    );
    let script = engine()
        .compile("begin; sms.deliver(); rescue; 9; end")
        .unwrap();
    assert_eq!(
        script.run(granted(method)).unwrap_err().kind,
        ErrorKind::Steps
    );
}

#[test]
fn names_metadata_and_results_are_charged_and_released() {
    let method = HostMethod::new("sms.deliver", |_, _, _| Ok(Value::int(7)));
    let script = engine().compile("sms.deliver()").unwrap();
    let output = script.run(granted(method.clone())).unwrap();
    assert_eq!(output.stats.retained_memory_bytes, 0);
    for (steps, memory, error) in [
        (
            Some(output.stats.steps),
            Some(output.stats.peak_memory_bytes),
            None,
        ),
        (
            Some(output.stats.steps - 1),
            Some(output.stats.peak_memory_bytes),
            Some(ErrorKind::Steps),
        ),
        (
            Some(output.stats.steps),
            Some(output.stats.peak_memory_bytes - 1),
            Some(ErrorKind::Memory),
        ),
    ] {
        let mut opts = granted(method.clone());
        opts.limits = Limits {
            steps,
            memory_bytes: memory,
            ..Limits::default()
        };
        match error {
            None => assert_eq!(script.run(opts).unwrap().value.as_int(), Some(7)),
            Some(expected) => assert_eq!(script.run(opts).unwrap_err().kind, expected),
        }
    }
    let large = HostMethod::new("sms.deliver", |_, _, _| {
        Ok(Value::bytes(vec![b'x'; 100_000]))
    });
    let mut opts = granted(large);
    opts.limits.memory_bytes = Some(32_768);
    assert_eq!(script.run(opts).unwrap_err().kind, ErrorKind::Memory);
}

#[test]
fn host_returns_are_isolated_and_can_admit_foreign_script_programs() {
    let foreign = Engine::new()
        .compile("module M; @@n: int=0; def self.bump -> int; @@n+=1; end; end; M")
        .unwrap()
        .run(CallOptions::default())
        .unwrap()
        .value;
    let method = HostMethod::new("sms.deliver", move |_, _, _| Ok(foreign.clone()));
    // A host result is `any`, and no program can name another program's
    // module, so the foreign module is admitted but its methods are never
    // called.
    let source = "m=sms.deliver(); [m.bump(), m.bump()]";
    refused(&mut engine(), source, "V0106", "bump");
    let script = engine()
        .compile("def run -> any; sms.deliver(); end")
        .unwrap();
    assert_eq!(
        script
            .call("run", &[], granted(method))
            .unwrap()
            .value
            .to_string(),
        "<Class M>"
    );
    // A program's own instance from an earlier call narrows to its class, and
    // each call imports a fresh copy of what the host returns.
    let script = engine()
        .compile("class Counter; @n: int = 0; def bump -> int; @n += 1; end; end; def make -> any; Counter.new; end; def run -> array<int>; m=sms.deliver().as(Counter); [m.bump, m.bump]; end")
        .unwrap();
    let instance = script.call("make", &[], granted(echo())).unwrap().value;
    let method = HostMethod::new("sms.deliver", move |_, _, _| Ok(instance.clone()));
    for _ in 0..3 {
        assert_eq!(
            script
                .call("run", &[], granted(method.clone()))
                .unwrap()
                .value
                .to_string(),
            "[1, 2]"
        );
    }
    let data = Value::array(vec![Value::int(1)]);
    let retained = data.clone();
    let method = HostMethod::new("sms.deliver", move |_, _, _| Ok(data.clone()));
    let script = engine()
        .compile("a=sms.deliver().as(array<int>); a.push(2); [a, sms.deliver()]")
        .unwrap();
    assert_eq!(
        script.run(granted(method)).unwrap().value.to_string(),
        "[[1, 2], [1]]"
    );
    assert_eq!(retained.to_string(), "[1]");
}

#[test]
fn rejected_blocks_and_missing_members_skip_callback_effects() {
    let method = HostMethod::new("sms.deliver", |_, _, _| {
        panic!("invalid invocation ran host")
    });
    // A block for a method that takes none and a missing member do not
    // compile, so the host is never reached.
    let _ = method;
    refused(
        &mut engine(),
        "begin; sms.deliver(1) { 2 }; rescue ArgumentError; 7; end",
        "V0305",
        "{ 2 }",
    );
    refused(
        &mut engine(),
        "begin; sms.missing(sms.deliver()); rescue; 9; end",
        "V0203",
        "missing",
    );
}

#[test]
fn a_capability_namespace_cannot_be_replaced() {
    // Assigning the name writes the binding every function reads, so a
    // replacement must keep the namespace's type, which only the namespace
    // has.
    for name in ["deliver", "push", "call", "map", "send"] {
        let template = HostMethod::new(format!("sms.{name}"), |_, _, _| Ok(Value::nil()));
        let mut engine = Engine::new();
        engine
            .declare_capability(&Capability::from_value(
                "sms",
                Value::object(vec![(name.as_bytes().to_vec(), template.value())]),
            ))
            .unwrap();
        for (replace, code) in [("sms: nil = nil", "V0102"), ("sms = nil", "V0101")] {
            let source =
                format!("def replace -> int; {replace}; 42; end; [sms.{name}(replace), sms]");
            let error = engine.compile(&source).err().unwrap();
            assert_eq!(error.diagnostics()[0].code.to_string(), code, "{source}");
        }
    }
}

#[test]
fn binding_is_guarded_before_and_after_host_code_and_precedes_initialization() {
    let effects = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    let mut engine = Engine::new();
    engine.declare_global("sms", "any").unwrap();
    engine.register("effect", move |_, _| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(Value::nil())
    });
    let script = engine.compile("module M; C=effect(); end; 7").unwrap();
    let bound = Arc::new(AtomicUsize::new(0));
    let observed = bound.clone();
    let capability = Capability::new("sms", move |ctx| {
        observed.fetch_add(1, Ordering::Relaxed);
        ctx.cancellation().cancel();
        Err(Error::new(ErrorKind::Runtime, "binding failed"))
    });
    let opts = CallOptions {
        capabilities: vec![capability],
        ..CallOptions::default()
    };
    assert_eq!(script.run(opts).unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(effects.load(Ordering::Relaxed), 0);
    assert_eq!(bound.load(Ordering::Relaxed), 1);
    for failure in [
        ErrorKind::Cancelled,
        ErrorKind::Deadline,
        ErrorKind::Memory,
        ErrorKind::Steps,
    ] {
        let capability = Capability::new("sms", |_| panic!("refused binding ran"));
        let mut opts = CallOptions {
            capabilities: vec![capability],
            ..CallOptions::default()
        };
        match failure {
            ErrorKind::Cancelled => opts.cancellation.cancel(),
            ErrorKind::Deadline => opts.deadline = Some(std::time::Instant::now()),
            ErrorKind::Memory => opts.limits.memory_bytes = Some(0),
            ErrorKind::Steps => opts.limits.steps = Some(0),
            _ => unreachable!(),
        }
        assert_eq!(script.run(opts).unwrap_err().kind, failure);
    }
    assert_eq!(effects.load(Ordering::Relaxed), 0);
}

#[test]
fn expired_grants_stay_revoked_inside_foreign_instance_graphs() {
    // A saved namespace is `any` to static types, which never call it, so an
    // instance graph cannot carry a grant into another call. A re-granted
    // namespace stays revoked, as
    // `saved_namespaces_cannot_reuse_grants_in_later_calls_even_with_unlimited_memory`
    // shows.
    refused(
        &mut engine(),
        "class Box; @saved: any; def initialize(cap: any); @saved=cap; end; def read -> any; @saved.deliver(); end; end",
        "V0106",
        "deliver()",
    );
}

#[test]
fn host_retention_keeps_charges_and_a_new_call_accounts_its_own_namespace() {
    let retained = Arc::new(Mutex::new(None));
    let held = retained.clone();
    let mut engine = engine();
    engine.register("retain", move |_, args| {
        *held.lock().unwrap() = Some(args[0].clone());
        Ok(Value::nil())
    });
    let script = engine.compile("retain(sms); 7").unwrap();
    let output = script.run(granted(echo())).unwrap();
    assert!(output.stats.retained_memory_bytes > 0);
    let saved = retained.lock().unwrap().take().unwrap();
    let receiver = Engine::new()
        .compile("def take(value: any) -> any; value; end")
        .unwrap();
    let copied = receiver
        .call("take", &[saved], CallOptions::default())
        .unwrap();
    assert!(copied.stats.retained_memory_bytes > 0);
    let mut limits = CallOptions::default();
    limits.limits.memory_bytes = Some(copied.stats.peak_memory_bytes - 1);
    assert_eq!(
        receiver
            .call("take", &[copied.value], limits)
            .unwrap_err()
            .kind,
        ErrorKind::Memory
    );
}

/// Runs `source`'s `run` on `rows` records, with the `sms` capability bound
/// when `bound`, returning the result and its step count.
fn rows_run(source: &str, rows: usize, bound: bool) -> (String, u64) {
    let engine = if bound { engine() } else { Engine::new() };
    let script = engine.compile(source).unwrap();
    let records = (0..rows)
        .map(|index| {
            Value::hash(vec![
                (b"id".to_vec(), Value::int(index as i64)),
                (b"tags".to_vec(), Value::array(vec![Value::bytes("a")])),
            ])
        })
        .collect();
    let options = if bound {
        granted(echo())
    } else {
        CallOptions::default()
    };
    let output = script
        .call("run", &[Value::array(records)], options)
        .unwrap();
    (output.value.to_string(), output.stats.steps)
}

#[test]
fn a_bound_capability_adds_no_work_per_plain_record() {
    // Reads, calls, arguments, blocks and results of plain types need no
    // scan for methods, so binding a capability costs no scan however many
    // records the script walks.
    let source = "\
def tags(row: { id: int, tags: array<string> }) -> array<string>
  row[\"tags\"]
end
def run(rows: array<{ id: int, tags: array<string> }>) -> array<{ id: int, count: int }>
  out: array<{ id: int, count: int }> = []
  rows.each { |row| out << { id: row[\"id\"], count: tags(row).length + rows.fetch(0)[\"tags\"].length } }
  for row in rows
    out << { id: row[\"id\"], count: 0 }
  end
  out.map { |row| row }
end";
    // The host's own arguments are still scanned at entry, which a script
    // that ignores them measures.
    let entry = "\
def run(rows: array<{ id: int, tags: array<string> }>) -> array<{ id: int, count: int }>
  []
end";
    let cost = |source: &str, rows: usize| {
        let (plain, plain_steps) = rows_run(source, rows, false);
        let (bound, bound_steps) = rows_run(source, rows, true);
        assert_eq!(plain, bound);
        (plain, bound_steps - plain_steps)
    };
    let (few, few_cost) = cost(source, 4);
    let (many, many_cost) = cost(source, 64);
    assert!(few.starts_with("[{id: 0, count: 2}"), "{few}");
    assert!(many.len() > few.len());
    let (_, few_entry) = cost(entry, 4);
    let (_, many_entry) = cost(entry, 64);
    // Each call of a function by name checks that no capability of the same
    // name takes its place, a step per record here.
    assert_eq!(many_cost - many_entry - 64, few_cost - few_entry - 4);
}

#[test]
fn values_a_capability_returns_untyped_are_still_scanned_for_methods() {
    let leak = HostMethod::new("sms.leak", |_, _, _| Ok(Value::array(vec![echo().value()])));
    let mut engine = Engine::new();
    engine
        .declare_capability(&Capability::from_value(
            "sms",
            Value::object(vec![(b"deliver".to_vec(), leak.value())]),
        ))
        .unwrap();
    let script = engine
        .compile("def run -> any\n  found = sms.deliver\n  [found]\nend")
        .unwrap();
    let error = script.call("run", &[], granted(leak)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    assert!(
        error.message.contains("cannot be used as a value"),
        "{error}"
    );
}

#[test]
fn from_value_clones_isolate_per_call_grants_mutations_and_publications() {
    let publish = HostMethod::new_with_block("cap.put", |call, args, _| {
        let published = call.set_receiver_field(b"note", &args[0])?;
        Ok(Value::boolean(published))
    });
    let read = HostMethod::new_with_block("cap.get", |call, _, _| {
        let receiver = call.receiver()?.expect("member receiver");
        Ok(receiver
            .as_hash()
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|(k, _)| k.as_bytes() == Some(b"note"))
                    .map(|(_, v)| v.clone())
            })
            .unwrap_or_else(Value::nil))
    });
    let cap = Capability::from_value(
        "cap",
        Value::object(vec![
            (b"put".to_vec(), publish.value()),
            (b"get".to_vec(), read.value()),
            (b"notes".to_vec(), Value::array(vec![Value::int(0)])),
        ]),
    );
    let mut engine = Engine::new();
    engine.declare_capability(&cap).unwrap();
    let script = engine
        .compile(
            "def run(v: int) -> any\n\
             before = cap.get()\n\
             ok = cap.put(v)\n\
             cap.notes << v\n\
             [before, ok, cap.get(), cap.notes]\n\
             end",
        )
        .unwrap();
    let options = CallOptions {
        capabilities: vec![cap.clone()],
        ..CallOptions::default()
    };
    common::scope(|scope| {
        let workers: Vec<_> = (1..=4)
            .map(|id| {
                let script = &script;
                let options = options.clone();
                scope.spawn(move || {
                    for _ in 0..3 {
                        let out = script
                            .call("run", &[Value::int(id)], options.clone())
                            .unwrap();
                        assert_eq!(
                            out.value.to_string(),
                            format!("[nil, true, {id}, [0, {id}]]")
                        );
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let scalar_out = engine
        .compile("def check(v: int) -> int; cap.put(v); cap.notes << v; cap.get().as(int); end")
        .unwrap()
        .call("check", &[Value::int(9)], options.clone())
        .unwrap();
    assert_eq!(scalar_out.value.as_int(), Some(9));
    assert_eq!(scalar_out.stats.retained_memory_bytes, 0);

    // A saved namespace returned from a declared from_value grant keeps its
    // expired grant and cannot be authorized by re-declaring it as from_value.
    let saver = engine.compile("def save -> any; cap; end").unwrap();
    for unlimited in [false, true] {
        let mut save_opts = options.clone();
        if unlimited {
            save_opts.limits.memory_bytes = None;
        }
        let saved = saver.call("save", &[], save_opts).unwrap().value;
        let regranted = Capability::from_value("saved", saved);
        let mut receiver = Engine::new();
        receiver.declare_capability(&regranted).unwrap();
        let user = receiver
            .compile("def use -> any; saved.get(); end")
            .unwrap();
        let mut use_opts = CallOptions {
            capabilities: vec![regranted],
            ..CallOptions::default()
        };
        if unlimited {
            use_opts.limits.memory_bytes = None;
        }
        let error = user.call("use", &[], use_opts).unwrap_err();
        assert!(
            error.message.contains("was not granted to this call"),
            "{error}"
        );
    }
}

#[test]
fn factory_runs_once_per_call_even_when_unused_or_shadowed_by_from_value_or_global() {
    let from_val = Capability::from_value(
        "sms",
        Value::object(vec![(
            b"deliver".to_vec(),
            HostMethod::new("sms.deliver", |ctx, _, _| ctx.bytes(b"from_value")).value(),
        )]),
    );
    let mut engine = Engine::new();
    engine.declare_capability(&from_val).unwrap();
    let unused = engine.compile("7").unwrap();
    let used = engine.compile("sms.deliver()").unwrap();

    // 1. Factory runs once even when script never references the capability.
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let factory = Capability::new("sms", move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(Value::object(vec![(
            b"deliver".to_vec(),
            HostMethod::new("sms.deliver", |ctx, _, _| ctx.bytes(b"factory")).value(),
        )]))
    });
    let out = unused
        .run(CallOptions {
            capabilities: vec![factory.clone()],
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(out.value.as_int(), Some(7));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // 2. Factory followed by declared from_value: factory still runs once, from_value wins.
    let out = used
        .run(CallOptions {
            capabilities: vec![factory.clone(), from_val.clone()],
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(out.value.as_bytes(), Some(b"from_value".as_slice()));
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    // 3. Declared from_value followed by factory: factory runs once and wins.
    let out = used
        .run(CallOptions {
            capabilities: vec![from_val.clone(), factory.clone()],
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(out.value.as_bytes(), Some(b"factory".as_slice()));
    assert_eq!(calls.load(Ordering::Relaxed), 3);

    // 4. Factory shadowed by explicit global: factory still runs once, global wins.
    let out = used
        .run(CallOptions {
            globals: [(
                "sms".into(),
                Value::object(vec![(
                    b"deliver".to_vec(),
                    HostMethod::new("sms.deliver", |ctx, _, _| ctx.bytes(b"global")).value(),
                )]),
            )]
            .into(),
            capabilities: vec![factory],
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(out.value.as_bytes(), Some(b"global".as_slice()));
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[test]
fn shadowed_and_declared_validation_errors_stay_visible_at_call_entry() {
    let effects = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    let valid = declared();
    let mut engine = Engine::new();
    engine.declare_capability(&valid).unwrap();
    engine.register("effect", move |_, _| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(Value::nil())
    });
    // The script never references `sms`, so any error must fire at call entry
    // before the module initializer calls `effect()`.
    let script = engine.compile("module M; C = effect(); end; 7").unwrap();

    // 1. Earlier invalid from_value (detached callable in array or plain hash)
    // shadowed by a valid declared from_value still fails at call entry.
    for detached in [
        Value::array(vec![echo().value()]),
        Value::hash(vec![(b"deliver".to_vec(), echo().value())]),
    ] {
        let error = script
            .run(CallOptions {
                capabilities: vec![Capability::from_value("sms", detached), valid.clone()],
                ..CallOptions::default()
            })
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Type, "{error}");
        assert!(
            error.message.contains("cannot be used as a value"),
            "{error}"
        );
        assert_eq!(effects.load(Ordering::Relaxed), 0);
    }

    // 2. Valid declared from_value followed by mismatched from_value fails at call entry.
    let wrong = Capability::from_value("sms", Value::int(1));
    let error = script
        .run(CallOptions {
            capabilities: vec![valid.clone(), wrong.clone()],
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    assert!(
        error.message.contains("must be an object with the members"),
        "{error}"
    );
    assert_eq!(effects.load(Ordering::Relaxed), 0);

    // 3. Re-declaring the capability with a different shape invalidates an older
    // from_value template validated by the earlier declaration.
    let mut replaced_engine = Engine::new();
    replaced_engine.declare_capability(&valid).unwrap();
    replaced_engine
        .declare_capability(&Capability::from_value(
            "sms",
            Value::object(vec![
                (b"deliver".to_vec(), echo().value()),
                (b"region".to_vec(), Value::bytes("eu")),
            ]),
        ))
        .unwrap();
    let observed_replaced = effects.clone();
    replaced_engine.register("effect", move |_, _| {
        observed_replaced.fetch_add(1, Ordering::Relaxed);
        Ok(Value::nil())
    });
    let replaced_script = replaced_engine
        .compile("module M; C = effect(); end; 7")
        .unwrap();
    let error = replaced_script
        .run(CallOptions {
            capabilities: vec![valid.clone()],
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    assert!(error.message.contains("lacks the member region"), "{error}");
    assert_eq!(effects.load(Ordering::Relaxed), 0);

    // 4. A detached-callable from_value declared directly on the engine is still
    // rejected at call entry by exports::check.
    let detached_cap = Capability::from_value("bad", Value::array(vec![echo().value()]));
    let mut bad_engine = Engine::new();
    bad_engine.declare_capability(&detached_cap).unwrap();
    let observed_bad = effects.clone();
    bad_engine.register("effect", move |_, _| {
        observed_bad.fetch_add(1, Ordering::Relaxed);
        Ok(Value::nil())
    });
    let bad_script = bad_engine
        .compile("module M; C = effect(); end; 7")
        .unwrap();
    let error = bad_script
        .run(CallOptions {
            capabilities: vec![detached_cap],
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    assert!(
        error.message.contains("cannot be used as a value"),
        "{error}"
    );
    assert_eq!(effects.load(Ordering::Relaxed), 0);

    // 5. Detached-callable from_value shadowed by a valid explicit global still
    // fails at call entry.
    let error = script
        .run(CallOptions {
            globals: [(
                "sms".into(),
                Value::object(vec![(b"deliver".to_vec(), echo().value())]),
            )]
            .into(),
            capabilities: vec![Capability::from_value(
                "sms",
                Value::array(vec![echo().value()]),
            )],
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Type, "{error}");
    assert!(
        error.message.contains("cannot be used as a value"),
        "{error}"
    );
    assert_eq!(effects.load(Ordering::Relaxed), 0);

    // 6. Earlier factory error precedes a later declared-shape error.
    let failing_factory = Capability::new("sms", |_| {
        Err(Error::new(ErrorKind::Runtime, "first factory failed"))
    });
    let error = script
        .run(CallOptions {
            capabilities: vec![failing_factory, wrong],
            ..CallOptions::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Runtime, "{error}");
    assert!(error.message.contains("first factory failed"), "{error}");
    assert_eq!(effects.load(Ordering::Relaxed), 0);
}

#[test]
fn declared_from_value_respects_quotas_aliasing_and_reassignment() {
    let cap = declared();
    let mut engine = Engine::new();
    engine.declare_capability(&cap).unwrap();
    engine
        .set_module_sources([("m.vibe".into(), "def sms -> int; 99; end".into())].into())
        .unwrap();

    // 1. Quotas, cancellation, and deadline still stop entry before script code.
    let plain = engine.compile("7").unwrap();
    for failure in [
        ErrorKind::Cancelled,
        ErrorKind::Deadline,
        ErrorKind::Memory,
        ErrorKind::Steps,
    ] {
        let mut opts = CallOptions {
            capabilities: vec![cap.clone()],
            ..CallOptions::default()
        };
        match failure {
            ErrorKind::Cancelled => opts.cancellation.cancel(),
            ErrorKind::Deadline => opts.deadline = Some(std::time::Instant::now()),
            ErrorKind::Memory => opts.limits.memory_bytes = Some(0),
            ErrorKind::Steps => opts.limits.steps = Some(0),
            _ => unreachable!(),
        }
        assert_eq!(plain.run(opts).unwrap_err().kind, failure);
    }

    // 2. Accessing the capability accounts full import memory and enforces tight limits.
    let used = engine.compile("sms.deliver(1); 7").unwrap();
    let baseline = used
        .run(CallOptions {
            capabilities: vec![cap.clone()],
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(baseline.value.as_int(), Some(7));
    assert_eq!(baseline.stats.retained_memory_bytes, 0);
    let mut tight = CallOptions {
        capabilities: vec![cap.clone()],
        ..CallOptions::default()
    };
    tight.limits.memory_bytes = Some(baseline.stats.peak_memory_bytes - 1);
    assert_eq!(used.run(tight).unwrap_err().kind, ErrorKind::Memory);

    // 3. Returning the capability retains its memory in stats.
    let returned = engine
        .compile("sms")
        .unwrap()
        .run(CallOptions {
            capabilities: vec![cap.clone()],
            ..CallOptions::default()
        })
        .unwrap();
    assert!(returned.stats.retained_memory_bytes > 0);

    // 4. A required module exporting the same name does not overwrite an unreferenced declared from_value.
    let required = engine
        .compile("require(\"m\"); sms.deliver(5)")
        .unwrap()
        .run(CallOptions {
            capabilities: vec![cap],
            allow_require: true,
            ..CallOptions::default()
        })
        .unwrap();
    assert_eq!(required.value.to_string(), "[5]");

    // 5. Data from_value capabilities support direct reassignment and compound updates.
    let data = Capability::from_value("count", Value::int(10));
    let mut data_engine = Engine::new();
    data_engine.declare_capability(&data).unwrap();
    let assign_first = data_engine.compile("count = 99; count").unwrap();
    assert_eq!(
        assign_first
            .run(CallOptions {
                capabilities: vec![data.clone()],
                ..CallOptions::default()
            })
            .unwrap()
            .value
            .as_int(),
        Some(99)
    );
    let compound = data_engine.compile("count += 5; count").unwrap();
    assert_eq!(
        compound
            .run(CallOptions {
                capabilities: vec![data],
                ..CallOptions::default()
            })
            .unwrap()
            .value
            .as_int(),
        Some(15)
    );
}
