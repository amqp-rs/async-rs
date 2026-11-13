//! A collection of traits to define a common interface across reactors

use crate::{sys::AsSysFd, traits::AsyncToSocketAddrs, util::race};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use std::{
    io::{self, Read, Write},
    net::SocketAddr,
    ops::Deref,
    time::{Duration, Instant},
};

/// A common interface for performing actions on a reactor
///
/// [`tcp_connect`](Self::tcp_connect) and
/// [`tcp_connect_with_timeouts`](Self::tcp_connect_with_timeouts) are provided, built on the
/// other methods, and are not meant to be overridden. A reactor that wraps another one, such as
/// [`Runtime`](crate::Runtime), [`RuntimeParts`](crate::util::RuntimeParts) or a pointer to a
/// reactor, forwards the other methods only: it runs the provided address loop over the wrapped
/// reactor's [`tcp_connect_addr`](Self::tcp_connect_addr), so an override of either method is
/// bypassed as soon as its reactor is wrapped. Customise connections in `tcp_connect_addr`.
pub trait Reactor {
    /// The type representing a TCP stream (after tcp_connect) for this reactor
    type TcpStream: AsyncRead + AsyncWrite + Send + Unpin + 'static;

    /// A future that completes after a requested duration has elapsed (see [`Reactor::sleep`])
    type Sleep: Future + Send + 'static;

    /// Register a synchronous handle, returning an asynchronous one
    ///
    /// Whether the handle has to be in non-blocking mode already depends on the reactor: the
    /// `async-io` based ones set it themselves, while the tokio one requires the caller to have
    /// done so. Nothing checks, and getting it wrong is quiet: on a readiness notification that
    /// does not pan out, or a write into a full send buffer, the read or write syscall blocks the
    /// executor thread instead of reporting `WouldBlock`, stalling every task on it with no error
    /// to go on. Set it yourself to stay portable across reactors.
    ///
    /// Every reactor repeats a read, write or flush for as long as the handle reports
    /// `Interrupted`, which futures-io forbids handing to an async caller.
    fn register<H: Read + Write + AsSysFd + Send + 'static>(
        &self,
        socket: H,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Send + Unpin + 'static>
    where
        Self: Sized;

    /// Sleep for the given duration
    fn sleep(&self, dur: Duration) -> Self::Sleep
    where
        Self: Sized;

    /// Stream that yields immediately, then at every given interval
    ///
    /// The noop reactor never yields an item.
    fn interval(&self, dur: Duration) -> impl Stream<Item = Instant> + Send + 'static
    where
        Self: Sized;

