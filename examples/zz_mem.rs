use std::{alloc::*, collections::BTreeMap, sync::atomic::{AtomicUsize, Ordering::Relaxed}, time::Instant};
struct A; static LIVE: AtomicUsize = AtomicUsize::new(0); static N: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for A {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { LIVE.fetch_add(l.size(), Relaxed); N.fetch_add(1, Relaxed); unsafe { System.alloc(l) } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { LIVE.fetch_sub(l.size(), Relaxed); unsafe { System.dealloc(p, l) } }
}
#[global_allocator] static G: A = A;
use vibescript::*;
fn main() {
    let e = Engine::new();
    let opt = || CallOptions { limits: Limits { steps: None, memory_bytes: Some(1 << 30), recursion: 256 }, ..CallOptions::default() };
    let warm = e.compile("def run -> int\n 1\nend\n").unwrap();
    let t = Instant::now(); for _ in 0..100_000 { std::hint::black_box(warm.call("run", &[], opt()).unwrap()); }
    println!("trivial call {:.0} ns", t.elapsed().as_nanos() as f64 / 1e5);
    let n0 = N.load(Relaxed); warm.call("run", &[], opt()).unwrap(); println!("trivial call allocations {}", N.load(Relaxed) - n0);
    for (name, body, ty, per) in [
        ("array<int> 10k", "(0...10000).map { |i| i }", "array<int>", 10000.0), ("array<float> 10k", "(0...10000).map { |i| i / 2 }", "array<float>", 10000.0),
        ("array<string> 20 chars", "(0...10000).map { |i| \"abcdefghijklmnop#{10000 + i}\" }", "array<string>", 10000.0),
        ("array<string> 9 chars", "(0...10000).map { |i| \"abcd#{10000 + i}\" }", "array<string>", 10000.0),
        ("records 4 scalar fields", "(0...10000).map { |i| { id: i, qty: 2, price: 3.5, ok: true } }", "array<any>", 10000.0),
        ("records 8 scalar fields", "(0...10000).map { |i| { a: i, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 } }", "array<any>", 10000.0),
        ("pairs [i, i]", "(0...10000).map { |i| [i, i] }", "array<any>", 10000.0)] {
        let s = e.compile(&format!("def run -> {ty}\n {body}\nend\n")).unwrap_or_else(|x| panic!("{name}: {x}"));
        s.call("run", &[], opt()).unwrap();
        let a = LIVE.load(Relaxed); let o = s.call("run", &[], opt()).unwrap(); let b = LIVE.load(Relaxed);
        println!("{name:26} live {:7.1} B/item  tracked retained {:7.1}", (b - a) as f64 / per, o.stats.retained_memory_bytes as f64 / per);
    }
    // JSON document
    let doc = format!("[{}]", (0..2000).map(|i| format!("{{\"id\":{i},\"sku\":\"SKU-{i:05}\",\"name\":\"Product number {i} deluxe\",\"price\":{}.5,\"tags\":[\"new\",\"sale\"],\"stock\":{{\"nyc\":{},\"sfo\":3}}}}", i % 90, i % 7)).collect::<Vec<_>>().join(","));
    for (n, src) in [("JSON.parse whole", "def run(raw: string) -> any\n JSON.parse(raw)\nend\n"), ("JSON.parse, use 1 field", "def run(raw: string) -> int\n rows = JSON.parse(raw).as(array<{ id: int, ... }>)\n rows.sum { |r| r[\"id\"] }\nend\n")] {
        match e.compile(src) { Err(x) => println!("{n}: {x}"), Ok(s) => {
            let arg = [Value::bytes(doc.clone().into_bytes())]; s.call("run", &arg, opt()).unwrap();
            let t = Instant::now(); let a = LIVE.load(Relaxed); let o = s.call("run", &arg, opt()).unwrap(); let ns = t.elapsed();
            println!("{n}: doc {} B, retained live {} B = {:.1}x, tracked peak {:.1}x, {:?}", doc.len(), LIVE.load(Relaxed) - a, (LIVE.load(Relaxed) - a) as f64 / doc.len() as f64, o.stats.peak_memory_bytes as f64 / doc.len() as f64, ns);
        } }
    }
    // xip's per-module check: compile(source + require(name)) once per module
    let main: String = (0..150).map(|i| format!("def action{i}(x: int) -> int\n  y = x * {i} + 3\n  if y > 100\n    y = y - 7\n  end\n  y + helper{i}(y)\nend\n\ndef helper{i}(x: int) -> int\n  x // 2\nend\n\n")).collect();
    for m in [1usize, 10, 40] {
        let mods: BTreeMap<String, String> = (0..m).map(|k| (format!("m{k}.vibe"), format!("export def f{k}(x: int) -> int\n  x + {k}\nend\n").repeat(1))).collect();
        let mut e = Engine::new(); e.set_module_sources(mods.clone()).unwrap();
        let t = Instant::now(); e.compile(&main).unwrap(); let one = t.elapsed();
        let t = Instant::now(); for k in mods.keys() { e.compile(&format!("{main}\nrequire(\"{k}\")\n")).unwrap_or_else(|x| panic!("{x}")); } 
        println!("{} byte kit, {m} modules: compile once {one:?}, xip's module checks {:?}", main.len(), t.elapsed());
    }
}
