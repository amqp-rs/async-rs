use super::tokio::InTokioContext;
use crate::{
    traits::AsyncToSocketAddrs,
    util::{self, SocketAddrsFromIpAddrs},
};
use hickory_resolver::{
    Hosts, ResolverBuilder, TokioResolver, config::ResolveHosts, lookup_ip::LookupIp,
    net::runtime::TokioRuntimeProvider, proto::rr::IntoName,
};
use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    panic,
    str::FromStr,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    thread, vec,
};
use tokio::runtime::{Builder, Handle, Runtime};

/// The name of the threads which only exist to serve a lookup.
const LOOKUP_THREAD: &str = "async-rs-hickory-lookup";

/// Build a resolver, which binds to the tokio runtime it is used from as it opens connections.
///
/// Every lookup builds its own and drops it once answered. A resolver keeps its name-server
/// connections, and the tasks serving them, on the runtime which opened them, and nothing makes
/// that runtime outlive the lookup: one kept for later lookups would be left talking to a driver
/// that is gone as soon as its runtime is dropped.
///
/// What it is built from is not tied to a runtime: the system configuration and the hosts file
/// are read by the first lookup which can read them, and every later one reuses them.
fn new_resolver() -> io::Result<TokioResolver> {
    let mut builder = resolver_builder()?;
    // The builder would read the hosts file again: hand the resolver the copy read once instead.
    let hosts = match builder.options_mut().use_hosts_file {
        ResolveHosts::Never => None,
        ResolveHosts::Always | ResolveHosts::Auto => system_hosts(),
    };
    builder.options_mut().use_hosts_file = ResolveHosts::Never;
    let mut resolver = builder.build().map_err(io::Error::other)?;
    if let Some(hosts) = hosts {
        resolver.set_hosts(hosts);
    }
    Ok(resolver)
}

/// Read what `read` gives once per process, the first time it succeeds: a failure is returned,
/// and the next call reads again.
fn read_once<T>(slot: &OnceLock<T>, read: impl FnOnce() -> io::Result<T>) -> io::Result<&T> {
    match slot.get() {
        Some(value) => Ok(value),
        None => {
            let value = read()?;
            Ok(slot.get_or_init(|| value))
        }
    }
}

/// The system's hosts file, or `None` while it cannot be read, which leaves the lookup without
/// one as the builder does.
fn system_hosts() -> Option<Arc<Hosts>> {
    static HOSTS: OnceLock<Arc<Hosts>> = OnceLock::new();
    read_once(&HOSTS, || Hosts::from_system().map(Arc::new))
        .ok()
        .cloned()
}

/// Start a resolver from the system configuration.
#[cfg(not(test))]
fn resolver_builder() -> io::Result<ResolverBuilder<TokioRuntimeProvider>> {
    use hickory_resolver::{
        config::{ResolverConfig, ResolverOpts},
        system_conf::read_system_conf,
    };

    static SYSTEM: OnceLock<(ResolverConfig, ResolverOpts)> = OnceLock::new();
    let (config, options) = read_once(&SYSTEM, || read_system_conf().map_err(io::Error::other))?;
    let mut builder =
        TokioResolver::builder_with_config(config.clone(), TokioRuntimeProvider::default());
    *builder.options_mut() = options.clone();
    Ok(builder)
}

/// Start a resolver for the unit tests, which must not depend on the system configuration: it
/// may be unreadable where they run. Its only name server is a local socket which never answers,
/// so no query leaves the machine, and a lookup which sends one stays pending.
#[cfg(test)]
fn resolver_builder() -> io::Result<ResolverBuilder<TokioRuntimeProvider>> {
    use hickory_resolver::config::{ConnectionConfig, NameServerConfig, ResolverConfig};
    use std::net::UdpSocket;

    static SILENT: OnceLock<UdpSocket> = OnceLock::new();
    let silent = read_once(&SILENT, || UdpSocket::bind("127.0.0.1:0"))?.local_addr()?;
    let mut connection = ConnectionConfig::udp();
    connection.port = silent.port();
    let server = NameServerConfig::new(silent.ip(), true, vec![connection]);
    let mut builder = TokioResolver::builder_with_config(
        ResolverConfig::from_parts(None, vec![], vec![server]),
        TokioRuntimeProvider::default(),
    );
    builder.options_mut().use_hosts_file = ResolveHosts::Never;
    Ok(builder)
}

