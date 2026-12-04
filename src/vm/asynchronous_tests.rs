use crate::{
    CallOptions, ErrorKind, HostMethod, Value,
    actor::Actor,
    asynchronous::{Runner, pause, within},
    objects::HeapWatch,
};
use std::{future::pending, sync::Arc, time::Duration};
use tokio::sync::Notify;

type Memory = Arc<Actor<Option<Arc<crate::budget::Memory>>>>;

/// The strong count of an observed memory account: one once only the
/// observer holds it.
fn holders(memory: &Memory) -> Option<usize> {
    memory.read(|memory| memory.as_ref().map(Arc::strong_count))
}

#[tokio::test]
async fn abandoned_async_invocations_release_unreachable_cycles() {
    for nested in [false, true] {
        let memory: Memory = Arc::new(Actor::new(None));
        let heap = Arc::new(Actor::new(HeapWatch::default()));
        let entered = Arc::new(Notify::new());
        let (saved_memory, saved_heap, ready) = (memory.clone(), heap.clone(), entered.clone());
        let mut engine = crate::Engine::new();
        engine.register_method(
            "pause",
            HostMethod::new_async("pause", move |call, _, _| {
                let (saved_memory, saved_heap, ready) =
                    (saved_memory.clone(), saved_heap.clone(), ready.clone());
                Box::pin(async move {
                    let ctx = call.context()?;
                    saved_memory.with(|memory| *memory = Some(ctx.identity()));
                    saved_heap.with(|heap| *heap = crate::objects::watch_heap(ctx));
                    ready.notify_one();
                    pending::<crate::Result<Value>>().await
                })
            }),
        );
        engine.register_method(
            "outer",
            HostMethod::new_async("outer", |call, _, _| {
                Box::pin(async move { call.call_block(vec![]).await })
            }),
        );
        let source = if nested {
            "class Box;property link: Box?;end;def run;outer(){b=Box.new;b.link=b;pause(b)};end"
        } else {
            "class Box;property link: Box?;end;def run;b=Box.new;b.link=b;pause(b);end"
        };
        let script = engine.compile(source).unwrap();
        let runner = Runner::new(1).unwrap();
        // Dropping the call abandons it, as a host that gives up on it would.
        let mut call = Box::pin(runner.call(script, "run".into(), vec![], CallOptions::default()));
        tokio::select! {
            _ = &mut call => panic!("the paused call finished"),
            () = within(Duration::from_secs(2), "the pause", entered.notified()) => (),
        }
        drop(call);
        assert!(heap.read(HeapWatch::gone), "nested={nested}");
        assert_eq!(holders(&memory), Some(1), "nested={nested}");
        assert_eq!(runner.available_slots(), 1);
    }
}

#[tokio::test]
async fn async_panic_paths_release_cycles_and_accounting() {
    for source in [
        "class Box;property link: Box?;end;def run;b=Box.new;b.link=b;fail(b);end",
        "class Box;property link: Box?;end;def run;outer(){b=Box.new;b.link=b;fail(b)};end",
        "class Box;property link: Box?;end;def run;sync(){b=Box.new;b.link=b;fail(b)};end",
    ] {
        for construction in [false, true] {
            let memory: Memory = Arc::new(Actor::new(None));
            let observed = memory.clone();
            let mut engine = crate::Engine::new();
            engine.register_method(
                "fail",
                HostMethod::new_async("fail", move |call, _, _| {
                    observed.with(|memory| *memory = Some(call.context().unwrap().identity()));
                    if construction {
                        panic!("constructing a host future");
                    }
                    Box::pin(async {
                        tokio::task::yield_now().await;
                        panic!("polling a host future");
                    })
                }),
            );
            engine.register_method(
                "outer",
                HostMethod::new_async("outer", |call, _, _| {
                    Box::pin(async move { call.call_block(vec![]).await })
                }),
            );
            engine.register_method(
                "sync",
                HostMethod::new_with_block("sync", |call, _, _| call.call_block(&[])),
            );
            let runner = Runner::new(1).unwrap();
            let error = runner
                .call(
                    engine.compile(source).unwrap(),
                    "run".into(),
                    vec![],
                    CallOptions::default(),
                )
                .await
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::Host);
            assert_eq!(holders(&memory), Some(1), "{source}");
            assert_eq!(runner.available_slots(), 1);
        }
    }
}

