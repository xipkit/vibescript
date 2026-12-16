use super::*;
use crate::{CallOptions, CancellationToken, Limits};

fn graph(ctx: &mut CallContext, count: usize) -> Value {
    let mut nodes = Vec::new();
    for index in 0..count {
        let node = environment(ctx).unwrap();
        set(
            ctx,
            &node,
            "value",
            &Value::int(crate::numeric::to_i64(index)),
        )
        .unwrap();
        nodes.push(node);
    }
    for index in 0..count {
        let next = Value(Kind::Instance(nodes[(index + 1) % count].clone()));
        let mut links = Hash::empty();
        links
            .insert(ctx, Value::bytes("next"), next.clone())
            .unwrap();
        links.insert(ctx, Value::bytes("alias"), next).unwrap();
        links.set_object(true);
        links.tag = crate::hash::Tag::Match;
        let links = Value::from_hash(ctx, links).unwrap();
        let links = ctx.array(&[links]).unwrap();
        set(ctx, &nodes[index], "links", &links).unwrap();
    }
    Value(Kind::Instance(nodes[0].clone()))
}

fn instance(value: &Value) -> &Arc<Instance> {
    let Kind::Instance(value) = &value.0 else {
        panic!("instance required");
    };
    value
}

fn next(ctx: &mut CallContext, node: &Arc<Instance>) -> Arc<Instance> {
    let links = field(ctx, node, "links").unwrap().unwrap();
    let Kind::Hash(links) = &links.as_array().unwrap()[0].0 else {
        panic!("hash required");
    };
    assert!(links.is_object());
    assert_eq!(links.tag, crate::hash::Tag::Match);
    let next = instance(&links.buffer.data[0].1);
    assert!(next.same(instance(&links.buffer.data[1].1)));
    next.clone()
}

