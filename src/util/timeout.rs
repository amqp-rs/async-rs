use crate::traits::Reactor;
use std::{
    future::{self, Future},
    io,
    pin::pin,
    task::Poll,
    time::Duration,
};

/// Drive two futures concurrently, returning the output of whichever completes first.
///
/// Both futures are polled by the calling task on each wake, `first` before `second`, so `first`
/// wins when both are ready on the same poll. Nothing is spawned, and the returned future is
/// `Send` when both inputs are.
///
/// # Cancellation
///
/// The future that did not complete is dropped as soon as the other one does, before the output
/// is returned. Whatever it had not finished is abandoned, so it must be safe to drop at any of its
/// await points. A spawned [`Task`](crate::util::Task) detaches when dropped and keeps running;
/// cancel such a task explicitly if losing the race must stop it. Dropping the returned future
/// drops both inputs.
pub async fn race<T>(first: impl Future<Output = T>, second: impl Future<Output = T>) -> T {
    let mut first = pin!(first);
    let mut second = pin!(second);
    future::poll_fn(|cx| {
        if let Poll::Ready(output) = first.as_mut().poll(cx) {
            return Poll::Ready(output);
        }
        second.as_mut().poll(cx)
    })
    .await
}

/// Wait for a future for at most `duration`.
///
/// Resolves to the future's output, or to an [`io::ErrorKind::TimedOut`] error if the reactor's
/// [`sleep`](Reactor::sleep) completes first. The output is returned as is: a future that already
/// yields an `io::Result` produces a nested result, whose outer layer only ever reports the
/// timeout.
///
/// The timer is a [`Reactor::sleep`], created by this call rather than on first poll. The call
/// therefore has the reactor's requirements for creating a timer: a Tokio reactor needs a runtime
/// with its time driver enabled, bound to the kit or entered by the caller, and panics without
/// one. The sleeps of the Tokio, smol and async-io reactors count from their creation, so with
/// them the deadline counts from this call and delaying the first poll does not extend it. The
/// future is polled before the timer, so one that is ready on its first poll succeeds even when
/// the deadline has passed.
///
/// [`Noop`](crate::Noop) completes sleeps immediately, so with it a future that is still pending
/// after its first poll times out at once, whatever the duration.
///
/// Nothing is spawned: the future and the timer are polled by the calling task, and the returned
/// future is `Send` when `future` is. It does not borrow the reactor.
///
/// # Cancellation
///
/// When the deadline elapses, `future` is dropped before the error is returned, wherever it was
/// suspended; see [`race`]. Dropping the returned future drops `future` and the timer.
///
/// ```
/// # #[cfg(feature = "tokio")]
/// # fn main() -> std::io::Result<()> {
/// use async_rs::{Runtime, traits::Executor, util::timeout};
/// use std::{future, io, time::Duration};
///
/// let runtime = Runtime::tokio()?;
/// runtime.block_on(async {
///     let ready = timeout(&runtime, Duration::from_secs(5), async { 42 }).await;
///     assert_eq!(ready.unwrap(), 42);
///
///     let stuck = timeout(&runtime, Duration::from_millis(10), future::pending::<()>()).await;
///     assert_eq!(stuck.unwrap_err().kind(), io::ErrorKind::TimedOut);
/// });
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "tokio"))]
/// # fn main() {}
/// ```
pub fn timeout<R: Reactor, F: Future>(
    reactor: &R,
    duration: Duration,
    future: F,
) -> impl Future<Output = io::Result<F::Output>> + use<R, F> {
    let sleep = reactor.sleep(duration);
    race(async move { Ok(future.await) }, async move {
        sleep.await;
        Err(io::ErrorKind::TimedOut.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Noop, util::test::assert_send};

    fn assert_static<T: 'static>(_t: &T) {}

    #[test]
    fn futures_are_send_and_do_not_borrow_the_reactor() {
        let raced = race(future::ready(1), future::pending());
        assert_send(&raced);

        let bounded = {
            let reactor = Noop;
            timeout(&reactor, Duration::from_secs(1), future::ready(1))
        };
        assert_send(&bounded);
        assert_static(&bounded);
    }
}
