fn main() {
    let a: Vec<String> = std::env::args().collect();
    let s = vibescript::Engine::new().compile(&std::fs::read_to_string(&a[1]).unwrap()).unwrap();
    vibescript::zz_hist::dis(&s);
}
