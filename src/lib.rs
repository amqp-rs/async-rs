#![deny(missing_docs, missing_debug_implementations, unsafe_code)]
#![warn(unreachable_pub, unused_qualifications, unused_lifetimes)]
#![warn(
    clippy::must_use_candidate,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]
#![allow(clippy::manual_async_fn)]

//! A Rust async runtime abstraction library.
//!
//! Provides a unified [`Runtime`] type and [`traits`] such as [`Executor`](traits::Executor),
//! [`Reactor`](traits::Reactor), and [`AsyncToSocketAddrs`](traits::AsyncToSocketAddrs) that
//! abstract over Tokio, smol, and async-global-executor. Features enable implementations and may
//! be combined. Applications choose a runtime when constructing [`Runtime`]; library crates can
//! use generic trait bounds to remain runtime-agnostic.
//!
//! # Feature flags
//!
//! | Flag | Notes |
//! |------|-------|
//! | `tokio` *(default)* | Tokio runtime |
//! | `smol` | smol executor |
//! | `async-global-executor` | Executor; combine with `async-io` for `AGERuntime` |
//! | `async-io` | async-io reactor (required by `smol`) |
//! | `hickory-dns` | Hickory DNS resolver (its lookups run on Tokio) |
//!
//! [`NoopRuntime`] is always available without a feature flag.
//!
//! Dropping the final owner of an owned Tokio runtime always starts a nonblocking shutdown,
//! wherever it happens: the drop does not wait for the runtime's tasks, and `spawn_blocking` work
//! can continue after it returns. Await work that must finish before dropping the final owner,
//! or call `TokioRuntime::shutdown_blocking()` to wait for blocking tasks. The method returns the
//! runtime if another clone still owns it or it is called from a Tokio task, including a
//! `spawn_blocking` task. Call it from an ordinary thread, not a runtime worker or an active
//! async executor.
//!
//! With `hickory-dns`, `HickoryToSocketAddrs` builds a resolver for each lookup and drops it once
//! answered, so no name-server connection or cached answer outlives the Tokio runtime that served
//! the lookup. The system resolver configuration and the hosts file are read once, by the first
//! lookup that can read them, and reused by every later one: edits made to them afterwards are not
//! seen. Its async lookups run on the Tokio runtime first polling them. First polled outside
//! Tokio, a lookup runs on a Tokio runtime with one worker thread, which the first such lookup
//! builds and every later one shares, for as long as the process lives; that is also where the
//! resolution step of `tcp_connect` on a Tokio reactor driven by another executor runs.
//! A numeric host resolves without a lookup, and so does a socket address, parsed from a string
//! or converted from a `SocketAddr`, which resolves to itself and so keeps a numeric IPv6 scope
//! id such as `[fe80::1%3]:5672` on the async path. The blocking `std::net::ToSocketAddrs`
//! implementation cannot return a scope id and rejects such an address; a named scope such as
//! `%eth0` does not parse.
//!
//! [`util::timeout`] bounds a future with a reactor sleep and reports an elapsed deadline as an
//! `io::ErrorKind::TimedOut` error around the future's unchanged output; [`util::race`] is the
//! two-future select beneath it. Neither spawns, and both drop the future that lost.
//! [`Reactor::tcp_connect_with_timeouts`](traits::Reactor::tcp_connect_with_timeouts) bounds a
//! connection the same way, with an optional limit for each resolved address and an optional
//! total deadline that also covers address resolution.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature="tokio")]
//! # {
//! use async_rs::{Runtime, TokioRuntime, traits::*};
//! use std::{io, time::Duration};
//!
//! async fn get_a(rt: &TokioRuntime) -> io::Result<u32> {
//!     rt.spawn_blocking(|| Ok(12)).await
//! }
//!
//! async fn get_b(rt: &TokioRuntime) -> io::Result<u32> {
//!     rt.spawn(async { Ok(30) }).await
//! }
//!
//! async fn tokio_main(rt: &TokioRuntime) -> io::Result<()> {
//!     let a = get_a(rt).await?;
//!     let b = get_b(rt).await?;
//!     rt.sleep(Duration::from_millis(500)).await;
//!     assert_eq!(a + b, 42);
//!     Ok(())
//! }
//!
//! fn main() -> io::Result<()> {
//!     let rt = Runtime::tokio()?;
//!     rt.block_on(tokio_main(&rt))
//! }
//! # }
//! ```
//!
//! Note that the `io::Result` above is the *task's own* output: awaiting a
//! [`Task`](util::Task) leaves no room to report that the task itself failed,
//! so a task which panicked resumes its panic in the awaiting task, and
//! awaiting one which was canceled, or whose runtime went away, panics too.

mod runtime;
pub use runtime::*;

pub mod traits;

mod implementors;
pub use implementors::*;

// Runs the README's example, which uses Tokio, as a doctest.
#[cfg(all(doctest, feature = "tokio"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

pub mod util;

mod sys;