#[tokio::test]
async fn objects_retained_by_async_hosts_outlive_cancelled_invocations() {
    let memory: Memory = Arc::new(Actor::new(None));
    let retained = Arc::new(Actor::new(None));
    let entered = Arc::new(Notify::new());
    let (observed, saved, ready) = (memory.clone(), retained.clone(), entered.clone());
    let mut engine = crate::Engine::new();
    engine.register_method(
        "hold",
        HostMethod::new_async("hold", move |call, args, _| {
            let (observed, saved, ready) = (observed.clone(), saved.clone(), ready.clone());
            Box::pin(async move {
                let identity = call.context()?.identity();
                observed.with(|memory| *memory = Some(identity));
                drop(saved.with(|saved| saved.replace(args[0].clone())));
                ready.notify_one();
                pending::<crate::Result<Value>>().await
            })
        }),
    );
    let script=engine.compile("class Box;property n: int?;property link: Box?;end;def run;b=Box.new;b.n=3;b.link=b;hold(b);b.n=4;end\ndef read(b: Box) -> array<int | bool | nil>;[b.n,b.link==b];end").unwrap();
    let reader = script.clone();
    let runner = Runner::new(1).unwrap();
    let mut call = Box::pin(runner.call(script, "run".into(), vec![], CallOptions::default()));
    tokio::select! {
        _ = &mut call => panic!("the held call finished"),
        () = within(Duration::from_secs(2), "the hold", entered.notified()) => (),
    }
    drop(call);
    assert!(holders(&memory).is_some_and(|holders| holders > 1));
    let value = retained.with(Option::take).unwrap();
    // The instance returns to a later call of the script that declares its
    // class.
    let result = reader
        .call("read", std::slice::from_ref(&value), CallOptions::default())
        .unwrap();
    assert_eq!(result.value.to_string(), "[3, true]");
    drop(value);
    assert_eq!(holders(&memory), Some(1));
}

/// A wake that arrives while a host future blocks the worker thread on
/// another primitive must still end the bridge's wait: a channel receive
/// parks the same thread and takes the unpark token with it.
#[test]
fn a_wake_during_a_blocking_poll_still_resumes_the_synchronous_bridge() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let finished = runtime.block_on(async {
        // One message, so the send never waits for its receive.
        let (release, released) = std::sync::mpsc::sync_channel::<()>(1);
        let released = Actor::new(Some(released));
        let mut engine = crate::Engine::new();
        engine.register_method(
            "slow",
            HostMethod::new_async("slow", move |_, _, _| {
                let released = released.with(Option::take);
                Box::pin(async move {
                    // The timer's wake arrives while the receive blocks.
                    tokio::join!(pause(Duration::from_millis(1)), async move {
                        if let Some(released) = released {
                            released.recv().unwrap();
                        }
                    });
                    Ok(Value::int(7))
                })
            }),
        );
        engine.register_method(
            "sync",
            HostMethod::new_with_block("sync", |call, _, _| call.call_block(&[])),
        );
        let script = engine.compile("def run -> any;sync(){slow()};end").unwrap();
        let runner = Runner::new(1).unwrap();
        let call = runner.call(script, "run".into(), vec![], CallOptions::default());
        let call = async {
            let (outcome, ()) = tokio::join!(call, async {
                // The receive outlasts every wake its poll was waiting for,
                // the invocation's own watch among them.
                pause(Duration::from_millis(50)).await;
                release.send(()).unwrap();
            });
            outcome.map(|outcome| outcome.value.as_int())
        };
        // A lost wake is reported outside the runtime, which first has to
        // give up on the worker it left parked.
        tokio::select! {
            outcome = call => Some(outcome),
            () = pause(Duration::from_secs(5)) => None,
        }
    });
    // A bridge that lost the wake leaves its worker parked for good.
    runtime.shutdown_timeout(Duration::from_secs(1));
    assert_eq!(finished.expect("the call finished").unwrap(), Some(7));
}

