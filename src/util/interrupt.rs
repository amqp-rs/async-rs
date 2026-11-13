use std::io;

/// Run a synchronous I/O operation again for as long as it reports `Interrupted`.
///
/// futures-io forbids handing that error to an async caller, which has no reason to expect it.
/// `WouldBlock` is returned like any other outcome, for the reactor's readiness machinery to act
/// on.
pub(crate) fn retry_interrupted<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// The check every reactor's registered streams are tested with.
#[cfg(all(test, unix))]
pub(crate) mod test {
    use crate::traits::{Executor, Reactor};
    use crate::util::test::with_timeout;
    use futures_io::{AsyncRead, AsyncWrite};
    use std::{
        future::poll_fn,
        io::{self, IoSlice, IoSliceMut, Read, Write},
        os::unix::{
            io::{AsFd, AsRawFd, BorrowedFd, RawFd},
            net::UnixStream,
        },
        pin::Pin,
    };

    /// A socket whose every operation is interrupted twice before it goes through.
    struct Interrupting {
        socket: UnixStream,
        interruptions: u8,
    }

    impl Interrupting {
        fn interrupt<T>(
            &mut self,
            operation: impl FnOnce(&mut UnixStream) -> io::Result<T>,
        ) -> io::Result<T> {
            if self.interruptions < 2 {
                self.interruptions += 1;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.interruptions = 0;
            operation(&mut self.socket)
        }
    }

    // The vectored operations are std's default ones, which go through these.
    impl Read for Interrupting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.interrupt(|socket| socket.read(buf))
        }
    }

    impl Write for Interrupting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.interrupt(|socket| socket.write(buf))
        }

        fn flush(&mut self) -> io::Result<()> {
            self.interrupt(|socket| socket.flush())
        }
    }

    impl AsFd for Interrupting {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.socket.as_fd()
        }
    }

    impl AsRawFd for Interrupting {
        fn as_raw_fd(&self) -> RawFd {
            self.socket.as_raw_fd()
        }
    }

    /// Check the streams the runtime `make` builds registers: futures-io forbids handing
    /// `Interrupted` to an async caller, so a registered handle which reports it has to be asked
    /// again until it gives another outcome.
    pub(crate) fn interrupted_io_contract<R: Executor + Reactor>(
        make: impl FnOnce() -> R + Send + 'static,
    ) {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        peer.write_all(b"ping").unwrap();

        let read = with_timeout(move || {
            let runtime = make();
            let socket = Interrupting {
                socket,
                interruptions: 0,
            };
            let mut stream = runtime.register(socket).expect("register");
            runtime.block_on(async {
                let mut stream = Pin::new(&mut stream);

                let written = poll_fn(|cx| stream.as_mut().poll_write(cx, b"po")).await;
                assert_eq!(written.expect("write"), 2);
                let written = poll_fn(|cx| {
                    stream
                        .as_mut()
                        .poll_write_vectored(cx, &[IoSlice::new(b"ng")])
                })
                .await;
                assert_eq!(written.expect("vectored write"), 2);
                poll_fn(|cx| stream.as_mut().poll_flush(cx))
                    .await
                    .expect("flush");

                let mut buf = [0_u8; 4];
                let (head, tail) = buf.split_at_mut(2);
                let read = poll_fn(|cx| stream.as_mut().poll_read(cx, head)).await;
                assert_eq!(read.expect("read"), 2);
                let read = poll_fn(|cx| {
                    stream
                        .as_mut()
                        .poll_read_vectored(cx, &mut [IoSliceMut::new(tail)])
                })
                .await;
                assert_eq!(read.expect("vectored read"), 2);
                buf
            })
        });
        assert_eq!(&read, b"ping");

        let mut written = [0_u8; 4];
        peer.read_exact(&mut written).unwrap();
        assert_eq!(&written, b"pong");
    }
}
