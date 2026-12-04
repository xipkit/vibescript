// Included in a scratch copy of the library to reach the same private operations as the VM.
use crate::{
    CallContext, CallOptions, Result, Value,
    address::{Address, Addresses, Bindings},
    budget::Buffer,
    hash::Hash,
    ops,
    value::Kind,
};
use std::{hint::black_box, time::Instant};

/// Times two existing-key operations per iteration and reports the charged steps.
pub fn measure(mode: &str, iterations: u32) -> Result<(u128, u64)> {
    let mut options = CallOptions::default();
    options.limits.steps = Some(100_000_000);
    let mut ctx = CallContext::new(options);
    let keys = [ctx.bytes(b"count")?, ctx.bytes(b"total")?];
    let mut hash = Hash::empty();
    for key in &keys {
        hash.insert(&mut ctx, key.clone(), Value::int(1))?;
    }
    let mut addresses = Addresses::empty();
    let mut stack = Buffer::empty();
    let start_steps = ctx.stats().steps;
    let elapsed = match mode {
        "replace" => {
            let start = Instant::now();
            for i in 0..iterations {
                for key in &keys {
                    hash.insert(&mut ctx, black_box(key).clone(), Value::int(i.into()))?;
                }
            }
            let elapsed = start.elapsed();
            assert_eq!(
                hash.buffer.data[1].1.as_int(),
                Some(i64::from(iterations) - 1)
            );
            elapsed
        }
        "read" => {
            let root = Value(Kind::Hash(hash.into_arc(&mut ctx)?));
            let start = Instant::now();
            for _ in 0..iterations {
                for key in &keys {
                    black_box(ops::index(&mut ctx, &root, black_box(key))?);
                }
            }
            start.elapsed()
        }
        "assign" => {
            let mut locals = [Some(Value(Kind::Hash(hash.into_arc(&mut ctx)?)))];
            let start = Instant::now();
            for i in 0..iterations {
                for key in &keys {
                    let address = Address::new(Some(0), locals[0].as_ref().unwrap().clone());
                    addresses.push(&mut ctx, address)?;
                    stack.push(&mut ctx, black_box(key).clone())?;
                    addresses.take_selectors_top(&mut ctx, &mut stack, 1)?;
                    let bindings = Bindings {
                        guard: None,
                        recover: false,
                        locals: &mut locals,
                        globals: &mut [],
                        bindings: &mut [],
                        namespaces: &mut [],
                    };
                    black_box(addresses.assign_top(&mut ctx, bindings, Value::int(i.into()))?);
                }
            }
            let elapsed = start.elapsed();
            let final_hash = locals[0].as_ref().unwrap().as_hash().unwrap();
            assert_eq!(final_hash[1].1.as_int(), Some(i64::from(iterations) - 1));
            elapsed
        }
        _ => panic!("expected read, assign or replace"),
    };
    Ok((elapsed.as_nanos(), ctx.stats().steps - start_steps))
}
