use std::{alloc::*, sync::atomic::{AtomicI64, Ordering::Relaxed}, time::Instant, hint::black_box};
struct A; static LIVE: AtomicI64 = AtomicI64::new(0); static N: AtomicI64 = AtomicI64::new(0);
unsafe impl GlobalAlloc for A {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { LIVE.fetch_add(l.size() as i64, Relaxed); N.fetch_add(1, Relaxed); unsafe { System.alloc(l) } }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { LIVE.fetch_sub(l.size() as i64, Relaxed); N.fetch_sub(1, Relaxed); unsafe { System.dealloc(p, l) } }
}
#[global_allocator] static G: A = A;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let v: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&a[1]).unwrap()).unwrap();
    let e = vibescript::Engine::new(); let src: Vec<&str> = v.iter().filter_map(|c| c["source"].as_str()).filter(|s| e.compile(s).is_ok()).collect();
    let mut keep = Vec::with_capacity(src.len()); let (l, n) = (LIVE.load(Relaxed), N.load(Relaxed)); let t = Instant::now();
    for s in &src { keep.push(e.compile(s).unwrap()); }
    let ct = t.elapsed(); let (l, n) = (LIVE.load(Relaxed) - l, N.load(Relaxed) - n);
    let k = src.len() as i64; let bytes: usize = src.iter().map(|s| s.len()).sum();
    println!("{k} scripts, source {} B each, live {} B and {} allocations each, compile {:.1} us each", bytes as i64 / k, l / k, n / k, ct.as_nanos() as f64 / 1e3 / k as f64);
    // model: rebuild the same number and size of blocks from one flat buffer, after hashing 2x the source
    let (blocks, size) = ((n / k) as usize, (l / n) as usize); let flat = vec![7u8; blocks * size + 2 * bytes / k as usize];
    let t = Instant::now();
    for _ in 0..20_000 { let h = flat.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3)); black_box(h); let v: Vec<Vec<u8>> = (0..blocks).map(|i| flat[i * size..(i + 1) * size].to_vec()).collect(); black_box(v); }
    println!("model decode {:.1} us", t.elapsed().as_nanos() as f64 / 2e7);
}