#[test]
fn snapshots_copy_same_call_cycles_and_keep_their_memo_temporary() {
    let mut ctx = CallContext::new(CallOptions::default());
    let original = graph(&mut ctx, 40);
    let copied = ctx.snapshot(&original).unwrap();
    let another = ctx.snapshot(&original).unwrap();
    assert!(!instance(&copied).same(instance(&original)));
    assert!(!instance(&copied).same(instance(&another)));
    assert!(ctx.snapshot_objects.is_none());
    assert!(ctx.pending_objects.data.is_empty());
    assert!(!ctx.importing_objects);
    let mut cursor = instance(&copied).clone();
    for index in 0..40 {
        assert_eq!(
            field(&mut ctx, &cursor, "value").unwrap().unwrap().as_int(),
            Some(index)
        );
        cursor = next(&mut ctx, &cursor);
    }
    assert!(cursor.same(instance(&copied)));
    set(&mut ctx, instance(&original), "value", &Value::int(99)).unwrap();
    assert_eq!(
        field(&mut ctx, instance(&copied), "value")
            .unwrap()
            .unwrap()
            .as_int(),
        Some(0)
    );
    assert!(instance(&ctx.import(&original).unwrap()).same(instance(&original)));
    drop((original, copied, another, cursor));
    finish(&mut ctx).unwrap();
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn snapshots_preserve_shared_class_namespace_and_function_environments() {
    let mut ctx = CallContext::new(CallOptions::default());
    let environment = environment(&mut ctx).unwrap();
    let script = crate::Engine::new().compile("class Box; end; nil").unwrap();
    let unbound = Namespace::import(
        &mut ctx,
        &Namespace::declared(
            script.inner.code.program.namespaces[0].clone(),
            &script.inner.code,
        ),
    )
    .unwrap();
    let namespace = Namespace::with_environment(&mut ctx, &unbound, environment.clone()).unwrap();
    drop(unbound);
    let node = new(&mut ctx, &namespace).unwrap();
    let function =
        crate::exports::Function::new(&mut ctx, script.inner.code.clone(), environment.clone(), 0)
            .unwrap();
    set(
        &mut ctx,
        &environment,
        "node",
        &Value(Kind::Instance(node.clone())),
    )
    .unwrap();
    set(
        &mut ctx,
        &environment,
        "namespace",
        &Value(Kind::Namespace(namespace.clone())),
    )
    .unwrap();
    set(
        &mut ctx,
        &environment,
        "function",
        &Value(Kind::Function(function.clone())),
    )
    .unwrap();
    let input = ctx
        .array(&[
            Value(Kind::Instance(node)),
            Value(Kind::Namespace(namespace)),
            Value(Kind::Function(function)),
        ])
        .unwrap();
    let output = ctx.snapshot(&input).unwrap();
    let values = output.as_array().unwrap();
    let node = instance(&values[0]);
    let Kind::Namespace(namespace) = &values[1].0 else {
        panic!("namespace")
    };
    let Kind::Function(function) = &values[2].0 else {
        panic!("function")
    };
    let copied = namespace.environment.as_ref().unwrap();
    assert!(!copied.same(&environment));
    assert!(copied.same(&function.environment));
    assert!(copied.same(node.class().environment.as_ref().unwrap()));
    assert!(node.same(instance(&field(&mut ctx, copied, "node").unwrap().unwrap())));
    let Kind::Namespace(cycle) = field(&mut ctx, copied, "namespace").unwrap().unwrap().0 else {
        panic!("namespace")
    };
    assert!(cycle.same_binding(namespace));
    let Kind::Function(cycle_fn) = field(&mut ctx, copied, "function").unwrap().unwrap().0 else {
        panic!("function")
    };
    assert!(cycle_fn.same(function));
    drop((cycle, cycle_fn, input, output, environment));
    finish(&mut ctx).unwrap();
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn a_snapshot_does_not_reuse_or_replace_foreign_import_memo_entries() {
    let mut source = CallContext::new(CallOptions::default());
    let original = graph(&mut source, 4);
    let mut ctx = CallContext::new(CallOptions::default());
    let ordinary = ctx.import(&original).unwrap();
    set(&mut ctx, instance(&ordinary), "value", &Value::int(99)).unwrap();
    let copied = ctx.snapshot(&original).unwrap();
    assert_eq!(
        field(&mut ctx, instance(&copied), "value")
            .unwrap()
            .unwrap()
            .as_int(),
        Some(0)
    );
    assert!(instance(&ctx.import(&original).unwrap()).same(instance(&ordinary)));
    drop(original);
    finish(&mut source).unwrap();
    assert_eq!(source.stats().retained_memory_bytes, 0);
    drop((ordinary, copied));
    finish(&mut ctx).unwrap();
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn snapshot_traversal_and_drop_support_the_full_container_depth() {
    let mut ctx = CallContext::new(CallOptions::default());
    let original = graph(&mut ctx, 2);
    let mut input = original.clone();
    for _ in 0..MAX_VALUE_DEPTH {
        input = Value::array(vec![input]);
    }
    let output = ctx.snapshot(&input).unwrap();
    let mut leaf = &output;
    for _ in 0..MAX_VALUE_DEPTH {
        leaf = &leaf.as_array().unwrap()[0];
    }
    assert!(!instance(leaf).same(instance(&original)));
    let child = next(&mut ctx, instance(leaf));
    assert!(next(&mut ctx, &child).same(instance(leaf)));
    drop(child);
    drop((original, input, output));
    finish(&mut ctx).unwrap();
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn snapshot_limits_latch_and_release_partial_graphs_without_changing_sources() {
    let mut source = CallContext::new(CallOptions::default());
    let original = graph(&mut source, 8);
    let other = graph(&mut source, 12);
    let roots = [original.clone(), original.clone(), other];
    let mut measure = CallContext::new(CallOptions::default());
    let mut copied = roots.clone();
    measure.snapshot_values(&mut copied).unwrap();
    assert!(instance(&copied[0]).same(instance(&copied[1])));
    assert!(!instance(&copied[0]).same(instance(&copied[2])));
    let stats = measure.stats();
    drop(copied);
    cleanup(&mut measure);
    assert_eq!(measure.stats().retained_memory_bytes, 0);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let mut cases = vec![(
        CallOptions {
            cancellation: cancelled,
            ..CallOptions::default()
        },
        ErrorKind::Cancelled,
    )];
    for steps in (0..stats.steps)
        .step_by((stats.steps / 16).max(1) as usize)
        .chain([stats.steps - 1])
    {
        cases.push((
            CallOptions {
                limits: Limits {
                    steps: Some(steps),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
            ErrorKind::Steps,
        ));
    }
    for bytes in (0..stats.peak_memory_bytes)
        .step_by((stats.peak_memory_bytes / 16).max(1))
        .chain([stats.peak_memory_bytes - 1])
    {
        cases.push((
            CallOptions {
                limits: Limits {
                    memory_bytes: Some(bytes),
                    ..Limits::default()
                },
                ..CallOptions::default()
            },
            ErrorKind::Memory,
        ));
    }
    for (options, kind) in cases {
        let mut ctx = CallContext::new(options);
        let mut copies = roots.clone();
        assert_eq!(ctx.snapshot_values(&mut copies).unwrap_err().kind, kind);
        assert!(ctx.snapshot_objects.is_none());
        assert!(ctx.pending_objects.data.is_empty());
        assert!(!ctx.importing_objects);
        assert_eq!(ctx.snapshot_values(&mut copies).unwrap_err().kind, kind);
        drop(copies);
        cleanup(&mut ctx);
        assert_eq!(ctx.stats().retained_memory_bytes, 0, "{kind:?}");
    }
    let mut exact = CallContext::new(CallOptions {
        limits: Limits {
            steps: Some(stats.steps),
            memory_bytes: Some(stats.peak_memory_bytes),
            ..Limits::default()
        },
        ..CallOptions::default()
    });
    let mut copy = roots.clone();
    exact.snapshot_values(&mut copy).unwrap();
    assert_eq!(exact.stats().steps, stats.steps);
    drop(copy);
    cleanup(&mut exact);
    assert_eq!(exact.stats().retained_memory_bytes, 0);
    assert_eq!(
        field(&mut source, instance(&original), "value")
            .unwrap()
            .unwrap()
            .as_int(),
        Some(0)
    );
}

#[test]
fn field_reads_and_marking_skip_plain_siblings_but_keep_nested_instances_alive() {
    let mut ctx = CallContext::new(CallOptions::default());
    let root = environment(&mut ctx).unwrap();
    let plain = ctx.array(&vec![Value::int(1); 4096]).unwrap();
    set(&mut ctx, &root, "items", &plain).unwrap();
    let before = ctx.stats().steps;
    let read = get_slot(&mut ctx, &root, 0).unwrap();
    assert!(crate::address::same_storage(&plain, &read));
    assert_eq!(ctx.stats().steps - before, 1);
    let before = ctx.stats().steps;
    let Some(ArrayElement::Found(item)) = slot_element(&mut ctx, &root, 0, 42).unwrap() else {
        panic!("expected a plain element");
    };
    assert_eq!(item.as_int(), Some(1));
    assert_eq!(ctx.stats().steps - before, 1);

    let child = environment(&mut ctx).unwrap();
    set(&mut ctx, &child, "id", &Value::int(42)).unwrap();
    let links = Value::hash(vec![
        (b"plain".to_vec(), plain),
        (
            b"node".to_vec(),
            Value::array(vec![Value(Kind::Instance(child))]),
        ),
    ]);
    set(&mut ctx, &root, "links", &links).unwrap();
    drop(links);
    let before = ctx.stats().steps;
    collect(&mut ctx, &root.heap().unwrap(), false).unwrap();
    let links = field(&mut ctx, &root, "links").unwrap().unwrap();
    assert!(ctx.stats().steps - before < 100);
    let node = instance(&links.as_hash().unwrap()[1].1.as_array().unwrap()[0]);
    assert!(node.rooted());
    assert_eq!(
        field(&mut ctx, node, "id").unwrap().unwrap().as_int(),
        Some(42)
    );
    let snapshot = ctx.snapshot(&links).unwrap();
    let copy = instance(&snapshot.as_hash().unwrap()[1].1.as_array().unwrap()[0]);
    assert!(!node.same(copy));
    assert!(crate::address::same_storage(
        &links.as_hash().unwrap()[0].1,
        &snapshot.as_hash().unwrap()[0].1
    ));
}

#[test]
fn slot_element_roots_only_the_selected_subtree_until_release() {
    let mut ctx = CallContext::new(CallOptions::default());
    let holder = environment(&mut ctx).unwrap();
    let selected = environment(&mut ctx).unwrap();
    let sibling = environment(&mut ctx).unwrap();
    set(&mut ctx, &selected, "v", &Value::int(7)).unwrap();
    let first = selected.identity.clone();
    let second = sibling.identity.clone();
    let nested = ctx.array(&[Value(Kind::Instance(selected))]).unwrap();
    let array = ctx
        .array(&[nested, Value(Kind::Instance(sibling))])
        .unwrap();
    set(&mut ctx, &holder, "items", &array).unwrap();
    drop(array);
    let roots = || {
        (
            first.roots.load(Ordering::Relaxed),
            second.roots.load(Ordering::Relaxed),
        )
    };
    assert_eq!(roots(), (0, 0));

    let Some(ArrayElement::Found(row)) = slot_element(&mut ctx, &holder, 0, -2).unwrap() else {
        panic!("expected the first row");
    };
    assert_eq!(roots(), (1, 0));
    let whole = get_slot(&mut ctx, &holder, 0).unwrap();
    assert_eq!(roots(), (2, 1));
    drop(whole);
    assert_eq!(roots(), (1, 0));

    let snapshot = ctx.snapshot(&row).unwrap();
    let heap = holder.heap().unwrap();
    drop(holder);
    collect(&mut ctx, &heap, false).unwrap();
    let original = instance(&row.as_array().unwrap()[0]);
    let copy = instance(&snapshot.as_array().unwrap()[0]);
    assert!(Arc::ptr_eq(&original.identity, &first));
    assert!(!original.same(copy));
    set(&mut ctx, original, "v", &Value::int(9)).unwrap();
    assert_eq!(
        field(&mut ctx, copy, "v").unwrap().unwrap().as_int(),
        Some(7)
    );
    drop((row, snapshot));
    assert_eq!(roots(), (0, 0));
    drop((first, second, heap));
    finish(&mut ctx).unwrap();
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}
