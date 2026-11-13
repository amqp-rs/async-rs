use super::interrupt::retry_interrupted;
use crate::sys::AsSysFd;
use std::{
    fmt,
    io::{self, IoSlice, IoSliceMut, Read, Write},
};

/// A synchronous IO handle
///
/// Its reads, writes and flushes run again for as long as the handle it wraps reports
/// `Interrupted`, which futures-io forbids handing to an async caller: the async-io based
/// reactors register streams through it.
pub struct IOHandle<H: Read + Write + AsSysFd + Send + 'static>(pub(crate) H);

impl<H: Read + Write + AsSysFd + Send + 'static> IOHandle<H> {
    /// Instantiate a new IO handle
    pub fn new(io: H) -> Self {
        Self(io)
    }
}

impl<H: Read + Write + AsSysFd + Send + 'static> Read for IOHandle<H> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        retry_interrupted(|| self.0.read(buf))
    }

    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        retry_interrupted(|| self.0.read_vectored(bufs))
    }

    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        self.0.read_to_end(buf)
    }

    fn read_to_string(&mut self, buf: &mut String) -> io::Result<usize> {
        self.0.read_to_string(buf)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact(buf)
    }
}

impl<H: Read + Write + AsSysFd + Send + 'static> Write for IOHandle<H> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        retry_interrupted(|| self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        retry_interrupted(|| self.0.flush())
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        retry_interrupted(|| self.0.write_vectored(bufs))
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write_all(buf)
    }

    fn write_fmt(&mut self, fmt: fmt::Arguments<'_>) -> io::Result<()> {
        self.0.write_fmt(fmt)
    }
}

impl<H: Read + Write + AsSysFd + Send + 'static> fmt::Debug for IOHandle<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("IOHandle").finish()
    }
}

// SAFETY: IOHandle wraps a raw I/O handle (H: AsSysFd). All I/O goes through
// the inner H, which itself implements Read + Write, so async-io can safely
// issue syscalls on the borrowed fd without data races.
#[allow(unsafe_code)]
#[cfg(feature = "async-io")]
unsafe impl<H: Read + Write + AsSysFd + Send + 'static> async_io::IoSafe for IOHandle<H> {}