/// Run a blocking lookup to completion on a tokio runtime which lives for this call.
///
/// Only the calling thread waits on it, so that thread drives it: a multi-thread runtime would
/// start a pool of workers for a single lookup.
fn block_on_lookup_runtime<T>(lookup: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(lookup)
}

/// The handle of the runtime which drives the async lookups polled outside tokio.
///
/// Whoever polls such a lookup cannot drive a current-thread runtime, so this one has a worker of
/// its own, and a single one: lookups have no use for a pool. The first lookup which needs it
/// builds it, and every later one shares it. It is never shut down, so its worker thread lives as
/// long as the process. A build which fails is not kept: the next lookup tries again.
fn lookup_runtime() -> io::Result<Handle> {
    static RUNTIME: Mutex<Option<(u32, Runtime)>> = Mutex::new(None);
    let mut runtime = RUNTIME.lock().unwrap_or_else(PoisonError::into_inner);
    lookup_runtime_in(&mut runtime, std::process::id())
}

/// [`lookup_runtime`], kept in `slot` for `process`.
///
/// A process forked from one which built the runtime finds it in `slot` without its worker
/// thread, which stayed in the parent, so it builds its own and leaves the parent's alone.
fn lookup_runtime_in(slot: &mut Option<(u32, Runtime)>, process: u32) -> io::Result<Handle> {
    if let Some((owner, runtime)) = slot.as_ref()
        && *owner == process
    {
        return Ok(runtime.handle().clone());
    }
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name(LOOKUP_THREAD)
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();
    if let Some((_, inherited)) = slot.replace((process, runtime)) {
        // Shutting it down would wait for a worker thread which does not exist here.
        std::mem::forget(inherited);
    }
    Ok(handle)
}

/// Perform async DNS resolution using hickory-dns
///
/// Each lookup builds a resolver from the system configuration and drops it once answered, so
/// neither connections nor cached answers are carried from one lookup to the next. The system
/// configuration and the hosts file are read once, by the first lookup which can read them, and
/// reused by every later one: edits made to them after that are not seen.
///
/// The [`AsyncToSocketAddrs`] implementation runs on the tokio runtime which first polls it, and
/// stays on it wherever it is polled from afterwards. First polled outside of tokio, by another
/// executor for instance, it runs on a tokio runtime with a single worker thread, which the first
/// such lookup builds and every later one shares, and which lives as long as the process.
///
/// The blocking [`ToSocketAddrs`] implementation gives each lookup a current-thread tokio runtime
/// of its own, on a thread of its own when called within tokio, so that it can be called from a
/// task. It still blocks its caller until the lookup completes: prefer [`AsyncToSocketAddrs`] in
/// async code.
#[derive(Debug, Clone)]
pub struct HickoryToSocketAddrs<T: IntoName + Send + 'static> {
    host: T,
    port: u16,
}

