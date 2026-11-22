<div align="center">

[![API Docs](https://docs.rs/async-rs/badge.svg)](https://docs.rs/async-rs)
[![Build status](https://github.com/amqp-rs/async-rs/actions/workflows/build-and-test.yaml/badge.svg)](https://github.com/amqp-rs/async-rs/actions/workflows/build-and-test.yaml)
[![Downloads](https://img.shields.io/crates/d/async-rs.svg)](https://crates.io/crates/async-rs)
[![Dependency Status](https://deps.rs/repo/github/amqp-rs/async-rs/status.svg)](https://deps.rs/repo/github/amqp-rs/async-rs)
[![LICENSE](https://img.shields.io/crates/l/async-rs)](LICENSE)

**A Rust async runtime abstraction library.**

</div>

async-rs lets a library spawn tasks, run blocking code, use timers and open TCP
connections while leaving the choice of async runtime to the application that
uses it. The library is written against the `Executor` and `Reactor` traits; the
application picks Tokio, smol or async-global-executor and hands the library a
`Runtime` for it. Cargo features select the backends, and several can be
enabled together. The lapin AMQP client is built on it.

The minimum supported Rust version is 1.89.

## Feature flags

| Flag | Notes |
|------|-------|
| `tokio` *(default)* | Tokio runtime |
| `smol` | smol executor |
| `async-global-executor` | Executor; combine with `async-io` for `AGERuntime` |
| `async-io` | async-io reactor (required by `smol`) |
| `hickory-dns` | Hickory DNS resolver (its lookups run on Tokio) |

`NoopRuntime` is always available without a feature flag.

`Runtime::tokio()` owns its Tokio runtime, and letting go of the last clone never blocks: the
runtime is shut down in the background, whichever thread the drop happens on, so its tasks are not
waited for and a `spawn_blocking` closure may still be running afterwards. To wait for blocking
work, await it before the last drop or call `shutdown_blocking()` from an ordinary thread. That
call hands the runtime back instead of shutting it down while other clones remain, or when made
from a Tokio task, `spawn_blocking` ones included, and it must not be made from a runtime worker
or within an active async executor.

`Runtime::is_runtime_shutdown_error()` recognises the error Tokio gives to I/O on a runtime that
is shutting down, whichever kit backs the `Runtime`. No other backend has such an error: smol,
async-io and async-global-executor run on process-wide executors and a process-wide reactor that
are never shut down.

`HickoryToSocketAddrs` (feature `hickory-dns`) keeps no resolver between lookups. Each lookup
gets a fresh one, discarded with its name-server connections and its cache as soon as the answer
is in: they belong to the Tokio runtime that ran the lookup, which may be gone by the next one.
The system resolver configuration and the hosts file are read once, by the first lookup that can
read them, and reused by every later one, so edits made to them afterwards are not seen.
An async lookup uses the Tokio runtime that first polls it. Where there is none, under another
executor for instance, or for the resolution step of `tcp_connect` on a Tokio reactor that
another executor drives, the lookup runs on a single-worker Tokio runtime which the first such
lookup builds and every later one shares, for as long as the process lives. Numeric hosts and
socket addresses skip the lookup altogether, the latter whether parsed from a string or converted
from a `SocketAddr`. On the async path that preserves a numeric IPv6 scope id
(`[fe80::1%3]:5672`); the blocking `std::net::ToSocketAddrs` path has no way to carry one and
refuses such an address, and the parser does not accept named scopes (`%eth0`).

`util::timeout(&reactor, duration, future)` bounds any future with a reactor sleep, without
spawning. It resolves to `io::Result<Output>`, where an elapsed deadline is a `TimedOut` error and
the future's own output is kept as is, so a fallible future gives a nested result. The sleep is
created by the call, so with the Tokio, smol and async-io reactors the deadline counts from the
call, and the future is dropped as soon as it elapses. `util::race(first, second)` is the
underlying two-future select, which prefers `first` and drops the loser. With `Noop`, whose
sleeps complete immediately, a future that is not ready on its first poll times out at once.

`Reactor::tcp_connect_with_timeouts(addrs, per_attempt, total)` is `tcp_connect` with an optional
limit for each resolved address and an optional total deadline; `None` means no limit, and
`tcp_connect` is the same call with neither. The deadline starts on the first poll and covers
address resolution too. An attempt gets the shorter of its limit and the time left, and none starts
once the deadline has passed, so the error is the last attempt's (`TimedOut` for one that was cut
off), or `TimedOut` if no attempt could be made. Zero durations are rejected with `InvalidInput`.
The limits are reactor sleeps created when polled, and only for a step that is still pending
after its first poll, so a Tokio reactor without a runtime reports the same error as `tcp_connect`
when given socket addresses. A resolution that is still pending after its first poll needs a sleep
if `total` is set, which panics without a runtime.

## Example

```rust
use async_rs::{Runtime, TokioRuntime, traits::*};
use std::{io, time::Duration};

async fn get_a(rt: &TokioRuntime) -> io::Result<u32> {
    rt.spawn_blocking(|| Ok(12)).await
}

async fn get_b(rt: &TokioRuntime) -> io::Result<u32> {
    rt.spawn(async { Ok(30) }).await
}

async fn tokio_main(rt: &TokioRuntime) -> io::Result<()> {
    let a = get_a(rt).await?;
    let b = get_b(rt).await?;
    rt.sleep(Duration::from_millis(500)).await;
    assert_eq!(a + b, 42);
    Ok(())
}

fn main() -> io::Result<()> {
    let rt = Runtime::tokio()?;
    rt.block_on(tokio_main(&rt))
}
```

Note that the `io::Result` above is the *task's own* output: awaiting a task
leaves no room to report that the task itself failed, so a task which panicked
resumes its panic in the awaiting task, and awaiting one which was canceled, or
whose runtime went away, panics too.
