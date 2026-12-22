use super::*;

// Exercise the transition on the card's numeric literals. The published
// fallback is the VM's own map, including its normal growth and index.
#[derive(Clone)]
enum Literal<const N: usize> {
    Record(Arc<Row<N>>),
    Map(Arc<Hash>),
}

impl<const N: usize> Literal<N> {
    fn put(&mut self, ctx: &mut CallContext, key: Value, number: i64) -> Result<()> {
        let value = Value::int(number);
        let row = match self {
            Self::Record(row) => row,
            Self::Map(map) => return Hash::make_mut(ctx, map)?.insert(ctx, key, value),
        };
        let shared = Arc::get_mut(row).is_none();
        if shared {
            ctx.work_bytes(N * size_of::<(Value, Value)>())?;
        }
        ctx.charge(1)?;
        for (i, name) in row.names.data.iter().enumerate() {
            ctx.charge(1)?;
            if name
                .require_byte_storage()?
                .equal_inline(ctx, key.require_byte_storage()?)?
            {
                if shared {
                    *row = Row::new(ctx, row.names.clone(), row.values.clone())?;
                }
                Arc::get_mut(row).unwrap().values[i] = Slot::Scalar(value);
                return Ok(());
            }
        }
        let map = row.changed(ctx, &[], Some((key, value)))?;
        *self = Self::Map(map);
        Ok(())
    }

    fn remove(&mut self, ctx: &mut CallContext, indices: &[usize]) -> Result<()> {
        if indices.is_empty() {
            return Ok(());
        }
        match self {
            Self::Record(row) => *self = Self::Map(row.changed(ctx, indices, None)?),
            Self::Map(map) => {
                let mut positions = Buffer::empty();
                positions.extend(ctx, indices)?;
                Hash::make_mut(ctx, map)?.remove_keys(ctx, positions)?;
            }
        }
        Ok(())
    }
}

impl<const N: usize> Row<N> {
    fn changed(
        &self,
        ctx: &mut CallContext,
        removed: &[usize],
        extra: Option<(Value, Value)>,
    ) -> Result<Arc<Hash>> {
        let capacity = if extra.is_some() {
            N.max(4) * 2
        } else {
            N - removed.len()
        };
        let mut pairs = Buffer::with_capacity(ctx, capacity)?;
        if extra.is_none() {
            ctx.charge_each(N as u64)?;
        }
        for (i, (k, v)) in self.names.data.iter().zip(&self.values).enumerate() {
            if !removed.contains(&i) {
                let Slot::Scalar(value) = v else {
                    return Err(Error::new(
                        ErrorKind::Argument,
                        "probe requires a scalar literal",
                    ));
                };
                pairs.data.push((k.clone(), value.clone()));
            }
        }
        pairs.data.extend(extra);
        Hash::from_distinct(ctx, pairs, 1, 0, Summary::PLAIN)?.into_arc(ctx)
    }
}

fn keys() -> [Value; 4] {
    ["id", "qty", "price", "ok"].map(Value::bytes)
}

fn numbers() -> [Value; 4] {
    [1, 2, 3, 4].map(Value::int)
}

fn record(ctx: &mut CallContext, names: Fields) -> Result<Literal<4>> {
    Ok(Literal::Record(Row::new(
        ctx,
        names,
        numbers().map(Slot::Scalar),
    )?))
}

fn map(ctx: &mut CallContext, names: &[Value]) -> Result<Literal<4>> {
    let mut pairs = Buffer::with_capacity(ctx, names.len())?;
    pairs.data.extend(names.iter().cloned().zip(numbers()));
    Ok(Literal::Map(
        Hash::from_distinct(ctx, pairs, 1, 0, Summary::PLAIN)?.into_arc(ctx)?,
    ))
}

/// Builds four-field literals and immediately inserts one more key.
pub(super) fn append<const SHARE: bool>(ctx: &mut CallContext) -> Result<()> {
    let keys = keys();
    let names = SHARE.then(|| fields(ctx, &keys)).transpose()?;
    for i in 0..10000 {
        ctx.charge_each(4)?;
        let mut object = match &names {
            Some(names) => record(ctx, names.clone())?,
            None => map(ctx, &keys)?,
        };
        object.put(ctx, Value::bytes_from_slice(b"next"), i)?;
        std::hint::black_box(object);
    }
    Ok(())
}

#[test]
fn overwrite_keeps_the_descriptor_and_the_original_step_count() -> Result<()> {
    for aliased in [false, true] {
        let mut ctx = context();
        let names = fields(&mut ctx, &keys())?;
        let mut row = record(&mut ctx, names.clone())?;
        let mut plain = map(&mut ctx, &keys())?;
        let alias = aliased.then(|| (row.clone(), plain.clone()));
        let start = ctx.stats().steps;
        row.put(&mut ctx, Value::bytes("price"), 10)?;
        let mid = ctx.stats().steps;
        plain.put(&mut ctx, Value::bytes("price"), 10)?;
        assert_eq!(mid - start, ctx.stats().steps - mid);
        let Literal::Record(row) = row else { panic!() };
        assert!(Arc::ptr_eq(&row.names, &names));
        let Slot::Scalar(value) = &row.values[2] else {
            panic!()
        };
        assert_eq!(value.as_int(), Some(10));
        if let Some((Literal::Record(old), _)) = alias {
            let Slot::Scalar(before) = &old.values[2] else {
                panic!()
            };
            assert_eq!(before.as_int(), Some(3));
        }
    }
    Ok(())
}

#[test]
fn edits_publish_once_or_leave_the_original_intact() -> Result<()> {
    for remove in [false, true] {
        for short in [false, true] {
            let mut ctx = context();
            let names = fields(&mut ctx, &keys())?;
            let mut row = record(&mut ctx, names)?;
            let original = row.clone();
            let live = ctx.stats().retained_memory_bytes;
            let bytes =
                (if remove { 2 } else { 8 }) * size_of::<(Value, Value)>() + Hash::header_bytes();
            ctx.options.limits.memory_bytes = Some(live + bytes - usize::from(short));
            let result = if remove {
                row.remove(&mut ctx, &[0, 2])
            } else {
                row.put(&mut ctx, Value::bytes_from_slice(b"next"), 5)
            };
            if short {
                assert_eq!(result.unwrap_err().kind, ErrorKind::Memory);
                let (Literal::Record(a), Literal::Record(b)) = (&original, &row) else {
                    panic!()
                };
                assert!(Arc::ptr_eq(a, b));
                assert_eq!(ctx.stats().retained_memory_bytes, live);
            } else {
                result?;
                assert_eq!(ctx.stats().retained_memory_bytes, live + bytes);
                let Literal::Map(map) = &row else { panic!() };
                let values: Vec<_> = map
                    .buffer
                    .data
                    .iter()
                    .map(|(_, v)| v.as_int().unwrap())
                    .collect();
                assert_eq!(
                    values,
                    if remove {
                        vec![2, 4]
                    } else {
                        vec![1, 2, 3, 4, 5]
                    }
                );
                ctx.options.limits.memory_bytes = None;
                row.put(&mut ctx, Value::bytes("id"), 6)?;
                assert!(matches!(row, Literal::Map(_)));
            }
            drop((original, row));
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }
    Ok(())
}
