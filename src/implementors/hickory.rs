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
    sync::{Arc, OnceLock},
    thread, vec,
};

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
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(lookup)
}

/// Perform async DNS resolution using hickory-dns
///
/// Each lookup builds a resolver from the system configuration and drops it once answered, so
/// neither connections nor cached answers are carried from one lookup to the next. The system
/// configuration and the hosts file are read once, by the first lookup which can read them, and
/// reused by every later one: edits made to them after that are not seen.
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

    async fn lookup(self) -> io::Result<impl Iterator<Item = SocketAddr> + Send + 'static> {
        if !util::inside_tokio() {
            return Err(io::Error::other(
                "hickory-dns is only supported in a tokio context",
            ));
        }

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
                .name("async-rs-hickory-lookup".into())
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
    use tokio::runtime::{Handle, RuntimeFlavor};

    /// A host which resolves without a query, the way an IP literal does, whatever the system's
    /// resolver configuration says, and which records the thread the resolver ran on and the
    /// flavour of the runtime driving it.
    #[derive(Clone, Default)]
    struct Literal(Arc<OnceLock<(ThreadId, RuntimeFlavor)>>);

    impl Literal {
        const ADDR: [u8; 4] = [127, 0, 0, 1];

        fn resolved_on(&self) -> Option<ThreadId> {
            self.0.get().map(|(thread, _)| *thread)
        }

        fn resolved_by(&self) -> Option<&RuntimeFlavor> {
            self.0.get().map(|(_, flavor)| flavor)
        }
    }

    impl IntoName for Literal {
        fn into_name(self) -> Result<Name, ProtoError> {
            self.0
                .get_or_init(|| (thread::current().id(), Handle::current().runtime_flavor()));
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
        for mut builder in [
            tokio::runtime::Builder::new_multi_thread(),
            tokio::runtime::Builder::new_current_thread(),
        ] {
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

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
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
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime
            .block_on(
                runtime.spawn(async move { ToSocketAddrs::to_socket_addrs(&addrs).map(drop) }),
            )
            .expect("task")
            .expect("lookup");
        assert_eq!(host.resolved_by(), Some(&RuntimeFlavor::CurrentThread));
    }

    #[test]
    fn async_lookup_resolves_within_tokio_only() {
        let host = HickoryToSocketAddrs::new(Literal::default(), 80);

        let err = util::simple_block_on(AsyncToSocketAddrs::to_socket_addrs(host.clone()))
            .err()
            .expect("resolved without a tokio context");
        assert!(err.to_string().contains("tokio context"), "{err}");

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let addrs = runtime
            .block_on(AsyncToSocketAddrs::to_socket_addrs(host))
            .expect("lookup");
        assert_eq!(
            addrs.collect::<Vec<_>>(),
            [SocketAddr::from((Literal::ADDR, 80))]
        );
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
