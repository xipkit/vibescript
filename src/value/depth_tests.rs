use super::*;
use crate::{CallOptions, ErrorClass, budget::CHUNK, hash::Tag};
use std::time::Instant;

/// Native stack for the deep cases: far below what depth-proportional glue would need.
const STACK: usize = 256 << 10;
const DEEP: usize = 10_001;

fn on_small_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    crate::threads::on_stack(STACK, work).unwrap()
}

fn context() -> CallContext {
    CallContext::new(CallOptions::default())
}

fn array_chain(levels: usize) -> Value {
    let mut value = Value::int(0);
    for _ in 0..levels {
        value = Value::array(vec![value]);
    }
    value
}

fn hash_chain(levels: usize) -> Value {
    let mut value = Value::int(0);
    for _ in 0..levels {
        value = Value::hash(vec![(b"k".to_vec(), value)]);
    }
    value
}

/// Alternates array and hash levels; the outermost level is an array when `levels` is odd.
fn mixed_chain(levels: usize) -> Value {
    let mut value = Value::int(0);
    for level in 0..levels {
        value = if level % 2 == 0 {
            Value::array(vec![value])
        } else {
            Value::hash(vec![(b"k".to_vec(), value)])
        };
    }
    value
}

fn array_ptr(value: &Value) -> *const Value {
    value.as_array().unwrap().as_ptr()
}

#[test]
fn deep_host_values_drop_on_a_small_stack() {
    on_small_stack(|| {
        assert_eq!(array_chain(DEEP).depth(), DEEP);
        assert_eq!(hash_chain(DEEP).depth(), DEEP);
        drop(mixed_chain(DEEP));
        // A partially consumed scratch vector holding deep siblings.
        let mut pending = vec![array_chain(DEEP), hash_chain(DEEP), mixed_chain(DEEP)];
        pending.pop();
        drop(pending);
        // A deep pair dropped through the hash entry path.
        let mut entries = vec![(Value::bytes("k"), mixed_chain(DEEP))];
        entries.push((Value::bytes("j"), array_chain(DEEP)));
        drop(entries);
    });
}

#[test]
fn shared_branches_are_unlinked_once_by_their_last_owner() {
    on_small_stack(|| {
        let shared = array_chain(DEEP);
        let mut upper = shared.clone();
        for _ in 0..DEEP {
            upper = Value::hash(vec![(b"k".to_vec(), upper)]);
        }
        let other = Value::array(vec![shared.clone(), shared]);
        drop(upper);
        let inner = &other.as_array().unwrap()[0];
        assert_eq!(inner.depth(), DEEP);
        assert_eq!(inner.as_array().unwrap().len(), 1);
        drop(other);

        // A directed acyclic graph with 2^40 paths but only 41 nodes.
        let mut ladder = Value::int(0);
        for _ in 0..40 {
            ladder = Value::array(vec![ladder.clone(), ladder]);
        }
        assert_eq!(ladder.depth(), 40);
        drop(ladder);
    });
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn concurrent_last_owners_release_deep_subtrees() {
    for _ in 0..8 {
        let value = mixed_chain(DEEP);
        let mut owners: [Vec<Value>; 4] = std::array::from_fn(|_| Vec::new());
        let mut node = &value;
        for depth in 0..DEEP {
            owners[depth % 4].push(node.clone());
            node = match &node.0 {
                Kind::Array(array) => &array.as_slice()[0],
                Kind::Hash(hash) => &hash.buffer.data[0].1,
                _ => panic!("unexpected test fixture"),
            };
        }
        drop(value);
        let barrier = std::sync::Barrier::new(4);
        crate::threads::parallel(owners.into_iter().map(|values| {
            || {
                on_small_stack(|| {
                    barrier.wait();
                    drop(values);
                });
            }
        }));
    }
}

/// Destroying a deep container beside a weak observer takes the walk's
/// replacement branch in `destroy::unique`, which otherwise only a race with
/// another owner's drop reaches; see `concurrent_last_owners_release_deep_subtrees`.
#[test]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "a test observer that reaches the replacement branch on purpose; the crate itself makes no weak reference to a container"
)]
fn host_container_cleanup_tolerates_internal_weak_observers() {
    on_small_stack(|| {
        let child = array_chain(DEEP);
        let Kind::Array(array) = &child.0 else {
            panic!("unexpected test fixture")
        };
        let weak = Arc::downgrade(array);
        drop(Value::array(vec![child]));
        assert!(weak.upgrade().is_none());

        let child = hash_chain(DEEP);
        let Kind::Hash(hash) = &child.0 else {
            panic!("unexpected test fixture")
        };
        let weak = Arc::downgrade(hash);
        drop(Value::hash(vec![(b"k".to_vec(), child)]));
        assert!(weak.upgrade().is_none());
    });
}

