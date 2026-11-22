#![allow(clippy::manual_async_fn)]

use async_rs::{
    Noop,
    traits::{AsyncToSocketAddrs, Executor, Reactor},
    util::{race, timeout},
};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use std::os::unix::io::{AsFd as AsSysHandle, AsRawFd as AsRawSysHandle};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket as AsRawSysHandle, AsSocket as AsSysHandle};
use std::{
    future,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    pin::Pin,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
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

/// Scripted address whose connection attempt never completes.
const STUCK: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 1);
/// Scripted address whose connection attempt is refused at once.
const REFUSED: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)), 1);
/// Scripted address whose connection attempt is refused after blocking for [`SLOW`].
const SLOW_REFUSED: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3)), 1);
/// Scripted address whose connection attempt gives, at once, the stream a test connected
/// beforehand: a real connection could miss a limit as short as [`SHORT`] on a busy machine.
const CONNECTED: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4)), 1);
const SLOW: Duration = Duration::from_millis(100);
const SHORT: Duration = Duration::from_millis(20);
const LONG: Duration = Duration::from_secs(60);

/// A reactor whose connection attempts to the scripted addresses never touch the network, so
/// their outcome and timing are fixed. Any other address, timers included, goes to `inner`.
struct Scripted<'a, R: Reactor> {
    inner: &'a R,
    attempts: Mutex<Vec<SocketAddr>>,
    sleeps: AtomicUsize,
    connected: Mutex<Option<R::TcpStream>>,
}

impl<'a, R: Reactor> Scripted<'a, R> {
    fn new(inner: &'a R) -> Self {
        Self {
            inner,
            attempts: Mutex::default(),
            sleeps: AtomicUsize::new(0),
            connected: Mutex::default(),
        }
    }

    /// Hand over the stream the next attempt on [`CONNECTED`] gives.
    fn connected(&self, stream: R::TcpStream) {
        *self.connected.lock().unwrap() = Some(stream);
    }

    fn attempts(&self) -> Vec<SocketAddr> {
        std::mem::take(&mut self.attempts.lock().unwrap())
    }
}

impl<R: Reactor> Reactor for Scripted<'_, R> {
    type TcpStream = R::TcpStream;
    type Sleep = R::Sleep;

    // The bound of `Reactor::register`, spelled with the platform traits it stands for.
    fn register<H: Read + Write + AsSysHandle + AsRawSysHandle + Send + 'static>(
        &self,
        socket: H,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Send + Unpin + 'static> {
        self.inner.register(socket)
    }

    fn sleep(&self, dur: Duration) -> Self::Sleep {
        self.sleeps.fetch_add(1, Ordering::SeqCst);
        self.inner.sleep(dur)
    }

    fn interval(&self, dur: Duration) -> impl Stream<Item = Instant> + Send + 'static {
        self.inner.interval(dur)
    }

    fn tcp_connect_addr(
        &self,
        addr: SocketAddr,
    ) -> impl Future<Output = io::Result<Self::TcpStream>> + Send + 'static {
        self.attempts.lock().unwrap().push(addr);
        let refused = || Err(io::ErrorKind::ConnectionRefused.into());
        let attempt: Pin<Box<dyn Future<Output = _> + Send>> = if addr == STUCK {
            Box::pin(future::pending())
        } else if addr == REFUSED {
            Box::pin(async move { refused() })
        } else if addr == CONNECTED {
            let stream = self.connected.lock().unwrap().take();
            Box::pin(async move { stream.ok_or_else(|| io::ErrorKind::NotConnected.into()) })
        } else if addr == SLOW_REFUSED {
            Box::pin(async move {
                std::thread::sleep(SLOW);
                refused()
            })
        } else {
            Box::pin(self.inner.tcp_connect_addr(addr))
        };
        attempt
    }
}

/// Addresses whose resolution blocks for `delay` on its first poll, then never completes if
/// `addrs` is `None`.
struct SlowResolution {
    delay: Duration,
    addrs: Option<Vec<SocketAddr>>,
}

