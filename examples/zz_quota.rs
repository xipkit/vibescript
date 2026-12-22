use vibescript::*;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let v: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&a[1]).unwrap()).unwrap();
    let mem = a[2] == "memory";
    for c in &v {
        let Ok(s) = Engine::new().compile(c["source"].as_str().unwrap()) else { continue };
        let args = [Value::array((0..40).map(Value::int).collect())];
        let f = c["function"].as_str().unwrap();
        let call = |steps, memory| match s.call_with_stats(f, &args, CallOptions { limits: Limits { steps, memory_bytes: memory, recursion: 256 }, ..CallOptions::default() }) {
            (Ok(o), st) => format!("ok {:?} {} {} {}", o, st.steps, st.peak_memory_bytes, st.retained_memory_bytes),
            (Err(e), st) => format!("err {:?} {} at {:?} {} {} {}", e.kind, e.message, e.offset, st.steps, st.peak_memory_bytes, st.retained_memory_bytes),
        };
        let full = call(None, None);
        println!("{} {full}", c["name"]);
        let n: Vec<u64> = full.split(' ').rev().take(3).filter_map(|x| x.parse().ok()).collect();
        let (peak, steps) = (n[1], n[2]);
        if mem { for m in (0..=peak).step_by(8) { println!("{} m{m} {}", c["name"], call(None, Some(m as usize))); } }
        else { for k in 0..=steps { println!("{} s{k} {}", c["name"], call(Some(k), None)); } }
    }
}
