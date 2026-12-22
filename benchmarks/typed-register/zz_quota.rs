//! Exhaustive cutoffs, one axis at a time, including the first successful limit.
use vibescript::{CallOptions, Engine, Limits, Value};

fn main() {
    let mut paths = std::env::args().skip(1);
    let axis = paths.next().unwrap();
    let mut programs = 0;
    let mut cutoffs = 0;
    for path in paths {
        let cases: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let script = Engine::new()
                .compile(case["source"].as_str().unwrap())
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let args = [Value::array((0..40).map(Value::int).collect())];
            let function = case["function"].as_str().unwrap_or("run");
            let call = |limits| {
                script.call_with_stats(
                    function,
                    &args,
                    CallOptions {
                        limits,
                        ..Default::default()
                    },
                )
            };
            let full = Limits {
                steps: None,
                memory_bytes: None,
                recursion: 256,
            };
            let (out, stats) = call(full.clone());
            assert!(out.is_ok(), "{name}: {out:?}");
            println!("{name} full {out:?} {stats:?}");
            let end = match axis.as_str() {
                "steps" => stats.steps,
                "memory" => stats.peak_memory_bytes as u64,
                "recursion" => 8,
                _ => panic!("expected steps, memory or recursion"),
            };
            for limit in 0..=end {
                let mut limits = full.clone();
                match axis.as_str() {
                    "steps" => limits.steps = Some(limit),
                    "memory" => limits.memory_bytes = Some(limit as usize),
                    _ => limits.recursion = limit as usize,
                }
                let (out, stats) = call(limits);
                println!("{name} {limit} {out:?} {stats:?}");
            }
            cutoffs += end + 1;
            programs += 1;
        }
    }
    assert!(programs > 0);
    eprintln!("{programs} programs, {cutoffs} {axis} limits");
    vibescript::zz_hist::stats();
}