impl AsyncToSocketAddrs for SlowResolution {
    fn to_socket_addrs(
        self,
    ) -> impl Future<Output = io::Result<impl Iterator<Item = SocketAddr> + Send + 'static>>
    + Send
    + 'static {
        async move {
            std::thread::sleep(self.delay);
            match self.addrs {
                Some(addrs) => Ok(addrs.into_iter()),
                None => future::pending().await,
            }
        }
    }
}

fn kind<T>(result: io::Result<T>) -> io::ErrorKind {
    match result {
        Ok(_) => panic!("connection succeeded"),
        Err(error) => error.kind(),
    }
}

/// The rules of `tcp_connect_with_timeouts` that hold on every reactor, `Noop` included: none of
/// them needs a timer to wait.
fn connect_contract<R: Executor + Reactor + Sync>(runtime: &R) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listener = listener.local_addr().unwrap();
    let reactor = Scripted::new(runtime);
    let connect = |addrs: Vec<SocketAddr>, per_attempt, total| {
        let result = runtime.block_on(reactor.tcp_connect_with_timeouts(addrs, per_attempt, total));
        (result, reactor.attempts())
    };

    // Without limits, the outcome is that of `tcp_connect` and no timer is created.
    for addrs in [
        vec![listener],
        vec![REFUSED, listener],
        vec![REFUSED],
        vec![],
    ] {
        let plain = runtime.block_on(reactor.tcp_connect(addrs.clone()));
        let plain_attempts = reactor.attempts();
        let (unlimited, attempts) = connect(addrs, None, None);
        assert_eq!(attempts, plain_attempts);
        match (plain, unlimited) {
            (Ok(_), Ok(_)) => {}
            (Err(plain), Err(unlimited)) => assert_eq!(plain.kind(), unlimited.kind()),
            _ => panic!("limitless connection differs from tcp_connect"),
        }
    }
    assert_eq!(
        kind(connect(vec![REFUSED], None, None).0),
        io::ErrorKind::ConnectionRefused
    );
    assert_eq!(
        kind(connect(vec![], None, None).0),
        io::ErrorKind::AddrNotAvailable
    );
    assert_eq!(reactor.sleeps.load(Ordering::SeqCst), 0);

    // Zero limits are rejected before anything is resolved.
    for (per_attempt, total) in [
        (Some(Duration::ZERO), None),
        (None, Some(Duration::ZERO)),
        (Some(Duration::ZERO), Some(LONG)),
        (Some(LONG), Some(Duration::ZERO)),
    ] {
        let (result, attempts) = connect(vec![listener], per_attempt, total);
        assert_eq!(kind(result), io::ErrorKind::InvalidInput);
        assert!(attempts.is_empty());
    }

    // A reachable address connects within the limits, each of them alone or both together.
    for (per_attempt, total) in [
        (Some(LONG), None),
        (None, Some(LONG)),
        (Some(LONG), Some(LONG)),
        (Some(Duration::MAX), Some(Duration::MAX)),
    ] {
        let (result, attempts) = connect(vec![REFUSED, listener], per_attempt, total);
        assert!(result.is_ok());
        assert_eq!(attempts, [REFUSED, listener]);
    }
    assert_eq!(
        kind(connect(vec![], Some(LONG), Some(LONG)).0),
        io::ErrorKind::AddrNotAvailable
    );

    // An attempt that outlasts the per-attempt limit is abandoned for the next address.
    for total in [None, Some(LONG)] {
        reactor.connected(
            runtime
                .block_on(runtime.tcp_connect_addr(listener))
                .unwrap(),
        );
        let (result, attempts) = connect(vec![STUCK, CONNECTED], Some(SHORT), total);
        assert!(result.is_ok());
        assert_eq!(attempts, [STUCK, CONNECTED]);
    }

    // The last attempt's error is returned, whether it failed or timed out.
    let (result, attempts) = connect(vec![STUCK, REFUSED], Some(SHORT), None);
    assert_eq!(kind(result), io::ErrorKind::ConnectionRefused);
    assert_eq!(attempts, [STUCK, REFUSED]);
    let (result, attempts) = connect(vec![REFUSED, STUCK], Some(SHORT), Some(LONG));
    assert_eq!(kind(result), io::ErrorKind::TimedOut);
    assert_eq!(attempts, [REFUSED, STUCK]);

    // No attempt starts after the deadline, and the error of the last one made is kept.
    let (result, attempts) = connect(vec![SLOW_REFUSED, listener], Some(LONG), Some(SHORT));
    assert_eq!(kind(result), io::ErrorKind::ConnectionRefused);
    assert_eq!(attempts, [SLOW_REFUSED]);

    // A resolution that uses up the deadline leaves no attempt to report.
    let spent = SlowResolution {
        delay: SLOW,
        addrs: Some(vec![listener]),
    };
    let result = runtime.block_on(reactor.tcp_connect_with_timeouts(spent, None, Some(SHORT)));
    assert_eq!(kind(result), io::ErrorKind::TimedOut);
    assert!(reactor.attempts().is_empty());

    // The deadline covers a resolution that never completes.
    let never = SlowResolution {
        delay: Duration::ZERO,
        addrs: None,
    };
    let result =
        runtime.block_on(reactor.tcp_connect_with_timeouts(never, Some(LONG), Some(SHORT)));
    assert_eq!(kind(result), io::ErrorKind::TimedOut);
    assert!(reactor.attempts().is_empty());
}

