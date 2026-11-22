# AGENTS.md

This file provides guidance to coding agents working with code in this repository.

## Commands

CI denies warnings: it builds and tests with `RUSTFLAGS="-D warnings"` and documents with
`RUSTDOCFLAGS="-D warnings"`.

```bash
# Build / check
cargo hack check --each-feature --workspace --all-targets --locked

# Test: the default feature, every feature together, then each other backend by itself
cargo test --locked
cargo test --locked --all-features
cargo test --locked --no-default-features --features smol
cargo test --locked --no-default-features --features async-global-executor,async-io
cargo test --locked --no-default-features --features hickory-dns

# Lint
cargo hack clippy --each-feature --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
cargo hack doc --each-feature --workspace --no-deps --document-private-items --locked
```

The README's example runs as a doctest (`ReadmeDoctests` in `src/lib.rs`) when the `tokio`
feature is enabled, which `hickory-dns` implies.

MSRV is **1.89.0** (Rust edition 2024). The README states it too.

## Architecture

`async-rs` is a thin abstraction layer that lets downstream crates (primarily the amqp-rs ecosystem) write runtime-agnostic async code. It exposes a unified `Runtime<RK>` wrapper that delegates to whichever async runtime is enabled via Cargo features.

### Trait hierarchy

```
RuntimeKit (supertrait)
├── Executor  — spawn(), spawn_blocking(), block_on()
└── Reactor   — sleep(), interval(), tcp_connect_addr(), register();
                provided: tcp_connect(), tcp_connect_with_timeouts()
```

`Runtime<RK: RuntimeKit>` is the main public type. Generic code uses the `Executor` and `Reactor` traits; applications choose a concrete runtime when constructing the wrapper. Cargo features enable implementations and can be combined.

### Implementors (`src/implementors/`)

Each file provides concrete `Executor` / `Reactor` impls for one runtime:

| File | Runtime | Feature flag |
|------|---------|-------------|
| `tokio.rs` | Tokio | `tokio` (default) |
| `smol.rs` | Smol | `smol` |
| `async_io.rs` | async-io (reactor only) | `async-io` |
| `async_global_executor.rs` | async-global-executor + async-io | `async-global-executor` plus `async-io` for `AGERuntime` |
| `noop.rs` | Dummy/compile-time | always available |
| `hickory.rs` | Hickory DNS resolver | `hickory-dns` (enables `tokio`) |

`RuntimeParts<E, R>` (`src/util/runtime.rs`) composes a separate `Executor` + `Reactor` into a `RuntimeKit`; this is how `AGERuntime` is built.

#### One tokio kit, one tokio runtime

`Tokio` can be handed both an owned `Runtime` and a `Handle`, and only the owned one can be driven by `block_on`, so the owned one wins whichever order the two were given in. `Tokio::bound_handle()` is the single place that decision is made: **every** entry point — `block_on`, `spawn`, `spawn_blocking`, `sleep`, `interval`, `register`, `tcp_connect_addr` — must resolve through it (or through `handle()`/`enter()`/`require_enter()`, which are built on it) rather than reading `self.handle` directly, or the kit ends up straddling two runtimes. Guarded by `one_kit_binds_everything_to_the_same_runtime`.

An *unbound* kit falls back to the ambient runtime, and when that fallback happens matters: `sleep` and `interval` capture their handle as they are constructed, so they resolve eagerly, while `tcp_connect_addr` only touches the reactor once polled, so it resolves inside `InTokioContext::poll`, which keeps the ambient handle of its first poll for the later ones. Resolving connect eagerly condemns a future built on a plain thread even when a real runtime later polls it. `InTokioContext` enters the same context to drop the future it wraps, so what a cancelled connection or lookup holds is destroyed within the runtime it was polled in (guarded by `context_is_entered_to_drop_the_future`).

Whichever way a runtime turns out to be missing, the message is `NO_RUNTIME`: the entry points returning an `io::Result` report it, the rest panic with it, and none of them let tokio's own "there is no reactor running" out.

An owned tokio runtime is held by `OwnedRuntime`. Its final drop always uses `shutdown_background`, whatever the context: that avoids tokio's panic on dropping a runtime from an async worker, and means the drop never waits, so it may return before blocking tasks finish. `TokioRuntime::shutdown_blocking()`, called with no other clones, is the way to wait for blocking work. It returns the runtime unchanged when called from a Tokio task, including `spawn_blocking`, since waiting on its own blocking worker would deadlock. Call it from an ordinary thread, not a runtime worker or an active async executor. Guarded by `last_owner_drop_does_not_wait_for_blocking_tasks` and the `explicit_shutdown_*` tests. Active reactors yield the first `interval` tick immediately, while `Noop` never yields one.

