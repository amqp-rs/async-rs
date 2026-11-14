//! tokio implementation of async runtime definition traits

use crate::{
    Runtime,
    sys::AsSysFd,
    traits::{Executor, Reactor, RuntimeKit},
    util::Task,
};
use async_compat::{Compat, CompatExt};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use std::{
    future::Future,
    io::{self, Read, Write},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    runtime::{EnterGuard, Handle, Runtime as TokioRT},
    time::Sleep,
};
use tokio_stream::{StreamExt, wrappers::IntervalStream};

use task::TTask;

/// Type alias for the tokio runtime
pub type TokioRuntime = Runtime<Tokio>;

impl TokioRuntime {
    /// Create a new TokioRuntime backed by a freshly created tokio multi-threaded runtime.
    pub fn tokio() -> io::Result<Self> {
        Ok(Self::tokio_with_runtime(TokioRT::new()?))
    }

    /// Create a new TokioRuntime and bind it to the current tokio runtime by default.
    #[must_use]
    pub fn tokio_current() -> Self {
        Self::new(Tokio::current())
    }

    /// Create a new TokioRuntime and bind it to the tokio runtime associated to this handle by default.
    #[must_use]
    pub fn tokio_with_handle(handle: Handle) -> Self {
        Self::new(Tokio::default().with_handle(handle))
    }

    /// Create a new TokioRuntime and bind it to this tokio runtime.
    #[must_use]
    pub fn tokio_with_runtime(runtime: TokioRT) -> Self {
        Self::new(Tokio::default().with_runtime(runtime))
    }

    /// Shut down the owned Tokio runtime, waiting for its blocking tasks to finish.
    ///
    /// Returns the runtime unchanged if another clone still owns it or this is called from a
    /// Tokio task, including a `spawn_blocking` task. A runtime bound only to a handle has no
    /// owned runtime to shut down and returns `Ok(())`.
    ///
    /// Dropping the last owner never waits: wherever it happens, it starts a nonblocking
    /// shutdown and returns. This method is the way to wait, and does so even if a Tokio handle
    /// was entered on a plain thread. Call it from an ordinary thread, not from a runtime worker
    /// or an active async executor.
    ///
    /// # Panics
    ///
    /// Tokio panics if a runtime is shut down with a blocking wait inside an async executor
    /// without a Tokio task ID, such as a top-level `Handle::block_on` call. Calls from Tokio
    /// tasks instead return `Err(self)`.
    pub fn shutdown_blocking(self) -> Result<(), Self> {
        self.kit.shutdown_blocking().map_err(Self::new)
    }
}

/// What every entry point says when it cannot find a runtime to work with.
///
/// The ones returning an `io::Result` — `register` and `tcp_connect_addr` — report it, the rest
/// panic with it, but none of them may leave the caller with tokio's own "there is no reactor
/// running" thrown from somewhere further in, which says nothing about how to fix it.
const NO_RUNTIME: &str = "no tokio runtime: use Runtime::tokio() or Runtime::tokio_with_handle()";

/// The [`RuntimeKit`] implementation backed by the tokio async runtime
#[derive(Default, Clone, Debug)]
pub struct Tokio {
    handle: Option<Handle>,
    runtime: Option<Arc<OwnedRuntime>>,
}

/// Shut down the owned runtime without blocking when its last owner is dropped, wherever that is.
///
/// Tokio panics when a runtime is dropped the plain way from an async worker, which can happen
/// when a cloned `Tokio` is moved into one of its own tasks, and anywhere else a plain drop waits
/// for the runtime's blocking tasks for as long as they take. Keeping this guard inside the `Arc`
/// also covers replacing an owned runtime with `with_runtime`. Waiting is what
/// [`Tokio::shutdown_blocking`] is for.
#[derive(Debug)]
struct OwnedRuntime(Option<TokioRT>);