#[test]
fn noop_connect_contract() {
    connect_contract(&Noop);
}

#[test]
fn bounded_connect_is_send() {
    fn assert_send<T: Send>(_t: &T) {}

    assert_send(&Noop.tcp_connect_with_timeouts(STUCK, Some(SHORT), Some(LONG)));
}

#[cfg(any(feature = "tokio", feature = "smol", feature = "async-io"))]
mod active {
    use super::*;

    fn timeout_contract<R: Executor + Reactor>(runtime: &R) {
        assert_eq!(
            runtime
                .block_on(timeout(runtime, LONG, async { 1 }))
                .unwrap(),
            1
        );

        // The future's own result is kept as the inner layer.
        let nested = runtime.block_on(timeout(runtime, LONG, async {
            Err::<(), _>(io::Error::other("inner"))
        }));
        assert_eq!(nested.unwrap().unwrap_err().kind(), io::ErrorKind::Other);

        // A future that needs several polls completes within its limit.
        let slept = runtime.block_on(timeout(runtime, LONG, async {
            runtime.sleep(SHORT).await;
            2
        }));
        assert_eq!(slept.unwrap(), 2);

        let dropped = AtomicBool::new(false);
        let start = Instant::now();
        let mut bounded = Box::pin(async {
            let result = timeout(runtime, SHORT, Stuck(&dropped)).await;
            // The future is dropped before the timeout is reported.
            assert!(dropped.load(Ordering::SeqCst));
            result
        });
        let error = runtime.block_on(&mut bounded).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= SHORT);

