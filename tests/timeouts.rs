use async_rs::{
    Noop,
    traits::Executor,
    util::{race, timeout},
};
use std::{
    future, io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// A future that never completes and records being dropped.
struct Stuck<'a>(&'a AtomicBool);

impl Future for Stuck<'_> {
    type Output = u8;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::task::Poll::Pending
    }
}

impl Drop for Stuck<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn race_prefers_the_first_future_and_drops_the_loser() {
    assert_eq!(Noop.block_on(race(async { 1 }, async { 2 })), 1);
    assert_eq!(Noop.block_on(race(future::pending(), async { 2 })), 2);

    for stuck_first in [true, false] {
        let dropped = AtomicBool::new(false);
        let mut raced = Box::pin(async {
            let output = if stuck_first {
                race(Stuck(&dropped), async { 3 }).await
            } else {
                race(async { 3 }, Stuck(&dropped)).await
            };
            // The loser is gone before the winner's output is handed over.
            assert!(dropped.load(Ordering::SeqCst));
            output
        });
        assert_eq!(Noop.block_on(&mut raced), 3);
    }
}

#[test]
fn noop_timeout_expires_after_the_first_poll() {
    let hour = Duration::from_secs(3600);
    assert_eq!(Noop.block_on(timeout(&Noop, hour, async { 1 })).unwrap(), 1);

    let dropped = AtomicBool::new(false);
    let error = Noop
        .block_on(timeout(&Noop, hour, Stuck(&dropped)))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(dropped.load(Ordering::SeqCst));
}

#[cfg(any(feature = "tokio", feature = "smol", feature = "async-io"))]
mod active {
    use super::*;
    use async_rs::traits::Reactor;
    use std::time::Instant;

    fn timeout_contract<R: Executor + Reactor>(runtime: &R) {
        let long = Duration::from_secs(60);
        let short = Duration::from_millis(20);

        assert_eq!(
            runtime
                .block_on(timeout(runtime, long, async { 1 }))
                .unwrap(),
            1
        );

        // The future's own result is kept as the inner layer.
        let nested = runtime.block_on(timeout(runtime, long, async {
            Err::<(), _>(io::Error::other("inner"))
        }));
        assert_eq!(nested.unwrap().unwrap_err().kind(), io::ErrorKind::Other);

        // A future that needs several polls completes within its limit.
        let slept = runtime.block_on(timeout(runtime, long, async {
            runtime.sleep(short).await;
            2
        }));
        assert_eq!(slept.unwrap(), 2);

        let dropped = AtomicBool::new(false);
        let start = Instant::now();
        let mut bounded = Box::pin(async {
            let result = timeout(runtime, short, Stuck(&dropped)).await;
            // The future is dropped before the timeout is reported.
            assert!(dropped.load(Ordering::SeqCst));
            result
        });
        let error = runtime.block_on(&mut bounded).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= short);

        // A future that is ready on its first poll wins against an elapsed deadline.
        let late = timeout(runtime, Duration::from_millis(1), async { 3 });
        std::thread::sleep(short);
        assert_eq!(runtime.block_on(late).unwrap(), 3);
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_timeout_contract() {
        timeout_contract(&async_rs::Runtime::tokio().unwrap());
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_timeout_contract() {
        timeout_contract(&async_rs::Runtime::smol());
    }

    #[cfg(all(feature = "async-global-executor", feature = "async-io"))]
    #[test]
    fn async_global_executor_timeout_contract() {
        timeout_contract(&async_rs::Runtime::async_global_executor());
    }

    #[cfg(feature = "async-io")]
    #[test]
    fn async_io_timeout_contract() {
        timeout_contract(&async_rs::util::RuntimeParts::new(Noop, async_rs::AsyncIO));
    }

    #[cfg(feature = "async-io")]
    #[test]
    fn timeout_deadline_starts_at_the_call() {
        use std::task::{Context, Waker};

        let dropped = AtomicBool::new(false);
        let mut bounded = Box::pin(timeout(
            &async_rs::AsyncIO,
            Duration::from_millis(5),
            Stuck(&dropped),
        ));
        std::thread::sleep(Duration::from_millis(20));
        let mut cx = Context::from_waker(Waker::noop());
        // An expired async-io Timer is immediately ready; one created on first poll is pending.
        assert!(bounded.as_mut().poll(&mut cx).is_ready());
    }
}
