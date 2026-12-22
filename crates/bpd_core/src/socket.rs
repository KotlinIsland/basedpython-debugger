//! a connection read by one thread and written by another
//!
//! ## why it is not two handles
//!
//! [`TcpStream::try_clone`] is the usual way to give each its own, and on
//! windows the second handle is one that **every process started after it
//! inherits**. std asks for one that is not, with `WSA_FLAG_NO_HANDLE_INHERIT`,
//! and windows does not take that flag for a duplicate — measured on windows
//! server with `GetHandleInformation`: a socket that was connected or accepted
//! is not inherited, and a clone of either is
//!
//! a connection is over for the other end when the last handle on it closes, so
//! a program started while a clone was open kept the connection open for as long
//! as it ran. bpd starts programs, and so does what it debugs: a client that had
//! hung up was still there, and a script it had left went on
//!
//! so there is one handle, and what is cloned is a reference to it. clippy
//! refuses `try_clone` everywhere — see `clippy.toml`

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// one end of a connection, which its clones share
///
/// the socket closes with the last of them. what is set on one of them — a
/// timeout, that it does not block — is set on them all, as it is for a
/// duplicated handle
#[derive(Debug, Clone)]
pub struct Socket(Arc<TcpStream>);

impl From<TcpStream> for Socket {
    fn from(stream: TcpStream) -> Self {
        Self(Arc::new(stream))
    }
}

impl Socket {
    /// whether there is something to read, without waiting for it
    ///
    /// `poll` with a timeout of nothing, rather than a peek given the smallest
    /// timeout a socket takes, because the smallest one is not small: a
    /// millisecond, and a peek given one took 1.3 ms at the median on macos
    /// where a look that does not wait takes 2 µs. that was paid on every look,
    /// and a front end looks before every message while a thread is held —
    /// measured as `scopes`, a request that never reaches the program, taking
    /// 3.5 ms instead of 0.45 ms. on windows, where a socket's timeout is
    /// rounded up to the system's clock, a peek given a millisecond took between
    /// 15 and 32 ms, and an editor's stack beside an agent's expression 80 ms
    ///
    /// nor by making the socket non-blocking for a peek: the writing end is the
    /// same socket, so a write from another thread in that window could be
    /// refused for a full buffer
    ///
    /// a hang-up or an error counts as readable, because it is: the read that
    /// follows is what reports it
    pub fn readable_now(&self) -> io::Result<bool> {
        self.ready(PollFlags::IN, Duration::ZERO)
    }

    /// whether there is room to write, waiting up to `patience` for it
    ///
    /// a connection that has failed counts as having room, for the same reason
    pub fn writable_within(&self, patience: Duration) -> io::Result<bool> {
        self.ready(PollFlags::OUT, patience)
    }

    fn ready(&self, wanted: PollFlags, patience: Duration) -> io::Result<bool> {
        #[cfg(unix)]
        let socket = std::os::fd::AsFd::as_fd(&*self.0);
        #[cfg(windows)]
        let socket = std::os::windows::io::AsSocket::as_socket(&*self.0);
        let patience = Timespec::try_from(patience)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        loop {
            let mut polled = [PollFd::from_borrowed_fd(socket, wanted)];
            match poll(&mut polled, Some(&patience)) {
                Ok(_) => return Ok(!polled[0].revents().is_empty()),
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Deref for Socket {
    type Target = TcpStream;

    fn deref(&self) -> &TcpStream {
        &self.0
    }
}

impl Read for Socket {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(into)
    }
}

impl Write for Socket {
    fn write(&mut self, from: &[u8]) -> io::Result<usize> {
        (&*self.0).write(from)
    }

    fn write_vectored(&mut self, from: &[io::IoSlice<'_>]) -> io::Result<usize> {
        (&*self.0).write_vectored(from)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_program_started_beside_a_connection_does_not_keep_it_open() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("a loopback port is free");
        let endpoint = listener.local_addr().expect("the listener is bound");
        let reading = Socket::from(TcpStream::connect(endpoint).expect("it is listening"));
        let writing = reading.clone();
        let (mut other, _) = listener.accept().expect("it connected");

        // one that ends only when it is told to, so it is running throughout
        let discovered = bpd_test::discovered();
        let interpreter = &discovered.require()[0].executable;
        let mut child = Command::new(interpreter)
            .args(["-c", "import sys; sys.stdin.read()"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("the interpreter was discovered by running it");
        drop((reading, writing));

        other
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("a connected socket takes a read timeout");
        let read = other.read(&mut [0]);
        drop(child.stdin.take());
        child.wait().expect("it was started here");
        assert_eq!(
            read.map_err(|error| error.kind()),
            Ok(0),
            "the connection outlived both its ends in a program that knows nothing of it"
        );
    }
}
