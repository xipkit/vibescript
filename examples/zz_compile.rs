use std::{hint::black_box, time::Instant};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let v: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&a[1]).unwrap()).unwrap();
    let secs: f64 = a[2].parse().unwrap();
    let max: usize = a[3].parse().unwrap();
    let src: Vec<&str> = v.iter().filter(|c| c.get("block_probe").is_none() && c.get("capability_probe").is_none() && c.get("module_paths").is_none()).filter_map(|c| c["source"].as_str()).filter(|s| s.len() <= max).collect();
    let e = vibescript::Engine::new();
    let ok: Vec<&str> = src.into_iter().filter(|s| e.compile(s).is_ok()).collect();
    let bytes: usize = ok.iter().map(|s| s.len()).sum(); let lines: usize = ok.iter().map(|s| s.lines().count()).sum();
    let (mut n, mut tt, mut tc) = (0, 0u128, 0u128);
    let t = Instant::now();
    while t.elapsed().as_secs_f64() < secs {
        for s in &ok { let q = Instant::now(); black_box(vibescript::tooling::tokens(s).unwrap()); tt += q.elapsed().as_nanos(); let q = Instant::now(); black_box(e.compile(s).unwrap()); tc += q.elapsed().as_nanos(); }
        n += 1;
    }
    println!("{} scripts {bytes} bytes {lines} lines: tokens {:.2} ms, compile {:.2} ms, {:.1} us/script, {:.0} ns/byte", ok.len(), tt as f64 / n as f64 / 1e6, tc as f64 / n as f64 / 1e6, tc as f64 / n as f64 / 1e3 / ok.len() as f64, tc as f64 / n as f64 / bytes as f64);
}