impl<H: IntoName + Send + 'static> HickoryToSocketAddrs<H> {
    /// Create a `HickoryToSocketAddrs` from split host and port components.
    ///
    /// The host is passed to the resolver as given. An IP literal resolves without a query, but
    /// only in the form `IpAddr` itself parses, so hand over `::1` rather than `[::1]` — the
    /// bracketed form is a socket-address spelling and would go out as a hostname. Parsing a
    /// whole `host:port` string with [`FromStr`] unwraps the brackets for you.
    pub fn new(host: H, port: u16) -> Self {
        Self { host, port }
    }

    /// Look the host up on the runtime first polling this, or off tokio on the one the lookups
    /// made there share.
    ///
    /// Either way the lookup keeps the handle of that runtime and is polled within it from then
    /// on: hickory panics when a lookup it started within a runtime is polled outside of one.
    async fn lookup(self) -> io::Result<impl Iterator<Item = SocketAddr> + Send + 'static> {
        // Within tokio, the context keeps the handle of this first poll.
        let handle = if util::inside_tokio() {
            None
        } else {
            Some(lookup_runtime()?)
        };
        InTokioContext::new(handle, self.lookup_within_tokio()).await
    }

    async fn lookup_within_tokio(
        self,
    ) -> io::Result<impl Iterator<Item = SocketAddr> + Send + 'static> {
        let port = self.port;
        let ips = self.lookup_with(&new_resolver()?).await?;
        Ok(SocketAddrsFromIpAddrs(ips.into_iter(), port))
    }

    async fn lookup_with(self, resolver: &TokioResolver) -> io::Result<LookupIp> {
        resolver
            .lookup_ip(self.host)
            .await
            .map_err(io::Error::other)
    }
}

impl FromStr for HickoryToSocketAddrs<String> {
    type Err = io::Error;

    fn from_str(s: &str) -> io::Result<Self> {
        fn invalid(msg: &'static str) -> io::Error {
            io::Error::new(io::ErrorKind::InvalidInput, msg)
        }

        // hickory shortcuts a host which parses as an IP address and answers without a query, but
        // only if we hand it the bare address, so let std unwrap the brackets an IPv6 literal
        // comes in. Brackets are reserved for that spelling, so anything else in them is malformed
        // rather than a hostname we should quietly go and resolve.
        if let Ok(addr) = s.parse::<SocketAddr>() {
            // A numeric zone id survives `SocketAddr` but not the trip back out through `IpAddr`,
            // and there is nowhere to put one in a host and a port anyway. Dropping it silently
            // would connect to a link-local address over whichever interface the kernel picks.
            if matches!(addr, SocketAddr::V6(addr) if addr.scope_id() != 0) {
                return Err(invalid("IPv6 scope ids are not supported"));
            }
            return Ok(Self::new(addr.ip().to_string(), addr.port()));
        }
        if s.starts_with('[') {
            return Err(invalid("bracketed host is not an IP address"));
        }
        let (host, port_str) = s
            .rsplit_once(':')
            .ok_or_else(|| invalid("invalid socket address"))?;
        // The empty name is the DNS root, which resolves to no address at all, so a lookup for it
        // is a round trip whose only possible outcome is a misleading "couldn't resolve host".
        if host.is_empty() {
            return Err(invalid("empty host"));
        }
        // An unbracketed IPv6 literal keeps its own colons, so the split above would hand us its
        // last hextet as the port. Bracket it if it is meant to carry one.
        if host.contains(':') {
            return Err(invalid("IPv6 literals must be bracketed"));
        }
        let port = port_str
            .parse()
            .map_err(|_| invalid("invalid port value"))?;
        Ok(Self::new(host.to_owned(), port))
    }
}

impl<T: IntoName + Clone + Send + 'static> ToSocketAddrs for HickoryToSocketAddrs<T> {
    type Iter = SocketAddrsFromIpAddrs<vec::IntoIter<IpAddr>>;

    fn to_socket_addrs(&self) -> io::Result<Self::Iter> {
        // Wherever it runs below, `lookup` is off tokio and builds a runtime which dies with this
        // call, as does the resolver.
        let this = self.clone();
        let lookup = move || {
            block_on_lookup_runtime(async move { this.lookup_with(&new_resolver()?).await })
        };
        let ips = if util::inside_tokio() {
            // `Handle::block_on` panics on a thread which is driving tasks, and anywhere else it
            // depends on the caller's runtime being driven in the meantime. A thread of its own
            // has no runtime to borrow, so the lookup builds one there, as it does off tokio.
            thread::Builder::new()
                .name(LOOKUP_THREAD.into())
                .spawn(lookup)?
                .join()
                .unwrap_or_else(|payload| panic::resume_unwind(payload))
        } else {
            lookup()
        }?;
        // `Iter` names a `vec::IntoIter`, which only a `Vec` of the addresses can give.
        Ok(SocketAddrsFromIpAddrs(
            ips.iter().collect::<Vec<_>>().into_iter(),
            self.port,
        ))
    }
}