    /// Create a TcpStream by connecting to a remote host
    ///
    /// Each resolved address is tried in turn, without any time limit; see
    /// [`tcp_connect_with_timeouts`](Self::tcp_connect_with_timeouts) to bound the attempts.
    ///
    /// Wrappers do not forward this method to the reactor they wrap: do not override it.
    fn tcp_connect<A: AsyncToSocketAddrs + Send>(
        &self,
        addrs: A,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send
    where
        Self: Sync + Sized,
    {
        self.tcp_connect_with_timeouts(addrs, None, None)
    }

    /// Create a TcpStream by connecting to a remote host, with a limit for each resolved address
    /// and a total deadline.
    ///
    /// Each address is tried in turn for at most `per_attempt`. The `total` deadline starts when
    /// the returned future is first polled and also covers address resolution: resolution gets at
    /// most `total`, an attempt gets at most the time left before the deadline, and none starts
    /// after it, so a later address still gets its turn when an earlier one drops connection
    /// attempts. `None` means no limit; with both set to `None` this is
    /// [`tcp_connect`](Self::tcp_connect).
    ///
    /// # Errors
    ///
    /// - A zero duration returns `InvalidInput` without resolving anything.
    /// - A resolution failure is returned as is, and a resolution cut off by the deadline returns
    ///   `TimedOut`.
    /// - Once every address has been tried, or the deadline leaves no time for the next one, the
    ///   last attempt's error is returned. An attempt cut off by either limit fails with
    ///   `TimedOut`, which replaces the error of an earlier attempt.
    /// - If the deadline leaves no time for a first attempt, the error is `TimedOut`.
    /// - Resolving to no address at all returns `AddrNotAvailable`.
    ///
    /// # Timers and cancellation
    ///
    /// Limits are enforced with [`sleep`](Self::sleep) timers, created while the returned future
    /// is polled, and only for a resolution or attempt that has a limit and is still pending after
    /// its first poll. Nothing is spawned: a resolution or attempt that exceeds its limit is
    /// dropped at once, as is the one in progress when the returned future is dropped.
    ///
    /// A Tokio reactor used with a limit therefore needs its time driver enabled. Without any
    /// Tokio runtime, a connection attempt fails on its first poll, before any timer is needed,
    /// so the error is the one [`tcp_connect`](Self::tcp_connect) reports as long as resolution
    /// completes on its first poll, as it does for socket addresses. A resolution that is still
    /// pending after its first poll, such as a DNS lookup, needs a timer if `total` is set, and
    /// the Tokio reactor's [`sleep`](Self::sleep) panics without a runtime.
    ///
    /// The noop reactor completes sleeps immediately, so with a limit set, a resolution that is
    /// not ready on its first poll times out at once.
    ///
    /// Wrappers do not forward this method to the reactor they wrap: do not override it.
    fn tcp_connect_with_timeouts<A: AsyncToSocketAddrs + Send>(
        &self,
        addrs: A,
        per_attempt: Option<Duration>,
        total: Option<Duration>,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send
    where
        Self: Sync + Sized,
    {
        async move {
            if [per_attempt, total].contains(&Some(Duration::ZERO)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "connection timeouts must not be zero",
                ));
            }
            // A deadline too far away to represent cannot be reached.
            let deadline = total.and_then(|total| Instant::now().checked_add(total));
            let mut err = None;
            for addr in within(self, deadline.and(total), addrs.to_socket_addrs()).await? {
                let limit = match deadline {
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Err(err.unwrap_or_else(|| io::ErrorKind::TimedOut.into()));
                        }
                        Some(per_attempt.map_or(remaining, |limit| limit.min(remaining)))
                    }
                    None => per_attempt,
                };
                match within(self, limit, self.tcp_connect_addr(addr)).await {
                    Ok(stream) => return Ok(stream),
                    Err(error) => err = Some(error),
                }
            }
            Err(err.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::AddrNotAvailable, "couldn't resolve host")
            }))
        }
    }

    /// Create a TcpStream by connecting to a specific pre-resolved address
    fn tcp_connect_addr(
        &self,
        addr: SocketAddr,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send + 'static
    where
        Self: Sized;
}

/// Await a fallible future, failing with `TimedOut` if it takes longer than `limit`.
///
/// The timer is created once `future` has been polled without completing, so a future that
/// fails on its first poll for want of a runtime reports that before any timer needs one.
async fn within<R: Reactor + Sync, T>(
    reactor: &R,
    limit: Option<Duration>,
    future: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    let Some(limit) = limit else {
        return future.await;
    };
    race(future, async {
        reactor.sleep(limit).await;
        Err(io::ErrorKind::TimedOut.into())
    })
    .await
}

impl<R: Deref> Reactor for R
where
    R::Target: Reactor + Sized,
{
    type TcpStream = <<R as Deref>::Target as Reactor>::TcpStream;
    type Sleep = <<R as Deref>::Target as Reactor>::Sleep;

    fn register<H: Read + Write + AsSysFd + Send + 'static>(
        &self,
        socket: H,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Send + Unpin + 'static> {
        self.deref().register(socket)
    }

    fn sleep(&self, dur: Duration) -> Self::Sleep {
        self.deref().sleep(dur)
    }

    fn interval(&self, dur: Duration) -> impl Stream<Item = Instant> + Send + 'static {
        self.deref().interval(dur)
    }

    fn tcp_connect_addr(
        &self,
        addr: SocketAddr,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send + 'static {
        self.deref().tcp_connect_addr(addr)
    }
}
