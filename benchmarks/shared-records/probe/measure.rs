use super::*;
use std::{hint::black_box, time::Instant};

fn trial<T>(iterations: usize, build: &impl Fn(&mut CallContext) -> Result<T>) -> u128 {
    let start = Instant::now();
    for _ in 0..iterations {
        let mut ctx = context();
        drop(black_box(build(&mut ctx).unwrap()));
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
    start.elapsed().as_nanos() / iterations as u128
}

fn compare<T, U>(
    name: &str,
    iterations: usize,
    before: impl Fn(&mut CallContext) -> Result<T>,
    after: impl Fn(&mut CallContext) -> Result<U>,
) {
    let mut a = context();
    let mut b = context();
    let old = before(&mut a).unwrap();
    let new = after(&mut b).unwrap();
    let left = a.stats();
    let right = b.stats();
    assert_eq!(left.steps, right.steps, "{name}");
    drop((old, new));
    assert_eq!(a.stats().retained_memory_bytes, 0);
    assert_eq!(b.stats().retained_memory_bytes, 0);
    println!(
        "bytes,{name},{},{},{},{},{},{}",
        left.retained_memory_bytes,
        right.retained_memory_bytes,
        left.peak_memory_bytes,
        right.peak_memory_bytes,
        left.steps,
        right.steps
    );
    for round in 0..=10 {
        let (a, b) = if round % 2 == 0 {
            (trial(iterations, &before), trial(iterations, &after))
        } else {
            let b = trial(iterations, &after);
            (trial(iterations, &before), b)
        };
        if round > 0 {
            println!("ns,{name},{round},{a},{b}");
        }
    }
}

fn literal<const N: usize, const SHARE: bool>(
    ctx: &mut CallContext,
    keys: &[Value; N],
    pack: fn(Arc<Row<N>>) -> Slot,
) -> Result<Slot> {
    let mut array = Buffer::empty();
    let names = SHARE.then(|| fields(ctx, keys)).transpose()?;
    for i in 0..10_000 {
        ctx.charge_each(N as u64)?;
        let values = std::array::from_fn(|j| {
            Slot::Scalar(match (N, j) {
                (_, 0) => Value::int(i),
                (4, 2) => Value::float(3.5),
                (4, 3) => Value::boolean(true),
                _ => Value::int(crate::numeric::to_i64(j + 1)),
            })
        });
        let row = match &names {
            Some(names) => pack(Row::new(ctx, names.clone(), values)?),
            None => {
                let mut pairs = Buffer::with_capacity(ctx, N)?;
                pairs.data.extend(keys.iter().cloned().zip(values));
                ordinary(ctx, pairs)?
            }
        };
        array.push(ctx, row)?;
    }
    let meta = Metadata::of(array.data.iter());
    Ok(Slot::Array(Container::new(ctx, array, meta)?))
}

fn literals<const N: usize>(names: [&str; N], pack: fn(Arc<Row<N>>) -> Slot) {
    let keys = names.map(Value::bytes);
    compare(
        &format!("literal-{N}"),
        5,
        |ctx| literal::<N, false>(ctx, &keys, pack),
        |ctx| literal::<N, true>(ctx, &keys, pack),
    );
}

fn check(ctx: &mut CallContext, slot: &Slot, expected: &Value) -> Result<()> {
    match slot {
        Slot::Scalar(v) => {
            assert_eq!(v.type_name(), expected.type_name());
            assert!(crate::ops::equal(ctx, v, expected, 0)?);
        }
        Slot::Array(a) => {
            let values = expected.as_array().unwrap();
            assert_eq!(a.entries.data.len(), values.len());
            for (item, value) in a.entries.data.iter().zip(values) {
                check(ctx, item, value)?;
            }
        }
        _ => {
            let entries = expected.as_hash().unwrap();
            if let Slot::Pairs(p) = slot {
                assert_eq!(p.entries.data.len(), entries.len());
                for ((key, item), (k, v)) in p.entries.data.iter().zip(entries) {
                    assert_eq!(key.as_bytes(), k.as_bytes());
                    check(ctx, item, v)?;
                }
            } else {
                let (names, values) = slot.split().unwrap();
                assert_eq!(names.data.len(), entries.len());
                for ((key, item), (k, v)) in names.data.iter().zip(values).zip(entries) {
                    assert_eq!(key.as_bytes(), k.as_bytes());
                    check(ctx, item, v)?;
                }
            }
        }
    }
    Ok(())
}

fn verify(raw: &[u8]) -> Result<()> {
    let mut stock = context();
    let reference = crate::json::parse(&mut stock, raw)?;
    let mut a = context();
    let mut b = context();
    let before = parse::<false>(&mut a, raw)?;
    let after = parse::<true>(&mut b, raw)?;
    assert_eq!(
        a.stats().retained_memory_bytes,
        stock.stats().retained_memory_bytes
    );
    assert_eq!(a.stats().steps, stock.stats().steps);
    assert_eq!(b.stats().steps, stock.stats().steps);
    check(&mut context(), &before, &reference)?;
    check(&mut context(), &after, &reference)?;
    drop((reference, before, after));
    for ctx in [stock, a, b] {
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
    Ok(())
}

#[test]
fn measure() -> Result<()> {
    literals(["id"], Slot::One);
    literals(["id", "qty"], Slot::Two);
    literals(["id", "qty", "price", "ok"], Slot::Four);
    literals(["a", "b", "c", "d", "e", "f", "g", "h"], Slot::Eight);
    compare(
        "literal-add-key",
        4,
        mutation::append::<false>,
        mutation::append::<true>,
    );
    for name in [
        "retain-json",
        "json_api_parse_1k",
        "json_api_parse_16k",
        "json_api_parse_256k",
        "json_api_parse_1m",
        "feed",
        "unique",
    ] {
        let input = std::fs::read(format!("{name}.json")).unwrap();
        verify(&input)?;
        let iterations = (800_000 / input.len()).max(1);
        compare(
            name,
            iterations,
            |ctx| parse::<false>(ctx, &input),
            |ctx| parse::<true>(ctx, &input),
        );
    }
    Ok(())
}

#[test]
fn sharing_uses_final_decoded_order_and_stays_local() -> Result<()> {
    let raw = br#"[{"a":1,"b":2},{"\u0061":0,"b":4,"a":3},{"b":5,"a":6},{"a":7,"b":8}]"#;
    verify(raw)?;
    verify(br#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"i":9,"j":10,"k":11,"l":12,"m":13,"n":14,"o":15,"o":16}"#)?;
    let mut first = context();
    let mut second = context();
    let a = parse::<true>(&mut first, raw)?;
    let b = parse::<true>(&mut second, raw)?;
    let (Slot::Array(left), Slot::Array(right)) = (&a, &b) else {
        panic!()
    };
    let [Slot::Pairs(_), x, Slot::Pairs(_), y] = &left.entries.data[..] else {
        panic!()
    };
    let (names, _) = x.split().unwrap();
    assert!(Arc::ptr_eq(names, y.split().unwrap().0));
    assert!(!Arc::ptr_eq(
        names,
        right.entries.data[1].split().unwrap().0
    ));
    let survivor = y.clone();
    drop((a, b));
    assert_eq!(second.stats().retained_memory_bytes, 0);
    let row = size_of::<Row<2>>() + COUNTERS;
    let descriptor = size_of::<ContainerBuffer<Value>>() + COUNTERS + 2 * size_of::<Value>();
    assert_eq!(first.stats().retained_memory_bytes, row + descriptor);
    drop(survivor);
    assert_eq!(first.stats().retained_memory_bytes, 0);
    Ok(())
}

#[test]
fn repeated_novel_keys_cannot_fill_the_cache() -> Result<()> {
    let mut ctx = context();
    let mut cache = Cache::default();
    for n in 1..=WIDTH {
        for prefix in ["first", "second", "third"] {
            for _ in 0..2 {
                let mut pairs = Buffer::with_capacity(&mut ctx, n)?;
                for i in 0..n {
                    let name = format!("{prefix}{i}");
                    pairs
                        .data
                        .push((ctx.bytes(name.as_bytes())?, Slot::Scalar(Value::nil())));
                }
                let row = cache.finish(&mut ctx, pairs)?;
                if prefix != "first" {
                    assert!(matches!(row, Slot::Pairs(_)));
                }
            }
        }
    }
    let expected: usize = (1..=WIDTH)
        .map(|n| size_of::<ContainerBuffer<Value>>() + COUNTERS + n * size_of::<Value>())
        .sum();
    assert_eq!(ctx.stats().retained_memory_bytes, expected);
    drop(cache);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    let long = br#"[{"a-long-field-name":1},{"a-long-field-name":2}]"#;
    let Slot::Array(array) = parse::<true>(&mut ctx, long)? else {
        panic!()
    };
    assert!(
        array
            .entries
            .data
            .iter()
            .all(|row| matches!(row, Slot::Pairs(_)))
    );
    Ok(())
}

#[test]
fn allocations_and_failed_parses_release_every_charge() -> Result<()> {
    let raw = br#"[{"x":1},{"x":2},{"x":3}]"#;
    let mut baseline = context();
    drop(parse::<true>(&mut baseline, raw)?);
    let peak = baseline.stats().peak_memory_bytes;
    for limit in 0..=peak {
        let mut ctx = context();
        ctx.options.limits.memory_bytes = Some(limit);
        let result = parse::<true>(&mut ctx, raw);
        if limit < peak {
            assert_eq!(result.err().unwrap().kind, ErrorKind::Memory);
        } else {
            drop(result?);
        }
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        assert!(ctx.stats().peak_memory_bytes <= limit);
    }
    for end in 0..raw.len() {
        let mut ctx = context();
        assert!(parse::<true>(&mut ctx, &raw[..end]).is_err());
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
    Ok(())
}