impl OwnedRuntime {
    fn get(&self) -> &TokioRT {
        self.0
            .as_ref()
            .expect("owned runtime is available until drop")
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

impl Tokio {
    pub(crate) fn shutdown_blocking(mut self) -> Result<(), Self> {
        // A blocking task belongs to its runtime's blocking pool. Waiting for that pool from
        // the task itself would deadlock, so reject all Tokio tasks conservatively.
        if self.runtime.is_some() && tokio::task::try_id().is_some() {
            return Err(self);
        }
        let Some(runtime) = self.runtime.take() else {
            return Ok(());
        };
        match Arc::try_unwrap(runtime) {
            Ok(mut runtime) => {
                drop(runtime.0.take());
                Ok(())
            }
            Err(runtime) => {
                self.runtime = Some(runtime);
                Err(self)
            }
        }
    }

    /// Bind to the tokio Runtime associated to this handle by default.
    ///
    /// A runtime given to [`with_runtime`](Self::with_runtime) wins over this one whichever order
    /// the two are called in: only the owned runtime can be driven by
    /// [`block_on`](crate::traits::Executor::block_on), so letting a handle override it would bind
    /// half the kit to one runtime and half to another.
    #[must_use]
    pub fn with_handle(mut self, handle: Handle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Bind to this tokio runtime by default.
    #[must_use]
    pub fn with_runtime(mut self, runtime: TokioRT) -> Self {
        let handle = runtime.handle().clone();
        self.runtime = Some(Arc::new(OwnedRuntime(Some(runtime))));
        self.with_handle(handle)
    }

    /// Bind to the current tokio Runtime by default.
    #[must_use]
    pub fn current() -> Self {
        Self::default().with_handle(Handle::current())
    }

    /// The runtime this kit is bound to, if any.
    ///
    /// Every entry point resolves through this so the kit cannot end up straddling two runtimes:
    /// `with_runtime` also records a handle, but `with_handle` may be called afterwards, and
    /// `block_on` can only drive the owned one.
    fn bound_handle(&self) -> Option<&Handle> {
        self.runtime
            .as_ref()
            .map(|r| r.get().handle())
            .or(self.handle.as_ref())
    }

    fn handle(&self) -> Option<Handle> {
        self.bound_handle()
            .cloned()
            .or_else(|| Handle::try_current().ok())
    }

    /// Enter the runtime this kit is bound to, if any.
    ///
    /// `None` is not a failure: an unbound kit runs on whichever runtime the caller is already in,
    /// and entering that one again would be a no-op. Whether there is one at all is a separate
    /// question, which [`has_runtime`](Self::has_runtime) answers.
    fn enter(&self) -> Option<EnterGuard<'_>> {
        self.bound_handle().map(Handle::enter)
    }

    /// Whether anything will be there to serve the call: our own runtime, or the caller's.
    fn has_runtime(&self) -> bool {
        self.bound_handle().is_some() || Handle::try_current().is_ok()
    }

    /// [`enter`](Self::enter), for the entry points which have nowhere to report a failure.
    ///
    /// `sleep` and `interval` capture their handle as they are constructed, so tokio would panic
    /// from inside them with a message which does not mention this crate. Fail with ours first.
    fn require_enter(&self) -> Option<EnterGuard<'_>> {
        assert!(self.has_runtime(), "{NO_RUNTIME}");
        self.enter()
    }

    fn require_handle(&self) -> Handle {
        self.handle().expect(NO_RUNTIME)
    }
}

impl RuntimeKit for Tokio {}

impl Executor for Tokio {
    type Task<T: Send + 'static> = TTask<T>;

    fn block_on<T, F: Future<Output = T>>(&self, f: F) -> T {
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.get().block_on(f)
        } else {
            // handle() already falls back to the ambient runtime, so there is nowhere left to
            // look once it comes back empty.
            self.require_handle().block_on(f)
        }
    }

    fn spawn<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        &self,
        f: F,
    ) -> Task<Self::Task<T>> {
        TTask(Some(self.require_handle().spawn(f))).into()
    }

    fn spawn_blocking<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(
        &self,
        f: F,
    ) -> Task<Self::Task<T>> {
        TTask(Some(self.require_handle().spawn_blocking(f))).into()
    }
}

impl Reactor for Tokio {
    type TcpStream = Compat<TcpStream>;
    type Sleep = Sleep;

