//! Optional Tokio hosting for metered script calls and async host capabilities.

use crate::{CallOptions, CancellationToken, Error, ErrorKind, Outcome, Result, Script, Value};
use std::{
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Sleep,
};

pub use crate::vm::asynchronous::AsyncHostCall;

/// A host future that may borrow its scoped handle and arguments until it completes.
pub type HostFuture<'a> = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;

/// Limits concurrent script workers on the embedding application's Tokio runtime.
#[derive(Clone)]
pub struct Runner {
    slots: Arc<Semaphore>,
}
impl Runner {
    /// Creates a runner with a positive worker limit; it does not create a Tokio runtime.
    pub fn new(workers: usize) -> Result<Self> {
        if workers == 0 || workers > Semaphore::MAX_PERMITS {
            return Err(Error::new(ErrorKind::Argument, "invalid worker count"));
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(workers)),
        })
    }
    /// Reports slots not currently held by queued or executing blocking jobs.
    pub fn available_slots(&self) -> usize {
        self.slots.available_permits()
    }
    /// Runs script work on bounded workers and awaits native host futures without a worker.
    ///
    /// Dropping the future requests cancellation. A synchronous host callback keeps
    /// its worker reservation until it returns, including during nested async block
    /// calls. Cancellation, deadlines and latched quotas interrupt async host waits.
    /// A cancelled call may return before queued cleanup completes; cleanup uses
    /// the same worker limit.
    /// Trusted callbacks must keep individual future polls bounded and cooperate
    /// with cancellation while doing synchronous work.
    pub async fn call(
        &self,
        script: Script,
        name: String,
        args: Vec<Value>,
        options: CallOptions,
    ) -> Result<Outcome> {
        self.call_with_keywords(script, name, args, Vec::new(), options)
            .await
    }
    /// Runs a call with named arguments under the same worker and cancellation limits.
    pub async fn call_with_keywords(
        &self,
        script: Script,
        name: String,
        args: Vec<Value>,
        keywords: Vec<(String, Value)>,
        mut options: CallOptions,
    ) -> Result<Outcome> {
        options.validate()?;
        options.cancellation = options.cancellation.child_token();
        let _guard = CancelOnDrop(options.cancellation.clone());
        let mut future = pin!(crate::vm::asynchronous::call(
            self.slots.clone(),
            script,
            name,
            args,
            keywords,
            options,
        ));
        let result =
            poll_fn(
                |cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
                    Ok(Poll::Ready(result)) => Poll::Ready(Ok(result)),
                    Ok(Poll::Pending) => Poll::Pending,
                    Err(panic) => Poll::Ready(Err(panic)),
                },
            )
            .await;
        match result {
            Ok(result) => result,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("host callback panic");
                Err(Error::new(
                    ErrorKind::Host,
                    format!("script worker failed: {message}"),
                ))
            }
        }
    }
}

pub(crate) async fn acquire(
    slots: Arc<Semaphore>,
    cancellation: &CancellationToken,
    deadline: Option<Instant>,
) -> Result<OwnedSemaphorePermit> {
    let acquire = slots.acquire_owned();
    tokio::pin!(acquire);
    loop {
        if cancellation.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled, "execution cancelled"));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Error::new(
                ErrorKind::Deadline,
                "execution deadline exceeded",
            ));
        }
        tokio::select! {
            permit = &mut acquire => return permit.map_err(|_| Error::new(ErrorKind::Host, "worker pool closed")),
            _ = pause(Duration::from_millis(5)) => (),
        }
    }
}

/// Waits for `duration` on the runtime's clock.
#[allow(
    clippy::disallowed_methods,
    reason = "the crate's one timer, Tokio's as adamantium::time::sleep is outside its test harness; vibescript cannot depend on adamantium while it declares an older Rust than adamantium needs"
)]
pub(crate) fn pause(duration: Duration) -> Sleep {
    tokio::time::sleep(duration)
}

/// A test's watchdog: awaits `future`, and fails the test, naming `what`,
/// when it is still pending after `limit`. Nothing resumes after the limit,
/// so the future is dropped only by the failure that reports it.
#[cfg(test)]
pub(crate) async fn within<T: Send>(
    limit: Duration,
    what: &str,
    future: impl Future<Output = T> + Send,
) -> T {
    tokio::select! {
        biased;
        value = future => value,
        () = pause(limit) => panic!("{what} was still pending after {limit:?}"),
    }
}

/// Runs `work` on Tokio's blocking pool and waits for it. A panic in the
/// work resumes here; a worker that is cancelled or shut down is a host error.
#[allow(
    clippy::disallowed_methods,
    reason = "the crate's one blocking spawn, with the panic propagation of adamantium::blocking, which vibescript cannot depend on while it declares an older Rust than adamantium needs"
)]
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        if error.is_panic() {
            std::panic::resume_unwind(error.into_panic());
        }
        Error::new(ErrorKind::Host, format!("script worker failed: {error}"))
    })
}

/// Runs `cleanup` on a blocking worker once `slots` has a permit for it,
/// with nothing waiting for it: a caller that has already been answered
/// must not wait for a busy worker. The permit is held until `cleanup`
/// returns, so the work stays within the runner's worker limit.
#[allow(
    clippy::disallowed_methods,
    reason = "the crate's one detached task: it outlives the cancelled call that leaves it behind, so no scope could join it, and it ends after one job under a worker permit"
)]
pub(crate) fn retire<T: Send + 'static>(
    runtime: &Handle,
    slots: Arc<Semaphore>,
    cleanup: impl FnOnce() -> T + Send + 'static,
) {
    runtime.spawn(async move {
        let permit = slots.acquire_owned().await.ok();
        let _result = blocking(move || {
            let _permit = permit;
            cleanup()
        })
        .await;
    });
}

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