### Runtime shutdown errors

`Runtime::is_runtime_shutdown_error` is Tokio-specific by nature. It delegates to `tokio::runtime::is_rt_shutdown_err`, a pure function of the error value (kind `Other`, no source, Tokio's fixed message), so it answers the same for any kit, including a Tokio reactor composed through `RuntimeParts`, and always `false` without the `tokio` feature. No other backend can produce such an error: async-io's reactor, smol's executor, async-global-executor's executor and the `blocking` pool are process-wide statics without a shutdown, their timers are infallible, and the `io::Error`s they and `polling` build are operating-system errors and argument, registration and platform-support checks (`InvalidInput`, `AlreadyExists`, `NotFound`, `Unsupported`), none of which stands for a stopped runtime or reactor. async-global-executor's `tokio` feature only enters a Tokio context, whose shutdown error is Tokio's own. `RuntimeKit` therefore stays a marker trait with no per-backend hook. A Tokio runtime shutting down reaches whoever awaits one of its tasks as a panic, like a cancellation (see Task lifecycle), not as an `io::Error` this could recognise.

### Task lifecycle

`Task<I: TaskImpl>` (`src/util/task.rs`) wraps runtime-specific task handles. Dropping a `Task` **detaches** it (lets it run in the background); explicit `.cancel()` is required to abort. This is intentional — see the `Drop` impl.

Awaiting a `Task` yields its output, which leaves no room to report a failure, so on tokio, smol and async-global-executor a failed task **panics in the awaiting task**: one which panicked resumes its panic, and one which was canceled, or whose runtime went away, panics too. `Noop` is the exception — it runs nothing, so its tasks simply never complete. `.cancel()` takes `&mut self`, so awaiting afterwards is expressible and panics rather than failing to compile; the same goes for a `.cancel()` which was itself dropped before it completed, since it gives up the underlying handle on its first poll.

`.cancel()` itself is the other exception: it returns `Option<T>`, so on all three backends a task which panicked comes back as `None`, indistinguishable from one which was simply cancelled in time. That is a gap in the trait, not a backend bug — `async-task`'s own `FallibleTask` does the same — and closing it needs the output type to have room for a failure.

### Timeouts

`util::race` (`src/util/timeout.rs`) polls two futures of the same output in the calling task, the first one first, and drops the loser before returning. `util::timeout` races a future against `Reactor::sleep` and wraps its output in an `io::Result` whose only error is `TimedOut`; the inner output is not flattened. The sleep is created by the call, so a Tokio reactor needs its runtime then, and the deadline counts from the call on the Tokio, smol and async-io reactors, whose sleeps count from their creation; `Reactor::sleep` does not ask that of other implementations. The future is polled before the sleep: that keeps `Noop`, whose sleeps are ready at once, usable for futures that are ready on their first poll, and makes every other future time out immediately there. The returned future captures the reactor's type but not a borrow of it.

`Reactor::tcp_connect_with_timeouts` is the one address loop, a provided method built on `AsyncToSocketAddrs::to_socket_addrs`, `tcp_connect_addr`, `sleep` and `util::race`; `tcp_connect` calls it with no limits, which is the plain loop: no `Instant` is taken, no sleep is created and each step is awaited directly. No backend overrides either, and nothing else should: `Runtime`, `RuntimeParts` and the `Deref` blanket implementation forward the required methods only, so an override is bypassed once its reactor is wrapped. They cannot forward these two, which need the wrapped reactor to be `Sync` (`Self: Sync` on both), something the wrapper being `Sync` does not prove to the compiler; requiring it on those implementations would be a breaking change. Its rules mirror `TcpStream::connect_with_timeouts` in tcp-stream: each attempt gets `min(per_attempt, time left)`, none starts once the deadline has passed, the last attempt's error is returned (`TimedOut` for an attempt that was cut off, and when no attempt could be made), no address at all is `AddrNotAvailable`, and a zero duration is `InvalidInput`. Two things differ: each limit is optional, and the deadline starts on the first poll and covers resolution, which the blocking API cannot bound. Everything happens inside the returned future, so the `Instant` and every sleep are taken when polled, in the polling context. A step's sleep is created in the losing branch of its race, after the step itself has been polled once: a step without a limit, or one that is ready on its first poll, creates none. That ordering is what makes an unbound Tokio reactor polled outside a runtime return `NO_RUNTIME` from the connection attempt instead of panicking in `sleep`, with or without limits, as long as resolution completes on its first poll, which it does for socket addresses; `util::timeout`, which creates its sleep up front, would panic there. A resolution that is still pending after its first poll, such as a Hickory lookup, needs a sleep when `total` is set, and that sleep panics with `NO_RUNTIME` where `tcp_connect` goes on to report it as an error: the trait gives the loop no way to ask a reactor whether it can create a timer. The time left is measured with `std::time::Instant`, not with the reactor's clock. `tests/timeouts.rs` scripts connection attempts through a wrapping `Reactor`, so the rules are checked on every backend without depending on the network; where an attempt has to succeed under a short limit, it is handed a stream connected beforehand, since a real connection can miss such a limit on a busy machine.

### Key patterns

- **Deref forwarding**: `Executor` and `Reactor` are auto-implemented for `Deref` targets, so `Arc<Runtime>`, `&Runtime`, etc. all work without extra boilerplate.
- **Feature-gated implementations**: Tokio, smol, async-io, and async-global-executor need features; `Noop` is always available. The default feature is `tokio`.
- **async-compat**: the tokio implementor wraps `TcpStream` in `async-compat` to satisfy `futures-io` trait bounds.
- **Platform-specific I/O** (`src/sys/`): `AsSysFd` covers Unix file descriptors and Windows sockets. Tokio's `register` supports Unix; the async-io reactor also supports Windows sockets. Registered streams run a read, write or flush again while the handle reports `Interrupted`, which futures-io forbids handing to an async caller (`util::interrupt::retry_interrupted`): Tokio's (`AsyncFdWrapper::poll_io`) under its readiness guard, the smol and async-io ones in `IOHandle`, the handle async-io's `Async` wraps. A `WouldBlock` clears the readiness and waits for the next event, except on a direction Tokio reports as closed: that state is never cleared, so there is no event to wait for, and the stream wakes its task and returns `Pending` instead of asking the handle again within the same poll (guarded by `registered_stream_does_not_spin_on_a_closed_direction`).
- **Address traits**: sealed helper traits restrict the blanket `AsyncToSocketAddrs` implementations, while downstream types can implement `AsyncToSocketAddrs` directly.
- **Hickory lookups**: every lookup of `HickoryToSocketAddrs`, async or blocking, builds its own resolver and drops it once answered. A resolver keeps its name-server connections on the runtime which opened them, and nothing makes that runtime outlive the lookup, so a shared one ends up talking to a driver that is gone; the price is starting each lookup with an empty cache. What a resolver is built from is read once per process instead: the system configuration and the hosts file, by the first lookup able to read them (`read_once`, which keeps no failure), so edits made to them afterwards are not seen. The async implementation runs on the runtime of its first poll within tokio. First polled anywhere else, it runs on the runtime of `lookup_runtime`, which the first such lookup builds and every later one shares. Either way it keeps that runtime's handle and is polled through `InTokioContext`, since hickory panics when a lookup it started within a runtime is polled outside of one (guarded by `async_lookup_keeps_the_runtime_of_its_first_poll`). That runtime is a multi-thread runtime, since whoever polls the lookup cannot drive a current-thread one, with a single worker, and it is never shut down: its worker thread lives as long as the process. A build which fails is not kept, and a process forked after the build builds its own, since the parent's worker thread does not survive the fork (guarded by `another_process_builds_its_own_lookup_runtime`). `Reactor` has no hook for resolution, so a Tokio reactor driven by a foreign executor carries its runtime into `tcp_connect_addr` only: the resolution step of `tcp_connect` is polled off tokio and runs on that runtime too. The blocking `std::net::ToSocketAddrs` one never blocks on the caller's runtime: each call builds a current-thread runtime and a resolver which live for that call, on a dedicated thread when the caller is within tokio, since `Handle::block_on` panics on a thread driving tasks. That runtime comes from a private helper rather than from the public `util::block_on_tokio`, whose fallback stays a multi-thread runtime, which callers may rely on for `block_in_place` or for spawned tasks to make progress. A `HickoryToSocketAddrs` built from a socket address (`FromStr`, `From<SocketAddr>`) keeps it in a private `literal` field and resolves to it without a resolver or a runtime, and so does a numeric host given to `new`, one whose `IntoName::to_ip` answers, with the port (`literal_addr`); any other host goes to the resolver. The literal is what carries a numeric IPv6 scope id, and only the async implementation can return it: the blocking one's public `Iter` type, `SocketAddrsFromIpAddrs<vec::IntoIter<IpAddr>>`, rebuilds addresses from an `IpAddr` and the port, so it answers a literal that this would alter with `InvalidInput` instead of dropping the scope. Named scopes (`%eth0`) are not parsed by std's `SocketAddr` and stay rejected by `FromStr`. The hickory context tests look up an `IntoName` probe which is not numeric and fails inside the resolver, before any query, once it has recorded where it ran. Unit tests build their resolvers from a configuration of their own (`resolver_builder` under `cfg(test)`) rather than the system's, whose only name server is a local socket that never answers.