    fn register<H: Read + Write + AsSysFd + Send + 'static>(
        &self,
        socket: H,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Send + Unpin + 'static> {
        // AsyncFd::new reaches for the current runtime and panics when there is none. We return an
        // io::Result, so answer the question ourselves rather than letting it unwind from in there.
        if !self.has_runtime() {
            return Err(io::Error::other(NO_RUNTIME));
        }
        let _enter = self.enter();
        #[cfg(unix)]
        {
            // Its replacement, AsyncFd::register, is unsafe: the descriptor must stay the same
            // open source while AsyncFd owns the socket, which the bounds on H do not promise.
            #[expect(deprecated)]
            let fd = tokio::io::unix::AsyncFd::new(socket)?;
            Ok(unix::AsyncFdWrapper(fd))
        }
        #[cfg(not(unix))]
        {
            let _ = socket;
            Err::<crate::util::DummyIO, _>(io::Error::other(
                "Registering FD on tokio reactor is only supported on unix",
            ))
        }
    }

    fn sleep(&self, dur: Duration) -> Self::Sleep {
        let _enter = self.require_enter();
        tokio::time::sleep(dur)
    }

    fn interval(&self, dur: Duration) -> impl Stream<Item = Instant> + Send + 'static {
        let _enter = self.require_enter();
        IntervalStream::new(tokio::time::interval(dur)).map(tokio::time::Instant::into_std)
    }

    fn tcp_connect_addr(
        &self,
        addr: SocketAddr,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send + 'static {
        // Unlike sleep and interval, which grab their handle as they are constructed, connecting
        // only touches the reactor once the future is polled, which can be from anywhere. Carry
        // the context along instead of entering it here, where it would be gone by then.
        //
        // Only the kit's own binding is resolved now, so the future binds to the kit's runtime
        // rather than to whichever one happens to poll it later. An unbound kit has nothing to
        // carry and falls back to the ambient runtime -- but that of its first poll, which is the
        // only moment there is one to find: deciding here would condemn a future built on a plain
        // thread even when it is later polled inside a perfectly good runtime.
        InTokioContext::new(self.bound_handle().cloned(), async move {
            let stream = TcpStream::connect(addr).await?;
            stream.set_nodelay(true)?;
            Ok(stream.compat())
        })
    }
}

/// Drives a future inside a given tokio context, so it may be polled from a foreign executor.
///
/// The guard is taken and released within each `poll` rather than held across await points: an
/// `EnterGuard` is not `Send`, and keeping one in the future's state would make the whole future
/// `!Send`.
///
/// Without a handle to start from, the first poll keeps the ambient one for the later polls, which
/// then do not depend on where they are made from. When there is none either, the future resolves
/// to the `NO_RUNTIME` error and the wrapped one is never polled.
///
/// The future is dropped within that context too: a caller that gives up on it, as a timeout
/// does, destroys it wherever it happens to be, and the destructors of what the future holds may
/// need the runtime as much as its polls do.
///
/// Only the handle is kept so a pending connection does not extend the owned runtime's lifetime
/// after the caller drops the kit. Polling it after shutdown may then fail to connect.
pub(super) struct InTokioContext<F: Future> {
    handle: Option<Handle>,
    // Boxed to get a stable address without hand-rolling a pin projection, as util::join does.
    // Only taken out to be dropped.
    fut: Option<Pin<Box<F>>>,
}

impl<F: Future> InTokioContext<F> {
    pub(super) fn new(handle: Option<Handle>, fut: F) -> Self {
        Self {
            handle,
            fut: Some(Box::pin(fut)),
        }
    }
}

impl<F: Future> Drop for InTokioContext<F> {
    fn drop(&mut self) {
        // Entering panics once the thread's tokio context is gone, which is the case while the
        // thread's locals are being destroyed: the future is then dropped as it is.
        let _enter = match Handle::try_current() {
            Err(error) if error.is_thread_local_destroyed() => None,
            _ => self.handle.as_ref().map(Handle::enter),
        };
        self.fut = None;
    }
}

impl<T, F: Future<Output = io::Result<T>>> Future for InTokioContext<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.handle.is_none() {
            // `sleep` and `interval` panic outright when there is no runtime to be found, but the
            // wrapped futures return an io::Result, so say so properly instead of letting the
            // caller trip over tokio's own "there is no reactor running" panic from inside one.
            let Ok(handle) = Handle::try_current() else {
                return Poll::Ready(Err(io::Error::other(NO_RUNTIME)));
            };
            this.handle = Some(handle);
        }
        let _enter = this.handle.as_ref().map(Handle::enter);
        this.fut
            .as_mut()
            .expect("the future is only taken out to be dropped")
            .as_mut()
            .poll(cx)
    }
}