/// An interruption that a block raises reaches the host waiting on that
/// block through the block's own result. The invocation's watch must not drop
/// the host first: a panic the host would have caught then escapes the call
/// as a host error instead.
#[tokio::test]
#[cfg_attr(not(panic = "unwind"), ignore = "catching a panic requires unwinding")]
async fn a_host_waiting_on_its_block_receives_the_blocks_interruption() {
    use std::{
        future::poll_fn,
        panic::{AssertUnwindSafe, catch_unwind},
        sync::atomic::{AtomicUsize, Ordering},
        task::Poll,
    };

    for nested in [false, true] {
        for kind in [ErrorKind::Internal, ErrorKind::Memory, ErrorKind::Cancelled] {
            let label = format!("nested={nested}/kind={kind:?}");
            let entered = Arc::new(Notify::new());
            // One message, so the send never waits for its receive.
            let (release, released) = std::sync::mpsc::sync_channel::<()>(1);
            let released = Actor::new(released);
            let caught = Arc::new(AtomicUsize::new(0));
            let mut engine = crate::Engine::new();
            let ready = entered.clone();
            engine.register("leaf", move |ctx, _| {
                match kind {
                    // As a panic's own abandonment of the block latches.
                    ErrorKind::Internal => {
                        let _latched =
                            ctx.latch_internal::<()>(Err(super::host_blocks::abandoned().into()));
                    }
                    ErrorKind::Memory => {
                        let _ignored = ctx.bytes(&[0; 65_536]);
                    }
                    _ => ctx.cancellation().cancel(),
                }
                ready.notify_one();
                released
                    .with(|released| released.recv_timeout(Duration::from_secs(3)))
                    .unwrap();
                panic!("nested host panic");
            });
            let observed = caught.clone();
            engine.register_method(
                "inspect",
                HostMethod::new_async("inspect", move |call, _, _| {
                    let observed = observed.clone();
                    Box::pin(async move {
                        let caught = {
                            let future = call.call_block(vec![]);
                            tokio::pin!(future);
                            poll_fn(|cx| {
                                match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
                                    Ok(Poll::Pending) => Poll::Pending,
                                    result => Poll::Ready(result),
                                }
                            })
                            .await
                        };
                        let panic = caught.expect_err("the block must propagate its panic");
                        assert_eq!(panic.downcast_ref::<&str>(), Some(&"nested host panic"));
                        observed.fetch_add(1, Ordering::SeqCst);
                        Ok(Value::int(7))
                    })
                }),
            );
            engine.register_method(
                "relay",
                HostMethod::new_async("relay", |call, _, _| {
                    Box::pin(async move { call.call_block(vec![]).await })
                }),
            );
            let leaf = if nested { "relay { leaf() }" } else { "leaf()" };
            let script = engine
                .compile(&format!("def run -> any; inspect {{ {leaf} }}; end"))
                .unwrap();
            let runner = Runner::new(1).unwrap();
            let options = CallOptions {
                limits: crate::Limits {
                    memory_bytes: Some(32_768),
                    ..crate::Limits::default()
                },
                ..CallOptions::default()
            };
            let (outcome, ()) = tokio::join!(
                within(
                    Duration::from_secs(3),
                    &label,
                    runner.call(script, "run".into(), vec![], options),
                ),
                async {
                    within(Duration::from_secs(3), &label, entered.notified()).await;
                    // The block holds its worker past the watch's next look,
                    // which comes before this pause ends.
                    pause(4 * super::asynchronous::WATCH_INTERVAL).await;
                    release.send(()).unwrap();
                },
            );
            let error = outcome.unwrap_err();
            assert_eq!(error.kind, kind, "{label}: {}", error.message);
            assert_eq!(caught.load(Ordering::SeqCst), 1, "{label}");
            assert_eq!(runner.available_slots(), 1, "{label}");
        }
    }
}

/// A host that stops waiting on its block is interrupted again, whether it
/// dropped the block call it polled or still holds it unpolled.
#[tokio::test]
async fn a_host_that_stops_waiting_on_its_block_is_interrupted() {
    use std::{future::poll_fn, task::Poll};

    for hold in [false, true] {
        let label = format!("hold={hold}");
        let entered = Arc::new(Notify::new());
        let ready = entered.clone();
        let mut engine = crate::Engine::new();
        engine.register_method(
            "visit",
            HostMethod::new_async("visit", move |call, _, _| {
                let ready = ready.clone();
                Box::pin(async move {
                    let mut block = Box::pin(call.call_block(vec![]));
                    poll_fn(|cx| {
                        assert!(block.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    if !hold {
                        drop(block);
                    }
                    ready.notify_one();
                    pending::<crate::Result<Value>>().await
                })
            }),
        );
        // The block can end only once cancelled, so it is still pending at
        // the host's first poll however fast its worker runs.
        engine.register_method(
            "wait",
            HostMethod::new_async(
                "wait",
                |_, _, _| Box::pin(pending::<crate::Result<Value>>()),
            ),
        );
        let script = engine
            .compile("def run -> any; visit { wait() }; end")
            .unwrap();
        let runner = Runner::new(1).unwrap();
        let cancellation = crate::CancellationToken::new();
        let options = CallOptions {
            cancellation: cancellation.clone(),
            ..CallOptions::default()
        };
        let (outcome, ()) = tokio::join!(
            within(
                Duration::from_secs(3),
                &label,
                runner.call(script, "run".into(), vec![], options),
            ),
            async {
                within(Duration::from_secs(3), &label, entered.notified()).await;
                cancellation.cancel();
            },
        );
        assert_eq!(outcome.unwrap_err().kind, ErrorKind::Cancelled, "{label}");
        assert_eq!(runner.available_slots(), 1, "{label}");
    }
}
