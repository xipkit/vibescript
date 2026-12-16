use super::*;
use crate::{CallOptions, Limits};

#[test]
fn excessive_literal_patterns_stop_before_allocating_normalized_output() {
    let mut ctx = CallContext::new(CallOptions::default());
    let pattern = vec![b'x'; 4 * LIMIT];
    let error = format(&mut ctx, &pattern, &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutputLimit);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    assert!(ctx.stats().peak_memory_bytes < 1024);
    assert_eq!(
        format(&mut ctx, b"ok", &[]).unwrap().as_bytes(),
        Some(&b"ok"[..])
    );
}

#[test]
fn precision_stops_shared_composites_before_expanding_large_payloads() {
    let mut value = Value::bytes(vec![b'x'; LIMIT + 1]);
    for _ in 0..24 {
        value = Value::array(vec![value.clone(), value]);
    }
    for (pattern, expected) in [
        (b"%.1s", &b"["[..]),
        (b"%.1v", &b"["[..]),
        (b"%.1q", &b"\"[\""[..]),
    ] {
        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                steps: Some(5000),
                memory_bytes: Some(4096),
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let result = format(&mut ctx, pattern, std::slice::from_ref(&value)).unwrap();
        assert_eq!(result.as_bytes(), Some(expected));
        drop(result);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}

#[test]
fn padding_reservations_latch_memory_exhaustion_and_release_scratch() {
    let mut ctx = CallContext::new(CallOptions {
        limits: Limits {
            memory_bytes: Some(4096),
            ..Limits::default()
        },
        ..CallOptions::default()
    });
    let error = format(&mut ctx, b"%1000000s", &[Value::bytes(b"")]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Memory);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    assert!(ctx.stats().peak_memory_bytes < 4096);
    assert_eq!(ctx.charge(0).unwrap_err().kind, ErrorKind::Memory);
}

#[test]
fn malformed_placeholder_expansion_checks_actual_size_before_allocation() {
    let mut ctx = CallContext::new(CallOptions::default());
    let error = format(&mut ctx, b"%1048576k", &[Value::int(7)]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutputLimit);
    assert_eq!(ctx.stats().retained_memory_bytes, 0);
    assert!(ctx.stats().peak_memory_bytes < 4096);
    assert_eq!(
        format(&mut ctx, b"%d", &[Value::int(7)])
            .unwrap()
            .as_bytes(),
        Some(&b"7"[..])
    );
}

#[test]
fn unclosed_arg_index_scans_pattern_linearly_and_respects_step_budgets() {
    let run = |pattern: &[u8], limit: Option<u64>| {
        let mut ctx = CallContext::new(CallOptions {
            limits: Limits {
                steps: limit,
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        let result = format_scanned(&mut ctx, pattern, &[Value::int(1)]);
        let stats = ctx.stats();
        let (output, scanned) = match result {
            Ok((value, scanned)) => (Ok(value.as_bytes().unwrap().to_vec()), scanned),
            Err(error) => (Err(error), 0),
        };
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        (output, stats.steps, scanned)
    };

    let p2000 = "%1$[x".repeat(2000);
    let p4000 = "%1$[x".repeat(4000);
    let (out2000, steps2000, scanned2000) = run(p2000.as_bytes(), None);
    let (out4000, steps4000, scanned4000) = run(p4000.as_bytes(), None);
    assert_eq!(out2000.unwrap(), "%!x(BADINDEX)".repeat(2000).as_bytes());
    assert_eq!(out4000.unwrap(), "%!x(BADINDEX)".repeat(4000).as_bytes());

    // Prepared pattern is "%[x" * N (3 * N bytes). A single scan to EOF proves
    // no closing ']' exists for the rest of both render passes.
    assert!(scanned2000 <= 3 * 2000, "scanned2000={scanned2000}");
    assert!(scanned4000 <= 3 * 4000, "scanned4000={scanned4000}");
    assert!(
        scanned4000 <= 2 * scanned2000 + 8,
        "scanned2000={scanned2000}, scanned4000={scanned4000}"
    );
    assert!(
        steps4000 <= 2 * steps2000 + 8,
        "steps2000={steps2000}, steps4000={steps4000}"
    );

    // Step quota boundary enforcement on unclosed patterns.
    let (err, _, _) = run(p2000.as_bytes(), Some(steps2000 - 1));
    assert_eq!(err.unwrap_err().kind, ErrorKind::Steps);
    let (ok, exact_steps, _) = run(p2000.as_bytes(), Some(steps2000));
    assert!(ok.is_ok());
    assert_eq!(exact_steps, steps2000);

    // Mixed closed + unclosed and trailing-close patterns preserve Go parity
    // while keeping total scanned bytes linear across both render passes.
    let mixed = format!("%[1]s{}", "%1$[x".repeat(1000));
    let (mixed_out, _, mixed_scanned) = run(mixed.as_bytes(), None);
    assert_eq!(
        mixed_out.unwrap(),
        format!("1{}", "%!x(BADINDEX)".repeat(1000)).as_bytes()
    );
    assert!(
        mixed_scanned <= 2 * mixed.len(),
        "mixed_scanned={mixed_scanned}"
    );

    let trailing_close = format!("{}]s", "%1$[x".repeat(1000));
    let (close_out, _, close_scanned) = run(trailing_close.as_bytes(), None);
    assert_eq!(close_out.unwrap(), b"%!s(BADINDEX)");
    assert!(
        close_scanned <= 2 * trailing_close.len(),
        "close_scanned={close_scanned}"
    );

    for (pattern, expected) in [
        (b"%[x]s".as_slice(), b"%!s(BADINDEX)".as_slice()),
        (b"%[-1]s", b"%!s(BADINDEX)"),
        (b"%1$[x]s", b"%!s(BADINDEX)"),
    ] {
        let (out, _, _) = run(pattern, None);
        assert_eq!(out.unwrap(), expected);
    }
}
