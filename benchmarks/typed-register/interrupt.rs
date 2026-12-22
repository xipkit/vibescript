//! Interrupt an already-running register loop and a pooled capture update.
use std::time::{Duration, Instant};
use vibescript::{CallOptions, Engine, ErrorKind, Limits};

fn main() {
    for body in [
        "for i in 0...1000000000\n s = add(s, i)\n end",
        "(0...1000000000).each { |i| s = add(s, i) }",
    ] {
        let source = format!(
            "def add(a: int, b: int) -> int\n a+b\nend\ndef run -> int\n s = 0\n {body}\n s\nend"
        );
        let script = Engine::new().compile(&source).unwrap();
        for kind in [ErrorKind::Cancelled, ErrorKind::Deadline] {
            let mut options = CallOptions {
                limits: Limits {
                    steps: None,
                    ..Limits::default()
                },
                ..Default::default()
            };
            let delay = Duration::from_millis(100);
            let start = Instant::now();
            let worker = if kind == ErrorKind::Cancelled {
                let token = options.cancellation.clone();
                Some(std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    token.cancel();
                }))
            } else {
                options.deadline = Some(start + delay);
                None
            };
            let (result, stats) = script.call_with_stats("run", &[], options);
            let elapsed = start.elapsed();
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert_eq!(result.unwrap_err().kind, kind);
            assert!(stats.steps > 1000 && elapsed < Duration::from_secs(2));
            eprintln!("{kind:?} after {} steps in {elapsed:?}", stats.steps);
            vibescript::zz_hist::stats();
        }
    }
}