impl<T: IntoName + Send + 'static> AsyncToSocketAddrs for HickoryToSocketAddrs<T> {
    fn to_socket_addrs(
        self,
    ) -> impl Future<Output = io::Result<impl Iterator<Item = SocketAddr> + Send + 'static>>
    + Send
    + 'static {
        self.lookup()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::proto::{ProtoError, rr::Name};
    use std::thread::ThreadId;
    use tokio::runtime::RuntimeFlavor;

    /// A host which resolves without a query, the way an IP literal does, whatever the system's
    /// resolver configuration says, and which records the thread the resolver ran on, and the
    /// flavour and the number of workers of the runtime it ran within.
    #[derive(Clone, Default)]
    struct Literal(Arc<OnceLock<(ThreadId, RuntimeFlavor, usize)>>);

    impl Literal {
        const ADDR: [u8; 4] = [127, 0, 0, 1];

        fn resolved_on(&self) -> Option<ThreadId> {
            self.0.get().map(|(thread, ..)| *thread)
        }

        fn resolved_by(&self) -> Option<&RuntimeFlavor> {
            self.0.get().map(|(_, flavor, _)| flavor)
        }

        fn workers(&self) -> Option<usize> {
            self.0.get().map(|(.., workers)| *workers)
        }
    }

    impl IntoName for Literal {
        fn into_name(self) -> Result<Name, ProtoError> {
            self.0.get_or_init(|| {
                let runtime = Handle::current();
                (
                    thread::current().id(),
                    runtime.runtime_flavor(),
                    runtime.metrics().num_workers(),
                )
            });
            Err("not a name".into())
        }

        fn to_ip(&self) -> Option<IpAddr> {
            Some(Self::ADDR.into())
        }
    }

    // `Handle::block_on` panics on a thread which is driving tasks, so a blocking lookup made from
    // a task has to run somewhere else, whichever flavour its runtime is.
    #[test]
    fn blocking_lookup_from_a_tokio_task_runs_on_another_thread() {
        for mut builder in [Builder::new_multi_thread(), Builder::new_current_thread()] {
            let runtime = builder.enable_all().build().expect("runtime");
            let host = Literal::default();
            let addrs = HickoryToSocketAddrs::new(host.clone(), 80);
            let (task_thread, addrs) = runtime
                .block_on(runtime.spawn(async move {
                    (
                        thread::current().id(),
                        ToSocketAddrs::to_socket_addrs(&addrs),
                    )
                }))
                .expect("task");
            assert_eq!(
                addrs.expect("lookup").collect::<Vec<_>>(),
                [SocketAddr::from((Literal::ADDR, 80))]
            );
            let resolved_on = host.resolved_on().expect("the resolver was not asked");
            assert_ne!(resolved_on, task_thread);
        }
    }

    // The callers which are free to block: a plain thread, and one of tokio's blocking threads,
    // which is where `Runtime::to_socket_addrs` resolves.
    #[test]
    fn blocking_lookup_from_a_thread_free_to_block() {
        let host = HickoryToSocketAddrs::new(Literal::default(), 80);
        let expected = [SocketAddr::from((Literal::ADDR, 80))];

        let addrs = ToSocketAddrs::to_socket_addrs(&host).expect("lookup");
        assert_eq!(addrs.collect::<Vec<_>>(), expected);

        let runtime = Runtime::new().expect("runtime");
        let addrs = runtime
            .block_on(runtime.spawn_blocking(move || ToSocketAddrs::to_socket_addrs(&host)))
            .expect("task")
            .expect("lookup");
        assert_eq!(addrs.collect::<Vec<_>>(), expected);
    }

    // The runtime a blocking lookup builds serves that one lookup, driven by the thread waiting
    // for it, wherever the call was made from.
    #[test]
    fn blocking_lookup_runs_on_a_current_thread_runtime() {
        let host = Literal::default();
        ToSocketAddrs::to_socket_addrs(&HickoryToSocketAddrs::new(host.clone(), 80))
            .expect("lookup");
        assert_eq!(host.resolved_by(), Some(&RuntimeFlavor::CurrentThread));

        let host = Literal::default();
        let addrs = HickoryToSocketAddrs::new(host.clone(), 80);
        let runtime = Runtime::new().expect("runtime");
        runtime
            .block_on(
                runtime.spawn(async move { ToSocketAddrs::to_socket_addrs(&addrs).map(drop) }),
            )
            .expect("task")
            .expect("lookup");
        assert_eq!(host.resolved_by(), Some(&RuntimeFlavor::CurrentThread));
    }

    // Within tokio the lookup runs on the runtime polling it, told apart here by its flavour.
    // Anywhere else it builds one for itself, which has a worker of its own, since nobody else
    // would drive it, and no more than one.
    #[test]
    fn async_lookup_resolves_within_and_outside_tokio() {
        let expected = [SocketAddr::from((Literal::ADDR, 80))];

        let host = Literal::default();
        let addrs = HickoryToSocketAddrs::new(host.clone(), 80);
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let addrs = runtime
            .block_on(AsyncToSocketAddrs::to_socket_addrs(addrs))
            .expect("lookup");
        assert_eq!(addrs.collect::<Vec<_>>(), expected);
        assert_eq!(host.resolved_by(), Some(&RuntimeFlavor::CurrentThread));

        let host = Literal::default();
        let addrs = HickoryToSocketAddrs::new(host.clone(), 80);
        let addrs = util::simple_block_on(AsyncToSocketAddrs::to_socket_addrs(addrs))
            .expect("lookup outside tokio");
        assert_eq!(addrs.collect::<Vec<_>>(), expected);
        assert_eq!(host.resolved_by(), Some(&RuntimeFlavor::MultiThread));
        assert_eq!(host.workers(), Some(1));
    }

    // A tokio reactor polled by a foreign executor carries its runtime into each connection
    // attempt, but resolution is polled as it comes, off tokio, and builds a runtime of its own.
    #[test]
    fn foreign_executor_resolves_through_a_tokio_reactor() {
        use crate::traits::Reactor;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local address").port();
        let host = Literal::default();
        let addrs = HickoryToSocketAddrs::new(host.clone(), port);
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let reactor = crate::Tokio::default().with_runtime(runtime);

        // The stream is registered on the reactor's runtime, which has to outlive it.
        let (stream, _reactor) = util::test::with_timeout(move || {
            let stream = util::simple_block_on(reactor.tcp_connect(addrs)).expect("connect");
            (stream, reactor)
        });
        listener.accept().expect("accept");
        drop(stream);
        assert_eq!(host.workers(), Some(1));
    }

    // A lookup first polled within tokio keeps that runtime: hickory panics when what it started
    // within a runtime is polled with none in scope. The name server of the test resolver never
    // answers, so the lookup of a name is still pending when it is polled again.
    #[test]
    fn async_lookup_keeps_the_runtime_of_its_first_poll() {
        use std::{
            sync::mpsc,
            task::{Context, Wake, Waker},
            time::Duration,
        };

        struct Notify(mpsc::Sender<()>);

        impl Wake for Notify {
            fn wake(self: Arc<Self>) {
                let _ = self.0.send(());
            }
        }

        let (woken_tx, woken_rx) = mpsc::channel();
        let waker = Waker::from(Arc::new(Notify(woken_tx)));
        let mut cx = Context::from_waker(&waker);
        let addrs = HickoryToSocketAddrs::new("pending.async-rs.test.".to_owned(), 80);
        let mut lookup = Box::pin(AsyncToSocketAddrs::to_socket_addrs(addrs));
        let runtime = Runtime::new().expect("runtime");
        {
            let _enter = runtime.enter();
            assert!(lookup.as_mut().poll(&mut cx).is_pending());
        }
        woken_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the lookup was not woken");
        assert!(!util::inside_tokio());
        // Whatever the outcome, this poll must not panic.
        let _ = lookup.as_mut().poll(&mut cx);
    }

    /// The thread which runs the tasks of the runtime behind `handle`, which has a single worker.
    fn worker(handle: &Handle) -> ThreadId {
        handle
            .block_on(handle.spawn(async { thread::current().id() }))
            .expect("task")
    }

    // The lookups polled off tokio share one runtime, which the first of them builds.
    #[test]
    fn lookups_outside_tokio_share_one_runtime() {
        let runtime = lookup_runtime().expect("lookup runtime");
        assert_eq!(
            worker(&runtime),
            worker(&lookup_runtime().expect("lookup runtime"))
        );
        let name = runtime
            .block_on(runtime.spawn(async { thread::current().name().map(str::to_owned) }))
            .expect("task");
        assert_eq!(name.as_deref(), Some(LOOKUP_THREAD));
    }

    // A forked child inherits the parent's runtime without its worker thread: it builds its own.
    #[test]
    fn another_process_builds_its_own_lookup_runtime() {
        let mut slot = None;
        let parent = lookup_runtime_in(&mut slot, 1).expect("lookup runtime");
        let again = lookup_runtime_in(&mut slot, 1).expect("lookup runtime");
        assert_eq!(worker(&parent), worker(&again));
        let child = lookup_runtime_in(&mut slot, 2).expect("lookup runtime");
        assert_ne!(worker(&parent), worker(&child));
    }

    fn parse(s: &str) -> (String, u16) {
        let addrs: HickoryToSocketAddrs<String> = s.parse().expect("parse");
        (addrs.host, addrs.port)
    }

    #[test]
    fn from_str_splits_host_and_port() {
        assert_eq!(parse("example.com:80"), ("example.com".to_owned(), 80));
    }

    #[test]
    fn from_str_keeps_ip_literals_parseable_as_ip() {
        // hickory only shortcuts these if IpAddr::from_str accepts what we hand it, which it does
        // not do for the bracketed form.
        for (input, host) in [("127.0.0.1:80", "127.0.0.1"), ("[::1]:80", "::1")] {
            let (parsed, port) = parse(input);
            assert_eq!((parsed.as_str(), port), (host, 80));
            assert!(parsed.parse::<IpAddr>().is_ok(), "{input}");
        }
    }

    #[test]
    fn from_str_rejects_garbage() {
        for input in [
            "example.com",
            "example.com:http",
            // An unbracketed IPv6 literal: splitting on the last colon would take `1` for a port
            // and leave `2001:db8:` as the host, which resolves to nothing.
            "2001:db8::1",
            "::1",
            // Brackets are the IP-literal spelling, so a hostname in them is malformed. Unwrapping
            // it would resolve a host the caller never asked for.
            "[example.com]:80",
            // A zone id does not survive `IpAddr::from_str`, so this would go out as a query for a
            // bogus name rather than shortcut. Both spellings, because std draws the line between
            // them and we do not: it rejects the named form outright, but parses the numeric one
            // and then loses the zone on the way back out to a string.
            "[fe80::1%eth0]:80",
            "[fe80::1%1]:80",
            // The empty host is the DNS root, not a hostname anybody meant to look up.
            ":80",
            // Half-bracketed input used to leak through as host `[::1`.
            "[::1:80",
            "[::1]",
            "[::1]80",
        ] {
            assert!(
                input.parse::<HickoryToSocketAddrs<String>>().is_err(),
                "{input}"
            );
        }
    }

    // What is read once is kept, but not a failure: the next lookup reads again.
    #[test]
    fn read_once_keeps_what_it_read_but_not_a_failure() {
        let slot = OnceLock::new();
        let failed = read_once(&slot, || Err(io::Error::other("unreadable")));
        assert_eq!(failed.unwrap_err().to_string(), "unreadable");
        assert_eq!(read_once(&slot, || Ok(1)).unwrap(), &1);
        assert_eq!(
            read_once(&slot, || -> io::Result<i32> { panic!("read again") }).unwrap(),
            &1
        );
    }
}