#[test]
fn charged_values_release_storage_when_dropped_elsewhere_or_after_exhaustion() {
    let mut ctx = context();
    let charged = ctx.import(&mixed_chain(MAX_VALUE_DEPTH)).unwrap();
    assert_eq!(charged.depth(), MAX_VALUE_DEPTH);
    assert!(ctx.stats().retained_memory_bytes > 0);
    on_small_stack(move || drop(charged));
    assert_eq!(ctx.stats().retained_memory_bytes, 0);

    let charged = ctx.import(&hash_chain(MAX_VALUE_DEPTH)).unwrap();
    assert_eq!(ctx.charge(u64::MAX).unwrap_err().kind, ErrorKind::Steps);
    drop(charged);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    assert_eq!(ctx.checkpoint().unwrap_err().kind, ErrorKind::Steps);
}

#[test]
fn partially_built_buffers_release_deep_elements() {
    let mut ctx = context();
    let mut buffer = Buffer::with_capacity(&mut ctx, 4).unwrap();
    for _ in 0..3 {
        let element = ctx.import(&hash_chain(MAX_VALUE_DEPTH - 1)).unwrap();
        buffer.data.push(element);
    }
    assert!(ctx.stats().retained_memory_bytes > 0);
    drop(buffer);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn display_and_debug_render_deep_values_without_recursion() {
    on_small_stack(|| {
        let text = array_chain(DEEP).to_string();
        assert_eq!(text, format!("{}0{}", "[".repeat(DEEP), "]".repeat(DEEP)));
        let text = hash_chain(DEEP).to_string();
        assert_eq!(
            text,
            format!("{}0{}", "{k: ".repeat(DEEP), "}".repeat(DEEP))
        );
        let debug = format!("{:?}", array_chain(DEEP));
        assert_eq!(
            debug,
            format!(
                "{}Value(Int(0)){}",
                "Value(Array([".repeat(DEEP),
                "]))".repeat(DEEP)
            )
        );
        let debug = format!("{:?}", mixed_chain(DEEP));
        assert!(debug.starts_with("Value(Array([Value(Hash({Value(Bytes("));
        assert_eq!(debug.matches("Value(Int(0))").count(), 1);
        assert_eq!(debug.matches("Value(Array([").count(), DEEP.div_ceil(2));
        assert_eq!(debug.matches("Value(Hash({").count(), DEEP / 2);
        assert!(debug.ends_with("]))"));
    });
}

#[test]
fn rendering_keeps_existing_display_shapes_and_leaf_debug_forms() {
    let value = Value::array(vec![
        Value::int(1),
        Value::hash(vec![
            (b"a".to_vec(), Value::bytes("x")),
            (b"b".to_vec(), Value::array(vec![])),
        ]),
        Value::nil(),
        Value::object(vec![]),
    ]);
    assert_eq!(value.to_string(), "[1, {a: x, b: []}, nil, <object>]");
    assert_eq!(Value::hash(vec![]).to_string(), "{}");
    assert_eq!(format!("{:?}", Value::int(1)), "Value(Int(1))");
    assert_eq!(format!("{:?}", Value::nil()), "Value(Nil)");
    assert_eq!(
        format!(
            "{:?}",
            Value::array(vec![Value::nil(), Value::boolean(true)])
        ),
        "Value(Array([Value(Nil), Value(Bool(true))]))"
    );
    assert_eq!(format!("{:?}", Value::object(vec![])), "Value(Object({}))");

    let mut ctx = context();
    let key = ctx.bytes(b"to_s").unwrap();
    let mut hash = Hash::empty();
    hash.insert(&mut ctx, key, Value::bytes("shown")).unwrap();
    hash.tag = Tag::Match;
    let protected = Value::from_hash(&mut ctx, hash).unwrap();
    assert_eq!(protected.to_string(), "shown");
    assert!(format!("{protected:?}").starts_with("Value(Hash(Match, {"));
    assert_eq!(Value::array(vec![protected.clone()]).to_string(), "[shown]");

    let mut other = context();
    let imported = other.import(&protected).unwrap();
    let Kind::Hash(hash) = &imported.0 else {
        panic!("unexpected test fixture")
    };
    assert_eq!(hash.tag, Tag::Match);
    assert_eq!(imported.to_string(), "shown");
    let object = other
        .import(&Value::object(vec![(b"a".to_vec(), Value::int(1))]))
        .unwrap();
    assert_eq!(object.type_name(), "object");
    assert_eq!(object.to_string(), "<object>");
}

#[test]
fn imports_enforce_exact_work_and_memory_boundaries() {
    let host = mixed_chain(MAX_VALUE_DEPTH);
    let mut ctx = context();
    let imported = ctx.import(&host).unwrap();
    assert_eq!(imported.depth(), MAX_VALUE_DEPTH);
    assert_eq!(imported.to_string(), host.to_string());
    let stats = ctx.stats();
    assert!(stats.retained_memory_bytes > 0);
    // Traversal frames were charged while the copy was built and released afterwards.
    assert!(stats.peak_memory_bytes > stats.retained_memory_bytes);
    drop(imported);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);

    for (steps, memory) in [(true, false), (false, true)] {
        for exact in [true, false] {
            let mut ctx = context();
            if steps {
                ctx.options.limits.steps = Some(stats.steps - usize::from(!exact) as u64);
            }
            if memory {
                ctx.options.limits.memory_bytes =
                    Some(stats.peak_memory_bytes - usize::from(!exact));
            }
            let result = ctx.import(&host);
            if exact {
                let imported = result.unwrap();
                assert_eq!(ctx.stats().steps, stats.steps);
                assert_eq!(ctx.stats().peak_memory_bytes, stats.peak_memory_bytes);
                drop(imported);
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error.kind,
                    if steps {
                        ErrorKind::Steps
                    } else {
                        ErrorKind::Memory
                    }
                );
                assert_eq!(ctx.checkpoint().unwrap_err(), error);
            }
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }
}