        // A future that is ready on its first poll wins against an elapsed deadline.
        let late = timeout(runtime, Duration::from_millis(1), async { 3 });
        std::thread::sleep(SHORT);
        assert_eq!(runtime.block_on(late).unwrap(), 3);
    }

    /// What only a reactor with real timers shows: limits are waited for, not skipped.
    fn connect_timing_contract<R: Executor + Reactor + Sync>(runtime: &R) {
        let reactor = Scripted::new(runtime);

        let start = Instant::now();
        let result = runtime.block_on(reactor.tcp_connect_with_timeouts(
            vec![STUCK, STUCK],
            Some(SHORT),
            None,
        ));
        assert_eq!(kind(result), io::ErrorKind::TimedOut);
        assert_eq!(reactor.attempts(), [STUCK, STUCK]);
        assert!(start.elapsed() >= SHORT * 2);

        // The deadline caps an attempt whose own limit is longer, and ends the address loop.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        let result = runtime.block_on(reactor.tcp_connect_with_timeouts(
            vec![STUCK, listener.local_addr().unwrap()],
            Some(LONG),
            Some(SHORT),
        ));
        assert_eq!(kind(result), io::ErrorKind::TimedOut);
        assert_eq!(reactor.attempts(), [STUCK]);
        assert!(start.elapsed() >= SHORT);

        // An attempt that needs several polls succeeds within its limits.
        let addrs = SlowResolution {
            delay: Duration::ZERO,
            addrs: Some(vec![listener.local_addr().unwrap()]),
        };
        let delayed = async {
            runtime.sleep(SHORT).await;
            runtime
                .tcp_connect_with_timeouts(addrs, Some(LONG), Some(LONG))
                .await
        };
        runtime.block_on(delayed).unwrap();
        listener.accept().unwrap();
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_timeout_contract() {
        timeout_contract(&async_rs::Runtime::tokio().unwrap());
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn tokio_connect_contract() {
        connect_contract(&async_rs::Runtime::tokio().unwrap());
        connect_timing_contract(&async_rs::Runtime::tokio().unwrap());
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn unbound_tokio_reactor_creates_timers_when_polled() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let reactor = async_rs::Tokio::default();
        // Built on a plain thread: the limits need a Tokio context only once polled.
        let connect = reactor.tcp_connect_with_timeouts(
            listener.local_addr().unwrap(),
            Some(LONG),
            Some(LONG),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(connect).unwrap();
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn unbound_tokio_reactor_without_a_runtime_fails_with_limits_too() {
        let reactor = async_rs::Tokio::default();
        for limit in [None, Some(LONG)] {
            let Err(error) = Noop.block_on(reactor.tcp_connect_with_timeouts(STUCK, limit, limit))
            else {
                panic!("connection succeeded without a Tokio runtime");
            };
            assert!(error.to_string().contains("no tokio runtime"), "{error}");
        }
    }

    #[cfg(all(feature = "tokio", feature = "smol"))]
    #[test]
    fn composed_tokio_reactor_bounds_connections_on_a_foreign_executor() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener = listener.local_addr().unwrap();
        let tokio =
            async_rs::Tokio::default().with_runtime(tokio::runtime::Runtime::new().unwrap());
        let reactor = Scripted::new(&tokio);

        // The connection itself is made without a limit, and its stream handed to the attempt
        // that follows the one cut off.
        reactor.connected(
            async_rs::Smol
                .block_on(tokio.tcp_connect_addr(listener))
                .unwrap(),
        );
        let connect =
            reactor.tcp_connect_with_timeouts(vec![STUCK, CONNECTED], Some(SHORT), Some(LONG));
        async_rs::Smol.block_on(connect).unwrap();
        assert_eq!(reactor.attempts(), [STUCK, CONNECTED]);

        let connect = reactor.tcp_connect_with_timeouts(vec![STUCK], Some(LONG), Some(SHORT));
        assert_eq!(
            kind(async_rs::Smol.block_on(connect)),
            io::ErrorKind::TimedOut
        );
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_timeout_contract() {
        timeout_contract(&async_rs::Runtime::smol());
    }

    #[cfg(feature = "smol")]
    #[test]
    fn smol_connect_contract() {
        connect_contract(&async_rs::Runtime::smol());
        connect_timing_contract(&async_rs::Runtime::smol());
    }

    #[cfg(all(feature = "async-global-executor", feature = "async-io"))]
    #[test]
    fn async_global_executor_timeout_contract() {
        timeout_contract(&async_rs::Runtime::async_global_executor());
    }

    #[cfg(all(feature = "async-global-executor", feature = "async-io"))]
    #[test]
    fn async_global_executor_connect_contract() {
        connect_contract(&async_rs::Runtime::async_global_executor());
        connect_timing_contract(&async_rs::Runtime::async_global_executor());
    }

    #[cfg(feature = "async-io")]
    #[test]
    fn async_io_timeout_contract() {
        timeout_contract(&async_rs::util::RuntimeParts::new(Noop, async_rs::AsyncIO));
    }

    #[cfg(feature = "async-io")]
    #[test]
    fn async_io_connect_contract() {
        connect_contract(&async_rs::util::RuntimeParts::new(Noop, async_rs::AsyncIO));
        connect_timing_contract(&async_rs::util::RuntimeParts::new(Noop, async_rs::AsyncIO));
    }

    #[cfg(feature = "async-io")]
    #[test]
    fn timeout_deadline_starts_at_the_call() {
        use std::task::{Context, Waker};

        let dropped = AtomicBool::new(false);
        let mut bounded = std::pin::pin!(timeout(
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
