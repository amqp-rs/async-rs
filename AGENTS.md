# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Build / check
cargo check --all --bins --examples --tests --all-features

# Test
cargo test

# Lint
cargo clippy --all-features -- -W clippy::all
cargo fmt --all -- --check
```

MSRV is **1.88.0** (Rust edition 2024).

## Architecture

`async-rs` is a thin abstraction layer that lets downstream crates (primarily the amqp-rs ecosystem) write runtime-agnostic async code. It exposes a unified `Runtime<RK>` wrapper that delegates to whichever async runtime is enabled via Cargo features.

### Trait hierarchy

```
RuntimeKit (supertrait)
├── Executor  — spawn(), spawn_blocking(), block_on()
└── Reactor   — sleep(), interval(), tcp_connect_addr(), register()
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
| `hickory.rs` | Hickory DNS resolver | `hickory-dns` (tokio only) |

`RuntimeParts<E, R>` (`src/util/runtime.rs`) composes a separate `Executor` + `Reactor` into a `RuntimeKit`; this is how `AGERuntime` is built.

#### One tokio kit, one tokio runtime

`Tokio` can be handed both an owned `Runtime` and a `Handle`, and only the owned one can be driven by `block_on`, so the owned one wins whichever order the two were given in. `Tokio::bound_handle()` is the single place that decision is made: **every** entry point — `block_on`, `spawn`, `spawn_blocking`, `sleep`, `interval`, `register`, `tcp_connect_addr` — must resolve through it (or through `handle()`/`enter()`/`require_enter()`, which are built on it) rather than reading `self.handle` directly, or the kit ends up straddling two runtimes. Guarded by `one_kit_binds_everything_to_the_same_runtime`.

An *unbound* kit falls back to the ambient runtime, and when that fallback happens matters: `sleep` and `interval` capture their handle as they are constructed, so they resolve eagerly, while `tcp_connect_addr` only touches the reactor once polled, so it resolves inside `InTokioContext::poll`. Resolving connect eagerly condemns a future built on a plain thread even when a real runtime later polls it.

Whichever way a runtime turns out to be missing, the message is `NO_RUNTIME`: the entry points returning an `io::Result` report it, the rest panic with it, and none of them let tokio's own "there is no reactor running" out.

An owned tokio runtime is held by `OwnedRuntime`. Its final drop uses `shutdown_background` whenever a Tokio handle is current, avoiding tokio's panic on dropping a runtime from an async worker. This also includes a plain `Handle::enter()` scope, so the final drop may return before blocking tasks finish. On a plain thread, leave that scope before dropping the final owner, or call `TokioRuntime::shutdown_blocking()` with no other clones, if it must wait for blocking work. The explicit method returns the runtime unchanged when called from a Tokio task, including `spawn_blocking`, since waiting on its own blocking worker would deadlock. Call it from an ordinary thread, not a runtime worker or an active async executor. With no current Tokio handle, drop uses normal shutdown. Active reactors yield the first `interval` tick immediately, while `Noop` never yields one.

### Task lifecycle

`Task<I: TaskImpl>` (`src/util/task.rs`) wraps runtime-specific task handles. Dropping a `Task` **detaches** it (lets it run in the background); explicit `.cancel()` is required to abort. This is intentional — see the `Drop` impl.

Awaiting a `Task` yields its output, which leaves no room to report a failure, so on tokio, smol and async-global-executor a failed task **panics in the awaiting task**: one which panicked resumes its panic, and one which was canceled, or whose runtime went away, panics too. `Noop` is the exception — it runs nothing, so its tasks simply never complete. `.cancel()` takes `&mut self`, so awaiting afterwards is expressible and panics rather than failing to compile; the same goes for a `.cancel()` which was itself dropped before it completed, since it gives up the underlying handle on its first poll.

`.cancel()` itself is the other exception: it returns `Option<T>`, so on all three backends a task which panicked comes back as `None`, indistinguishable from one which was simply cancelled in time. That is a gap in the trait, not a backend bug — `async-task`'s own `FallibleTask` does the same — and closing it needs the output type to have room for a failure.

### Timeouts

`util::race` (`src/util/timeout.rs`) polls two futures of the same output in the calling task, the first one first, and drops the loser before returning. `util::timeout` races a future against `Reactor::sleep` and wraps its output in an `io::Result` whose only error is `TimedOut`; the inner output is not flattened. The sleep is created by the call, so a Tokio reactor needs its runtime then, and the deadline counts from the call on the Tokio, smol and async-io reactors, whose sleeps count from their creation; `Reactor::sleep` does not ask that of other implementations. The future is polled before the sleep: that keeps `Noop`, whose sleeps are ready at once, usable for futures that are ready on their first poll, and makes every other future time out immediately there. The returned future captures the reactor's type but not a borrow of it.

### Key patterns

- **Deref forwarding**: `Executor` and `Reactor` are auto-implemented for `Deref` targets, so `Arc<Runtime>`, `&Runtime`, etc. all work without extra boilerplate.
- **Feature-gated implementations**: Tokio, smol, async-io, and async-global-executor need features; `Noop` is always available. The default feature is `tokio`.
- **async-compat**: the tokio implementor wraps `TcpStream` in `async-compat` to satisfy `futures-io` trait bounds.
- **Platform-specific I/O** (`src/sys/`): `AsSysFd` covers Unix file descriptors and Windows sockets. Tokio's `register` supports Unix; the async-io reactor also supports Windows sockets.
- **Address traits**: sealed helper traits restrict the blanket `AsyncToSocketAddrs` implementations, while downstream types can implement `AsyncToSocketAddrs` directly.
- **Hickory lookups**: the async implementation of `HickoryToSocketAddrs` needs a tokio context and uses the shared resolver. The blocking `std::net::ToSocketAddrs` one never blocks on the caller's runtime: each call builds a runtime and a resolver which live for that call, on a dedicated thread when the caller is within tokio, since `Handle::block_on` panics on a thread driving tasks. The hickory tests resolve an `IntoName` probe standing for an IP literal, which needs no query, and unit tests build their resolvers from a configuration of their own (`resolver_builder` under `cfg(test)`) rather than the system's, whose only name server is a local socket that never answers.