#[test]
fn interrupted_imports_release_partial_frames_and_deep_siblings() {
    let host = Value::array((0..3).map(|_| mixed_chain(MAX_VALUE_DEPTH - 1)).collect());
    let mut ctx = context();
    let imported = ctx.import(&host).unwrap();
    let stats = ctx.stats();
    drop(imported);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    for limit in [stats.steps / 3, stats.steps / 2, stats.steps - 1] {
        let mut ctx = context();
        ctx.options.limits.steps = Some(limit);
        assert_eq!(ctx.import(&host).unwrap_err().kind, ErrorKind::Steps);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert!(ctx.stats().steps > limit);
    }
    let mut ctx = context();
    ctx.options.limits.memory_bytes = Some(stats.peak_memory_bytes / 2);
    assert_eq!(ctx.import(&host).unwrap_err().kind, ErrorKind::Memory);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn imports_copy_shared_arrays_and_hashes_once_per_walk() {
    let mut host = Value::int(7);
    for _ in 0..32 {
        let array = Value::array(vec![host.clone(), host]);
        host = Value::hash(vec![(b"a".to_vec(), array.clone()), (b"b".to_vec(), array)]);
    }
    let mut ctx = context();
    let imported = ctx.import(&host).unwrap();
    let snapshot = ctx.snapshot(&imported).unwrap();
    assert_ne!(
        host.as_hash().unwrap().as_ptr(),
        imported.as_hash().unwrap().as_ptr()
    );
    assert_eq!(
        imported.as_hash().unwrap().as_ptr(),
        snapshot.as_hash().unwrap().as_ptr()
    );
    for mut value in [&imported, &snapshot] {
        for _ in 0..32 {
            let entries = value.as_hash().unwrap();
            assert_eq!(array_ptr(&entries[0].1), array_ptr(&entries[1].1));
            let children = entries[0].1.as_array().unwrap();
            if let Some(hash) = children[0].as_hash() {
                assert_eq!(hash.as_ptr(), children[1].as_hash().unwrap().as_ptr());
            }
            value = &children[0];
        }
        assert_eq!(value.as_int(), Some(7));
    }
    drop((imported, snapshot));
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn immutable_same_budget_containers_are_shared_even_when_rooted() {
    let mut ctx = context();
    let owned = ctx.import(&mixed_chain(5)).unwrap();
    let stats = ctx.stats();
    let alias = ctx.import(&owned).unwrap();
    assert_eq!(array_ptr(&owned), array_ptr(&alias));
    assert_eq!(
        ctx.stats().retained_memory_bytes,
        stats.retained_memory_bytes
    );
    assert_eq!(ctx.stats().steps, stats.steps + 1);

    let Kind::Array(heap) = &owned.0 else {
        panic!("expected an array");
    };
    let wrapper = Value::array(vec![Value::int(-7), owned.clone(), Value::int(7)]);
    let owners = Arc::strong_count(heap);
    let imported = ctx.import(&wrapper).unwrap();
    let [before, inner, after] = imported.as_array().unwrap() else {
        panic!("expected three elements");
    };
    assert_eq!(before.as_int(), Some(-7));
    assert_eq!(array_ptr(inner), array_ptr(&owned));
    assert_eq!(Arc::strong_count(heap), owners + 1);
    assert_eq!(after.as_int(), Some(7));
    drop(imported);
    assert_eq!(Arc::strong_count(heap), owners);

    let retained = ctx.stats().retained_memory_bytes;
    let shared = ctx.import_rooted(&owned).unwrap();
    assert_eq!(array_ptr(&shared), array_ptr(&owned));
    assert_eq!(ctx.stats().retained_memory_bytes, retained);
    let mut other = context();
    let copied = other.import_rooted(&owned).unwrap();
    assert_ne!(array_ptr(&copied), array_ptr(&owned));
    assert_eq!(copied.to_string(), owned.to_string());
    assert!(other.stats().retained_memory_bytes > 0);
    drop((alias, copied, shared, owned, wrapper));
    assert_eq!(other.stats().retained_memory_bytes, 0);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn imports_keep_independent_per_call_accounting() {
    let host = hash_chain(16);
    let mut first = context();
    let mut second = context();
    let a = first.import(&host).unwrap();
    let b = second.import(&a).unwrap();
    assert_ne!(a.as_hash().unwrap().as_ptr(), b.as_hash().unwrap().as_ptr());
    let first_retained = first.stats().retained_memory_bytes;
    let second_retained = second.stats().retained_memory_bytes;
    assert!(first_retained > 0 && second_retained > 0);
    drop(a);
    assert_eq!(first.stats().retained_memory_bytes, 0);
    assert_eq!(second.stats().retained_memory_bytes, second_retained);
    assert_eq!(b.to_string(), host.to_string());
    drop(b);
    assert_eq!(second.stats().retained_memory_bytes, 0);
}

#[test]
fn imports_reject_values_above_the_container_limit_before_copying() {
    on_small_stack(|| {
        for levels in [MAX_VALUE_DEPTH + 1, DEEP] {
            let mut ctx = context();
            let error = ctx.import(&array_chain(levels)).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Recursion);
            assert_eq!(error.class(), Some(ErrorClass::Limit));
            assert_eq!(ctx.stats().steps, 1);
            assert_eq!(ctx.stats().peak_memory_bytes, 0);
            // Limit guards do not latch: the call may continue with other work.
            ctx.charge(1).unwrap();
            assert_eq!(
                ctx.import(&hash_chain(levels)).unwrap_err().kind,
                ErrorKind::Recursion
            );
        }
    });
}

#[test]
fn imports_observe_cancellation_deadlines_and_latched_exhaustion() {
    let mut ctx = context();
    ctx.cancellation().cancel();
    assert_eq!(
        ctx.import(&mixed_chain(4)).unwrap_err().kind,
        ErrorKind::Cancelled
    );
    let mut ctx = context();
    ctx.options.deadline = Some(Instant::now());
    assert_eq!(
        ctx.import(&mixed_chain(4)).unwrap_err().kind,
        ErrorKind::Deadline
    );
    let mut ctx = context();
    let error = ctx.charge(u64::MAX).unwrap_err();
    assert_eq!(ctx.import(&Value::int(1)).unwrap_err(), error);
    assert_eq!(ctx.import(&mixed_chain(4)).unwrap_err(), error);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
}

#[test]
fn scalar_runs_import_at_one_step_per_element_under_every_quota() {
    let first_owned = CHUNK + 1;
    let mut items = vec![Value::int(-1); first_owned];
    for i in 0..900 {
        items.push(match i % 97 {
            0 => Value::bytes(format!("heap-backed bytes {i}")),
            1 => Value::array(vec![Value::int(i), Value::nil()]),
            2 => Value::float(i as f64 / 2.0),
            3 => Value::nil(),
            4 => Value::boolean(i % 2 == 0),
            5 => Value::duration(i),
            6 => Value::money(i, "USD").unwrap(),
            7 => Value::time(i, 123).unwrap(),
            _ => Value::int(i),
        });
    }
    let host = Value::array(items);
    let mut ctx = context();
    let imported = ctx.import(&host).unwrap();
    let stats = ctx.stats();
    assert!(crate::ops::equal(&mut ctx, &imported, &host, 0).unwrap());
    let (Kind::Bytes(host_bytes), Kind::Bytes(imported_bytes)) = (
        &host.as_array().unwrap()[first_owned].0,
        &imported.as_array().unwrap()[first_owned].0,
    ) else {
        panic!("expected heap-backed bytes between scalar runs");
    };
    assert!(host_bytes.charge().is_none());
    assert!(ctx.owns(imported_bytes.charge()));
    drop(imported);
    let boundaries = [CHUNK as u64, CHUNK as u64 + 1, stats.steps - 1, stats.steps];
    for limit in (0..=stats.steps).step_by(97).chain(boundaries) {
        let mut ctx = context();
        ctx.options.limits.steps = Some(limit);
        match ctx.import(&host) {
            Ok(imported) => {
                assert_eq!(limit, stats.steps);
                assert_eq!(ctx.stats().steps, stats.steps);
                assert_eq!(ctx.stats().peak_memory_bytes, stats.peak_memory_bytes);
                drop(imported);
            }
            // Charging a run at once fails where charging each element would.
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::Steps);
                assert_eq!(ctx.stats().steps, limit + 1, "{limit}");
            }
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}

/// Builds a value of exactly `depth` levels: a scalar has depth zero, and
/// each wrap adds one.
fn deep(depth: usize) -> Value {
    let mut value = Value::int(0);
    for _ in 0..depth {
        value = Value::array(vec![value]);
    }
    value
}

#[cfg(test)]
mod at_max_tests {
    use super::*;

    /// A small deterministic generator, so failures reproduce.
    struct Steps(u64);
    impl Steps {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            self.0 >> 11
        }
    }

    fn true_depth(values: &[usize]) -> usize {
        values.iter().copied().max().map_or(1, |d| d + 1)
    }

    fn true_at_max(values: &[usize], depth: usize) -> usize {
        values
            .iter()
            .filter(|&&d| d + 1 == depth && depth > 1)
            .count()
    }

    #[test]
    fn array_overwrites_keep_the_recorded_depth_exact() {
        let mut rng = Steps(1);
        for trial in 0..200 {
            let mut ctx = context();
            let mut slots: Vec<usize> = Vec::new();
            let mut value = Value::from_array(&mut ctx, Buffer::empty()).unwrap();
            for _ in 0..60 {
                let op = rng.next() % 3;
                if op == 0 || slots.is_empty() {
                    let depth = (rng.next() % 7) as usize;
                    value = value.push(&mut ctx, &[deep(depth)]).unwrap();
                    slots.push(depth);
                } else {
                    let index = crate::numeric::hash_word(rng.next()) % slots.len();
                    let depth = (rng.next() % 7) as usize;
                    let previous = if let (2, Kind::Array(heap)) = (op, &mut value.0) {
                        let child = Arc::get_mut(heap).unwrap().at_mut(index).unwrap();
                        Some(std::mem::take(child).depth())
                    } else {
                        None
                    };
                    value
                        .set_array_index(&mut ctx, index, deep(depth), previous)
                        .unwrap();
                    slots[index] = depth;
                }
                let Kind::Array(heap) = &value.0 else {
                    panic!("unexpected test fixture")
                };
                let expected = true_depth(&slots);
                assert_eq!(usize::from(heap.depth), expected, "trial {trial} depth");
                let expected_at = true_at_max(&slots, expected);
                assert_eq!(heap.at_max as usize, expected_at, "trial {trial} at_max");
            }
        }
    }

    #[test]
    fn hash_overwrites_keep_the_recorded_depth_exact() {
        let mut rng = Steps(7);
        for trial in 0..200 {
            let mut ctx = context();
            let mut slots: Vec<(Value, usize)> = Vec::new();
            let mut value = Value::from_hash(&mut ctx, Hash::empty()).unwrap();
            for _ in 0..60 {
                let op = rng.next() % 3;
                let slot = crate::numeric::hash_word(rng.next()) % 8;
                let depth = (rng.next() % 7) as usize;
                if op == 0 || slots.len() < 2 {
                    let key = Value::bytes(format!("k{slot}"));
                    if let Some(old) = slots.iter().position(|(k, _)| {
                        k.require_bytes().unwrap() == key.require_bytes().unwrap()
                    }) {
                        value
                            .set_hash_index(&mut ctx, key.clone(), deep(depth), None)
                            .unwrap();
                        slots[old].1 = depth;
                    } else {
                        value
                            .set_hash_index(&mut ctx, key.clone(), deep(depth), None)
                            .unwrap();
                        slots.push((key, depth));
                    }
                } else {
                    let pick = crate::numeric::hash_word(rng.next()) % slots.len();
                    let (key, _) = &slots[pick];
                    let previous = if let (2, Kind::Hash(hash)) = (op, &mut value.0) {
                        let child = Arc::get_mut(hash).unwrap().buffer.at_mut(pick).unwrap();
                        Some(std::mem::take(&mut child.1).depth())
                    } else {
                        None
                    };
                    value
                        .set_hash_index(&mut ctx, key.clone(), deep(depth), previous)
                        .unwrap();
                    slots[pick].1 = depth;
                }
                let Kind::Hash(hash) = &value.0 else {
                    panic!("unexpected test fixture")
                };
                let depths: Vec<usize> = slots.iter().map(|(_, d)| *d).collect();
                let expected = true_depth(&depths);
                assert_eq!(usize::from(hash.depth), expected, "trial {trial} depth");
                let expected_at = true_at_max(&depths, expected);
                assert_eq!(hash.at_max as usize, expected_at, "trial {trial} at_max");
            }
        }
    }

    #[test]
    fn array_keep_range_keeps_depth_and_at_max_exact() {
        let mut rng = Steps(19);
        for trial in 0..200 {
            let mut ctx = context();
            let mut slots: Vec<usize> = Vec::new();
            let mut value = Value::from_array(&mut ctx, Buffer::empty()).unwrap();
            for _ in 0..80 {
                let op = rng.next() % 5;
                if op < 2 || slots.is_empty() {
                    let depth = (rng.next() % 7) as usize;
                    value = value.push(&mut ctx, &[deep(depth)]).unwrap();
                    slots.push(depth);
                } else if op == 2 {
                    // Single or multi-element pop (start == 0).
                    let remove = 1 + (crate::numeric::hash_word(rng.next()) % slots.len().min(4));
                    let end = slots.len() - remove;
                    value.keep_array_range(&mut ctx, 0, end).unwrap();
                    slots.truncate(end);
                } else if op == 3 {
                    // Single or multi-element shift (end == len).
                    let remove = 1 + (crate::numeric::hash_word(rng.next()) % slots.len().min(4));
                    let len = slots.len();
                    value.keep_array_range(&mut ctx, remove, len).unwrap();
                    slots.drain(0..remove);
                } else {
                    // Arbitrary sub-range (exercises both start <= length and start > length).
                    let len = slots.len();
                    let a = crate::numeric::hash_word(rng.next()) % (len + 1);
                    let b = crate::numeric::hash_word(rng.next()) % (len + 1);
                    let (start, end) = if a <= b { (a, b) } else { (b, a) };
                    value.keep_array_range(&mut ctx, start, end).unwrap();
                    slots = slots[start..end].to_vec();
                }
                let Kind::Array(heap) = &value.0 else {
                    panic!("unexpected test fixture")
                };
                let expected = true_depth(&slots);
                assert_eq!(usize::from(heap.depth), expected, "trial {trial} depth");
                let expected_at = true_at_max(&slots, expected);
                assert_eq!(heap.at_max as usize, expected_at, "trial {trial} at_max");
            }
        }

        // Popping nested elements while at_max > 1 stays O(1) per pop without rescanning,
        // and popping the last deepest element rescans to the new maximum.
        let mut ctx = context();
        let mut elements: Vec<Value> = (0..200).map(|_| deep(1)).collect();
        elements[0] = Value::int(0);
        elements[1] = deep(2);
        elements[199] = deep(3);
        let mut value = ctx.array(&elements).unwrap();
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (4, 1));

        // Pop the unique depth-3 tail: must rescan and find depth-2 at index 1.
        value.keep_array_range(&mut ctx, 0, 199).unwrap();
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (3, 1));

        // Shift off elements[0..2] (scalar + unique depth-2): must rescan to 197 depth-1 items.
        value.keep_array_range(&mut ctx, 2, 199).unwrap();
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (2, 197));

        // Pop 100 depth-1 items one by one: no rescan should occur (1 step per pop).
        let before = ctx.stats().steps;
        for _ in 0..100 {
            let len = value.as_array().unwrap().len();
            value.keep_array_range(&mut ctx, 0, len - 1).unwrap();
        }
        assert_eq!(ctx.stats().steps - before, 100);
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (2, 97));
        drop(value);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn array_fill_and_insert_keep_depth_and_at_max_exact() {
        let mut rng = Steps(42);
        for trial in 0..200 {
            let mut ctx = context();
            let mut slots: Vec<usize> = Vec::new();
            let mut value = Value::from_array(&mut ctx, Buffer::empty()).unwrap();
            for _ in 0..80 {
                // Occasionally hold a clone to exercise both unique and shared paths.
                let snapshot = rng
                    .next()
                    .is_multiple_of(7)
                    .then(|| (value.clone(), slots.clone()));
                let op = rng.next() % 7;
                if op == 0 || slots.is_empty() {
                    let depth = (rng.next() % 7) as usize;
                    value = value.push(&mut ctx, &[deep(depth)]).unwrap();
                    slots.push(depth);
                } else if op == 1 {
                    let remove = 1 + (crate::numeric::hash_word(rng.next()) % slots.len().min(4));
                    let len = slots.len();
                    value.keep_array_range(&mut ctx, remove, len).unwrap();
                    slots.drain(0..remove);
                } else if op == 2 {
                    let remove = 1 + (crate::numeric::hash_word(rng.next()) % slots.len().min(4));
                    let end = slots.len() - remove;
                    value.keep_array_range(&mut ctx, 0, end).unwrap();
                    slots.truncate(end);
                } else if op == 3 || op == 4 {
                    // Partial or full fill.
                    let len = slots.len();
                    let (start, end) = if op == 4 {
                        (0, len)
                    } else {
                        let a = crate::numeric::hash_word(rng.next()) % (len + 1);
                        let b = crate::numeric::hash_word(rng.next()) % (len + 1);
                        if a <= b { (a, b) } else { (b, a) }
                    };
                    let depth = (rng.next() % 7) as usize;
                    value
                        .fill_array(&mut ctx, start, end, &deep(depth))
                        .unwrap();
                    for slot in &mut slots[start..end] {
                        *slot = depth;
                    }
                } else {
                    // Insert 1..=3 elements at front, middle, or end.
                    let len = slots.len();
                    let at = match rng.next() % 3 {
                        0 => 0,
                        1 => len,
                        _ => crate::numeric::hash_word(rng.next()) % (len + 1),
                    };
                    let count = 1 + (rng.next() % 3) as usize;
                    let mut depths = Vec::with_capacity(count);
                    let mut inserted = Vec::with_capacity(count);
                    for _ in 0..count {
                        let depth = (rng.next() % 7) as usize;
                        depths.push(depth);
                        inserted.push(deep(depth));
                    }
                    value.insert_array(&mut ctx, at, &inserted).unwrap();
                    slots.splice(at..at, depths);
                }

                if let Some((saved, saved_slots)) = snapshot {
                    let actual_saved: Vec<usize> =
                        saved.as_array().unwrap().iter().map(Value::depth).collect();
                    assert_eq!(actual_saved, saved_slots, "trial {trial} alias corrupted");
                }

                let Kind::Array(heap) = &value.0 else {
                    panic!("unexpected test fixture")
                };
                assert!(heap.head <= heap.buffer.data.len());
                let actual: Vec<usize> =
                    value.as_array().unwrap().iter().map(Value::depth).collect();
                assert_eq!(actual, slots, "trial {trial} elements");
                let expected = true_depth(&slots);
                assert_eq!(usize::from(heap.depth), expected, "trial {trial} depth");
                let expected_at = true_at_max(&slots, expected);
                assert_eq!(heap.at_max as usize, expected_at, "trial {trial} at_max");
            }
            drop(value);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }

        // Filling over one of multiple deepest elements avoids rescanning; filling
        // over the last deepest element rescans; full fill skips rescanning.
        let mut ctx = context();
        let mut elements: Vec<Value> = (0..128).map(|_| deep(1)).collect();
        elements[10] = deep(3);
        elements[20] = deep(3);
        elements[30] = deep(2);
        let mut value = ctx.array(&elements).unwrap();
        let before = ctx.stats().steps;
        value.fill_array(&mut ctx, 10, 11, &Value::int(0)).unwrap();
        assert_eq!(ctx.stats().steps - before, 1);
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (4, 1));

        // Overwriting the second (last) depth-3 element triggers a rescan to depth-2.
        value.fill_array(&mut ctx, 20, 21, &Value::int(0)).unwrap();
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (3, 1));

        // Full fill with a scalar drops depth to (1, 0) without a rescan pass.
        let before = ctx.stats().steps;
        value.fill_array(&mut ctx, 0, 128, &Value::int(7)).unwrap();
        assert_eq!(ctx.stats().steps - before, 128);
        let Kind::Array(heap) = &value.0 else {
            panic!("expected array")
        };
        assert_eq!((heap.depth, heap.at_max), (1, 0));

        // Nesting limit is enforced before mutating in both fill_array and insert_array.
        let too_deep = array_chain(MAX_VALUE_DEPTH);
        let err = value
            .clone()
            .fill_array(&mut ctx, 0, 1, &too_deep)
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Recursion);
        let err = value
            .clone()
            .insert_array(&mut ctx, 0, &[too_deep])
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Recursion);
        drop(value);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