mod task {
    use crate::util::TaskImpl;
    use async_trait::async_trait;
    use std::{
        future::Future,
        panic,
        pin::Pin,
        task::{Context, Poll},
    };

    /// A tokio task
    #[derive(Debug)]
    pub struct TTask<T: Send + 'static>(pub(super) Option<tokio::task::JoinHandle<T>>);

    #[async_trait]
    impl<T: Send + 'static> TaskImpl for TTask<T> {
        async fn cancel(&mut self) -> Option<T> {
            let task = self.0.take()?;
            task.abort();
            task.await.ok()
        }
    }

    impl<T: Send + 'static> Future for TTask<T> {
        type Output = T;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let task = self
                .0
                .as_mut()
                .expect("Task polled after it was canceled or completed");
            let res = match Pin::new(task).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(res) => res,
            };

            // Drop the handle now that it has completed: polling it again would trip tokio's own
            // "JoinHandle polled after completion" assertion.
            self.0 = None;

            match res {
                Ok(res) => Poll::Ready(res),
                // Our Output is T, so a failed task has no value to yield. Report it the way
                // async-task (and thus the smol and async-global-executor backends) already does
                // rather than stalling forever on a Pending nobody will ever wake.
                Err(err) if err.is_panic() => panic::resume_unwind(err.into_panic()),
                Err(err) => panic!("Task did not complete: {err}"),
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::util::interrupt::retry_interrupted;
    use futures_io::{AsyncRead, AsyncWrite};
    use std::{
        io::{IoSlice, IoSliceMut},
        pin::Pin,
        task::{Context, Poll, ready},
    };
    use tokio::io::unix::AsyncFd;

    pub(super) struct AsyncFdWrapper<H: Read + Write + AsSysFd>(pub(super) AsyncFd<H>);

    #[derive(Clone, Copy)]
    enum Direction {
        Read,
        Write,
    }

    impl<H: Read + Write + AsSysFd> AsyncFdWrapper<H> {
        /// Run `f` once the descriptor is ready for `direction`: again for as long as the handle
        /// reports `Interrupted`, and after the next event when it reports `WouldBlock`, which
        /// clears the readiness, or in the next poll on a direction Tokio reports as closed.
        fn poll_io<R>(
            &mut self,
            cx: &mut Context<'_>,
            direction: Direction,
            mut f: impl FnMut(&mut AsyncFd<H>) -> io::Result<R>,
        ) -> Poll<io::Result<R>> {
            loop {
                let ready = match direction {
                    Direction::Read => self.0.poll_read_ready_mut(cx),
                    Direction::Write => self.0.poll_write_ready_mut(cx),
                };
                let mut guard = ready!(ready)?;
                let closed = match direction {
                    Direction::Read => guard.ready().is_read_closed(),
                    Direction::Write => guard.ready().is_write_closed(),
                };
                if let Ok(result) = guard.try_io(|socket| retry_interrupted(|| f(socket))) {
                    return Poll::Ready(result);
                }
                if closed {
                    // Tokio never clears the closed state of a direction, so its readiness stays
                    // reported and there is no event to wait for: asking for it again within this
                    // poll would call the handle in a loop for as long as it has nothing to give.
                    // Yield to the executor instead.
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
            }
        }
    }

    impl<H: Read + Write + AsSysFd> Unpin for AsyncFdWrapper<H> {}

    impl<H: Read + Write + AsSysFd> AsyncRead for AsyncFdWrapper<H> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            self.poll_io(cx, Direction::Read, |socket| socket.get_mut().read(buf))
        }

        fn poll_read_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &mut [IoSliceMut<'_>],
        ) -> Poll<io::Result<usize>> {
            self.poll_io(cx, Direction::Read, |socket| {
                socket.get_mut().read_vectored(bufs)
            })
        }
    }

    impl<H: Read + Write + AsSysFd> AsyncWrite for AsyncFdWrapper<H> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.poll_io(cx, Direction::Write, |socket| socket.get_mut().write(buf))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            self.poll_io(cx, Direction::Write, |socket| {
                socket.get_mut().write_vectored(bufs)
            })
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_io(cx, Direction::Write, |socket| socket.get_mut().flush())
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<futures_io::Result<()>> {
            self.poll_flush(cx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_traits() {
        use crate::util::test::*;
        let runtime = Runtime::tokio().unwrap();
        assert_send(&runtime);
        assert_sync(&runtime);
        assert_clone(&runtime);
    }

    // A failed task used to resolve to a Pending nobody would ever wake, hanging the caller
    // forever. Both of these must now come back, panicking, in bounded time.
    #[test]
    fn panicking_task_does_not_hang() {
        let res = crate::util::test::with_timeout(|| {
            let runtime = Runtime::tokio().unwrap();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(runtime.spawn(async { panic!("boom") }))
            }))
        });
        // Down to the payload: asserting only that something panicked would also pass if the
        // panic were a fresh one of our own rather than the task's, resumed.
        assert_eq!(
            res.expect_err("task panic").downcast_ref::<&str>(),
            Some(&"boom")
        );
    }

    #[test]
    fn last_owned_runtime_can_be_dropped_from_its_worker() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let runtime = Runtime::tokio().unwrap();
        let last_owner = runtime.clone();

        // Keep the worker inside its task until the caller has dropped its own reference, so
        // this worker really is the last owner when it releases the runtime.
        drop(runtime.spawn(async move {
            release_rx.recv().unwrap();
            let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(last_owner);
            }));
            done_tx.send(dropped.is_ok()).unwrap();
        }));
        drop(runtime);
        release_tx.send(()).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }

    // Dropping the last owner starts the shutdown and returns, on a plain thread like anywhere
    // else. The blocking task it leaves behind still runs to completion.
    #[test]
    fn last_owner_drop_does_not_wait_for_blocking_tasks() {
        let runtime = Runtime::tokio().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        drop(runtime.spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            done_tx.send(()).unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // The task is only released once the drop has returned.
        crate::util::test::with_timeout(move || drop(runtime));
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn explicit_shutdown_waits_with_a_foreign_handle_entered() {
        let runtime = Runtime::tokio().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        drop(runtime.spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            done_tx.send(()).unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (shutdown_started_tx, shutdown_started_rx) = std::sync::mpsc::channel();
        let (shutdown_done_tx, shutdown_done_rx) = std::sync::mpsc::channel();
        let shutdown_thread = std::thread::spawn(move || {
            let ambient = TokioRT::new().unwrap();
            let _enter = ambient.enter();
            shutdown_started_tx.send(()).unwrap();
            runtime.shutdown_blocking().unwrap();
            shutdown_done_tx.send(()).unwrap();
        });
        shutdown_started_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let premature = shutdown_done_rx.recv_timeout(Duration::from_millis(100));
        release_tx.send(()).unwrap();
        assert!(matches!(
            premature,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        shutdown_done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        shutdown_thread.join().unwrap();
        assert!(done_rx.try_recv().is_ok());
    }

    #[test]
    fn explicit_shutdown_refuses_its_own_blocking_task() {
        let runtime = Runtime::tokio().unwrap();
        let last_owner = runtime.clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();

        drop(runtime.spawn_blocking(move || {
            release_rx.recv().unwrap();
            result_tx.send(last_owner.shutdown_blocking()).unwrap();
        }));
        drop(runtime);
        release_tx.send(()).unwrap();
        let runtime = result_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        runtime.shutdown_blocking().unwrap();
    }

    #[test]
    fn explicit_shutdown_requires_last_owner() {
        let runtime = Runtime::tokio().unwrap();
        let other_owner = runtime.clone();
        let runtime = runtime.shutdown_blocking().unwrap_err();
        drop(other_owner);
        runtime.shutdown_blocking().unwrap();
    }

    // The returned future must carry its tokio context with it: RuntimeParts pairs this reactor
    // with a foreign executor, which polls it with no tokio runtime in scope.
    #[test]
    fn tcp_connect_addr_polled_off_runtime() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // The runtime has to outlive the connect: the stream it hands back stays registered on it.
        let (_runtime, mut stream) = crate::util::test::with_timeout(move || {
            let runtime = Runtime::tokio().unwrap();
            let connect = runtime.tcp_connect_addr(addr);
            let stream = crate::util::simple_block_on(connect).expect("connect");
            (runtime, stream)
        });

        // The listener never leaves this thread, so it is released however the test ends. Handing
        // it to a helper to accept on would strand that helper on the very failure we guard here,
        // holding its port for the rest of the binary.
        let (mut socket, _) = listener.accept().expect("accept");
        Write::write_all(&mut socket, b"hello").expect("write");

        // Connecting is only half the property. The per-poll EnterGuard is long gone by now, and
        // the stream we were handed still has to be usable off the runtime -- that is what makes
        // entering per poll, rather than holding a guard across awaits, a safe design.
        let read = crate::util::test::with_timeout(move || {
            let mut buf = [0_u8; 5];
            let mut read = 0;
            crate::util::simple_block_on(std::future::poll_fn(|cx| {
                while read < buf.len() {
                    match Pin::new(&mut stream).poll_read(cx, &mut buf[read..]) {
                        Poll::Ready(Ok(0)) => break,
                        Poll::Ready(Ok(n)) => read += n,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Poll::Ready(Ok(buf))
            }))
            .expect("read")
        });
        assert_eq!(&read, b"hello");
    }

    // with_runtime records a handle too, so a kit handed each in turn used to resolve connect
    // through one runtime and its timers and registrations through the other.
    #[test]
    fn one_kit_binds_everything_to_the_same_runtime() {
        let other = TokioRT::new().unwrap();
        let runtime = Runtime::new(
            Tokio::default()
                .with_runtime(TokioRT::new().unwrap())
                .with_handle(other.handle().clone()),
        );
        // Nothing may be left pointing at `other` once it is gone.
        drop(other);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::thread::spawn(move || listener.accept().map(|_| ()));
        runtime.block_on(async { runtime.tcp_connect_addr(addr).await.expect("connect") });
        accepted.join().expect("accept thread").expect("accept");
    }

    // The connect path returns an io::Result, so a missing runtime is reportable rather than a
    // panic thrown from inside tokio once someone gets around to polling the future.
    #[test]
    fn tcp_connect_addr_without_a_runtime_reports_an_error() {
        let runtime = Runtime::new(Tokio::default());
        let addr = "127.0.0.1:1".parse().unwrap();
        let Err(err) = crate::util::simple_block_on(runtime.tcp_connect_addr(addr)) else {
            panic!("connect succeeded without a runtime");
        };
        assert!(err.to_string().contains("no tokio runtime"), "{err}");
    }

    // The mirror image of the test above: an unbound kit has no runtime of its own to carry, so
    // the ambient one has to be looked for when the future is polled rather than when it is
    // built. Resolving it eagerly condemns this future on the spot, on a thread which never had a
    // runtime to offer, even though the one polling it does.
    #[test]
    fn tcp_connect_addr_built_off_runtime_uses_the_one_polling_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::thread::spawn(move || listener.accept().map(|_| ()));

        // Built here, with nothing in scope, and polled by a runtime it knows nothing about.
        let connect = Runtime::new(Tokio::default()).tcp_connect_addr(addr);
        TokioRT::new()
            .unwrap()
            .block_on(connect)
            .expect("connect polled inside a runtime");
        accepted.join().expect("accept thread").expect("accept");
    }

    // An unbound kit's future is bound by its first poll: a later one made with no runtime in
    // scope still runs within that runtime.
    #[test]
    fn unbound_context_keeps_the_runtime_of_its_first_poll() {
        let mut polled = false;
        let mut fut = InTokioContext::new(
            None,
            std::future::poll_fn(move |_| match std::mem::replace(&mut polled, true) {
                false => Poll::Pending,
                true => Poll::Ready(Ok(crate::util::inside_tokio())),
            }),
        );
        let runtime = TokioRT::new().unwrap();
        let first = runtime.block_on(std::future::poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut fut).poll(cx))
        }));
        assert!(first.is_pending());
        assert!(crate::util::simple_block_on(fut).unwrap());
    }

    // The wrapped future is destroyed within the runtime it is polled in, wherever it is dropped:
    // what it holds may need that runtime in its destructor.
    #[test]
    fn context_is_entered_to_drop_the_future() {
        struct RecordsContext(std::sync::mpsc::Sender<bool>);

        impl Drop for RecordsContext {
            fn drop(&mut self) {
                self.0.send(crate::util::inside_tokio()).unwrap();
            }
        }

        let runtime = TokioRT::new().unwrap();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let hold = |record: RecordsContext| async move {
            let _record = record;
            std::future::pending::<io::Result<()>>().await
        };

        // Bound to a runtime, and dropped before its first poll.
        let bound = InTokioContext::new(
            Some(runtime.handle().clone()),
            hold(RecordsContext(dropped_tx.clone())),
        );
        drop(bound);
        assert!(dropped_rx.recv().unwrap());

        // Bound by its first poll, and dropped while pending.
        let mut unbound = InTokioContext::new(None, hold(RecordsContext(dropped_tx)));
        let first = runtime.block_on(std::future::poll_fn(|cx| {
            Poll::Ready(Pin::new(&mut unbound).poll(cx))
        }));
        assert!(first.is_pending());
        assert!(!crate::util::inside_tokio());
        drop(unbound);
        assert!(dropped_rx.recv().unwrap());
    }

    // register hands back an io::Result too, so it owes the caller the same answer connect gives
    // rather than tokio's panic from inside AsyncFd::new.
    #[test]
    #[cfg(unix)]
    fn register_without_a_runtime_reports_an_error() {
        let runtime = Runtime::new(Tokio::default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let Err(err) = runtime.register(socket) else {
            panic!("register succeeded without a runtime");
        };
        assert!(err.to_string().contains("no tokio runtime"), "{err}");
    }

    #[test]
    #[cfg(unix)]
    fn registered_stream_retries_interrupted_io() {
        crate::util::interrupt::test::interrupted_io_contract(|| Runtime::tokio().unwrap());
    }

    // Tokio keeps reporting the readiness of a direction once it is closed. A handle answering
    // `WouldBlock` there has to be left for a later poll, not asked again within the same one.
    #[test]
    #[cfg(unix)]
    fn registered_stream_does_not_spin_on_a_closed_direction() {
        use std::{
            future::poll_fn,
            os::unix::{
                io::{AsFd, AsRawFd, BorrowedFd, RawFd},
                net::UnixStream,
            },
            sync::atomic::{AtomicUsize, Ordering},
        };

        /// A socket whose first reads report `WouldBlock` whatever it holds, as a handle with
        /// buffers of its own does while it has something else to complete first.
        struct Reluctant {
            socket: UnixStream,
            refusals: usize,
            reads: Arc<AtomicUsize>,
        }

        impl Read for Reluctant {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                if self.refusals > 0 {
                    self.refusals -= 1;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.socket.read(buf)
            }
        }

        impl Write for Reluctant {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.socket.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.socket.flush()
            }
        }

        impl AsFd for Reluctant {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.socket.as_fd()
            }
        }

        impl AsRawFd for Reluctant {
            fn as_raw_fd(&self) -> RawFd {
                self.socket.as_raw_fd()
            }
        }

        let (socket, peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        // The peer is gone, so the read direction is closed for good.
        drop(peer);

        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let read = crate::util::test::with_timeout(move || {
            let runtime = Runtime::tokio().unwrap();
            let socket = Reluctant {
                socket,
                refusals: 3,
                reads: counted.clone(),
            };
            let mut stream = runtime.register(socket).expect("register");
            runtime.block_on(poll_fn(|cx| {
                let before = counted.load(Ordering::SeqCst);
                let read = Pin::new(&mut stream).poll_read(cx, &mut [0_u8; 1]);
                let asked = counted.load(Ordering::SeqCst) - before;
                assert!(asked <= 1, "the handle was asked {asked} times in one poll");
                read
            }))
        });
        assert_eq!(read.expect("read"), 0);
        assert_eq!(reads.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn panicking_blocking_task_does_not_hang() {
        let res = crate::util::test::with_timeout(|| {
            let runtime = Runtime::tokio().unwrap();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(runtime.spawn_blocking(|| -> u32 { panic!("boom") }))
            }))
        });
        assert_eq!(
            res.expect_err("task panic").downcast_ref::<&str>(),
            Some(&"boom")
        );
    }
}
