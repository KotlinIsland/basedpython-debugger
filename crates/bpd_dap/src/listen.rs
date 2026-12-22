//! the other transport DAP defines: the client connects to the adapter
//!
//! DAP has two, and stdio is only one of them. the other has the adapter
//! listening on a socket, which is what a client that did not spawn the adapter
//! needs — a script, a tooling integration, and the second session a
//! `startDebugging` reverse request asks a client to start
//!
//! ## a socket is not stdin
//!
//! a pipe has exactly one writer and whoever spawned the adapter chose it. a
//! listening socket has whoever gets there first, and **a DAP message runs the
//! debuggee's own code** — a breakpoint condition is an expression evaluated in
//! the program, so reaching this port is code execution as whoever started
//! `bpd`. two things follow, and neither is optional:
//!
//! - **loopback, and only loopback.** [`Listening::bind`] takes a port and
//!   nothing else, so there is no address for anything to widen: a wildcard
//!   bind is not expressible rather than merely defaulted away from
//! - **a token, checked before anything on the connection is acted on.**
//!   loopback is not a trust boundary — every local user reaches it, and so
//!   does every container sharing the network namespace. a browser tab is the
//!   sharper case: a page can `fetch` a same-origin-ignoring POST at
//!   `127.0.0.1` without a preflight, and this framing is HTTP shaped enough
//!   that a crafted request line and a `Content-Length` would deliver a whole
//!   DAP message. the token is what that page cannot obtain, because the same
//!   origin policy stops it reading any answer
//!
//! ## is this `bpd_protocol`'s handshake?
//!
//! it is the same *problem* — a loopback listener whose peer gets to run code —
//! and a deliberately different answer, because the peer is different.
//! `bpd_protocol` connects `bpd` to `bpd`: both ends are this build, so the
//! handshake can be magic bytes, an exact protocol version and 32 raw bytes,
//! and a peer that is not the agent is refused before it sends a frame
//!
//! here the peer is a **third party** that speaks DAP and nothing else. so the
//! token rides in the framing the transport already has — the header block is
//! `Name: value` lines and `Content-Length` was never the only one allowed —
//! and a client adds one header line rather than learning a second protocol.
//! the sizes match on purpose: 32 bytes from the operating system's randomness,
//! and a comparison that does not depend on how much of it was right
//!
//! the two tokens are separate values with separate lifetimes. this one
//! authenticates a client to the adapter; the agent's authenticates the
//! debuggee to the engine. sharing one would make a DAP client that has this
//! token able to open the debuggee's control plane directly
//!
//! ## a front end beside DAP
//!
//! a session is reached at one port with one token, whatever its client
//! speaks. a connection that names another protocol in its header block —
//! `X-Bpd-Protocol` — is authenticated exactly as a DAP client is, and then
//! handed to [`Beside`], which the `bpd` binary supplies: this crate knows
//! there may be another front end and nothing about what it says

use std::collections::BTreeMap;
use std::io::{self, BufReader, Cursor, Read as _, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bpd_core::socket::Socket;

use crate::session::{Failed, Launcher, Transport};
use crate::wire::{self, DAP, PROTOCOL_HEADER, TOKEN_HEADER, Writer};

/// how many bytes of randomness a session token is
///
/// the same as `bpd_protocol::TOKEN_LEN`, and not that constant: `bpd_dap`
/// depends on `bpd_core` alone, so that an adapter cannot be shaped by how the
/// engine happens to talk to the agent
const TOKEN_BYTES: usize = 32;

/// how long a connection has to present its token before it is dropped
///
/// without it a process that connects and says nothing holds the slot for as
/// long as it likes, and the client the person is waiting for is refused as
/// busy. a DAP client's first act is `initialize`, so this is generous
const PRESENTATION: Duration = Duration::from_secs(10);

/// what the list of open connections is only ever held to do
const SERVING: &str = "nothing panics holding the open connections: every path \
                       through it is one push or one shutdown";

/// how often the thread watching for more connections checks whether the first
/// client's session has ended
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// how often a later connection's reader looks up to see whether the session it
/// belongs to is over
///
/// **a `shutdown` does not reliably wake a blocking read on windows**, and that
/// is what the sessions beside the first one were ended with: the first client
/// disconnected, `bpd dap` shut every extra connection down, and the threads
/// serving them stayed blocked in a read that never returned. the adapter then
/// never exited — measured on every windows job, where the suite's watchdog
/// killed it and reported the exit code that kill produces
///
/// so a later connection's socket carries a read timeout, and
/// [`UntilTheSessionEnds`] turns a timeout into the end of the stream once the
/// session is over. unix does not need it and is not harmed by it: the same
/// wake happens, a few milliseconds after the `shutdown` that already worked
const SESSION_POLL: Duration = Duration::from_millis(50);

/// listening could not start, or the client connection failed
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// the port could not be bound
    #[error(
        "port {port} on 127.0.0.1 could not be bound. a port that is already in \
         use is the usual reason, and `--listen 0` binds one the operating \
         system chooses"
    )]
    Bind {
        /// the port that was asked for
        port: u16,
        /// what the operating system said
        #[source]
        source: io::Error,
    },

    /// there was no randomness to mint a session token from
    #[error(
        "this session's token could not be generated, and without one there is \
         nothing separating this adapter's client from any other process on \
         this machine"
    )]
    Token {
        /// what the operating system said
        #[source]
        source: io::Error,
    },

    /// the address that was bound could not be read back
    #[error(
        "the port that was bound could not be read back, so there is nothing to \
         tell a client to connect to"
    )]
    Endpoint {
        /// what the operating system said
        #[source]
        source: io::Error,
    },

    /// a connection could not be accepted
    #[error("a connection to 127.0.0.1:{port} could not be accepted")]
    Accept {
        /// the port being listened on
        port: u16,
        /// what the operating system said
        #[source]
        source: io::Error,
    },

    /// the session with the client that was admitted failed
    #[error("the session with the client that connected failed")]
    Client {
        /// what went wrong on the connection
        #[source]
        source: wire::Error,
    },
}

/// how much of a connection beside DAP is read ahead of whoever serves it
///
/// in chunks of [`AHEAD_BYTES`]. reading ahead is what notices that the client
/// has hung up while a call of its is being answered; the bound is what a
/// client that never stops sending is held to
const AHEAD: usize = 64;

/// the most one chunk of it is
const AHEAD_BYTES: usize = 8 << 10;

/// another front end, served beside DAP on the same port
///
/// a second way into the session the first DAP client opens, and never a first:
/// there is nothing to reach before a DAP client has arrived, and nothing after
/// it has gone
pub trait Beside: Sync {
    /// what a connection's `X-Bpd-Protocol` header says to reach it
    fn protocol(&self) -> &'static str;

    /// whether there is a session to join
    ///
    /// not before the DAP client has started a program, and always after: a
    /// connection made while this is false is refused rather than served
    fn ready(&self) -> bool;

    /// serve one connection until its client hangs up or the session is over
    ///
    /// # errors
    ///
    /// when the connection failed, which is said to whoever started the adapter
    fn serve(&self, connection: Connection) -> Result<(), Failed>;

    /// what a connection that is not served is told, in this protocol's framing
    fn refusal(&self, reason: &str) -> Vec<u8>;
}

/// what a connection beside DAP is told when there is nothing for it to join
const NOTHING_TO_JOIN: &str = "no DAP client has started a program here yet, and this connection \
                               joins the session of one. connect once it has";

/// how long a refused connection is given to read why before it is closed
///
/// a socket closed with something unread in it is reset, and a client that sent
/// its first request behind its header block would be told "connection reset"
/// rather than the reason. a client that has read the reason closes its end,
/// which ends this at once
const LINGER: Duration = Duration::from_millis(250);

/// how long a call that was being answered as the session ended has to be read
///
/// a client that is there reads it at once. one that has stopped reading would
/// hold the thread writing to it, and with it this process, for as long as it
/// kept its end open
const LAST_ANSWER: Duration = Duration::from_secs(1);

/// an admitted connection that speaks something other than DAP
pub struct Connection {
    /// what the client sends, from the byte after its header block
    pub input: Box<dyn io::Read + Send>,
    /// where its answers go
    pub output: Box<dyn Write + Send>,
    /// set once the client has hung up or the first DAP client's session is over
    ///
    /// either way nobody is owed what a call is still waiting for, so a call
    /// that waits looks at this. it is how a client abandons one
    pub over: Arc<AtomicBool>,
}

/// a loopback port serving the DAP clients of one debuggee
///
/// **one listener, one token, any number of sessions.** it used to serve exactly
/// one client and turn every other connection away, and that made it impossible
/// to honour the thing it exists to make possible: `startDebugging` asks a
/// client to open a second connection, and the adapter that sent it would have
/// been the thing refusing it
///
/// a token per child was the alternative and it is not better. the connection
/// being asked for is asked for by *this* adapter, to a client that has already
/// presented this token — a second one would be a second lifetime to get wrong
/// for a boundary that is already drawn
#[derive(Debug)]
pub struct Listening {
    listener: TcpListener,
    port: u16,
    token: String,
}

impl Listening {
    /// bind `port` on loopback, and mint the token a client has to present
    ///
    /// `0` binds a port the operating system chooses, which is the only way to
    /// start a listener without racing something else for a number.
    /// [`Listening::announcement`] is how the port that was really bound gets
    /// back to whoever needs it
    ///
    /// there is no address parameter, and that is the security decision rather
    /// than an omission: see the module documentation
    pub fn bind(port: u16) -> Result<Self, Error> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .map_err(|source| Error::Bind { port, source })?;
        let bound = listener
            .local_addr()
            .map_err(|source| Error::Endpoint { source })?;

        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(|source| Error::Token {
            source: io::Error::other(source),
        })?;
        let mut token = String::with_capacity(TOKEN_BYTES * 2);
        for byte in bytes {
            use std::fmt::Write as _;
            write!(token, "{byte:02x}").expect("writing to a string cannot fail");
        }

        Ok(Self {
            listener,
            port: bound.port(),
            token,
        })
    }

    /// the one line a client reads to learn where to connect and what to present
    ///
    /// json on one line, because the thing that reads it is a script and the
    /// alternative is parsing prose. it carries the token, so whoever can read
    /// this adapter's stdout is whoever can drive it — which is the same
    /// relationship a spawned adapter's stdin already has
    ///
    /// `protocols` is what a connection may name in its `X-Bpd-Protocol`
    /// header, so that a client learns what this bpd serves here before it asks
    pub fn announcement(&self, beside: &dyn Beside) -> String {
        serde_json::json!({
            "listening": {
                "host": Ipv4Addr::LOCALHOST.to_string(),
                "port": self.port,
                "header": TOKEN_HEADER,
                "token": self.token,
                "protocol_header": PROTOCOL_HEADER,
                "protocols": [DAP, beside.protocol()],
            }
        })
        .to_string()
    }

    /// serve every client that presents this session's token
    ///
    /// returns when the **first** client hangs up or disconnects, exactly as
    /// the stdio transport does when its one client goes. that client is the
    /// one that launched the program, and a debuggee whose original session
    /// has ended is a program with nothing watching it — so the rest go with
    /// it rather than being left driving a process the launcher has abandoned
    ///
    /// the later connections are the ones a `startDebugging` reverse request
    /// asked for: a debugged fork is a session of the **same** debuggee, and
    /// what makes that possible is that `launcher` is shared rather than one
    /// per connection. a connection that fails to authenticate is turned away
    /// and the listener keeps waiting: if a bad connection ended the adapter,
    /// anything that could reach the port could stop the session the person was
    /// starting. `say` is where the person running `bpd` is told about each one
    ///
    /// takes `self` by value: one listener is one debuggee, and the listener is
    /// left non-blocking behind this
    ///
    /// what it returns is what the program the first client launched exited
    /// with, when bpd read one — see [`crate::serve`]
    pub fn serve(
        self,
        launcher: &(dyn Launcher + Sync),
        say: &(dyn Fn(&str) + Send + Sync),
        beside: &dyn Beside,
    ) -> Result<Option<std::process::ExitStatus>, Error> {
        let first = loop {
            let (stream, peer) = self.listener.accept().map_err(|source| Error::Accept {
                port: self.port,
                source,
            })?;
            let stream = Socket::from(stream);
            match self.admit(&stream, beside) {
                Ok(admitted) if admitted.beside => say(&turn_away(
                    &stream,
                    peer,
                    &Refusal {
                        beside: true,
                        reason: NOTHING_TO_JOIN.to_string(),
                    },
                    beside,
                )),
                Ok(admitted) => break (stream, admitted),
                Err(refusal) => say(&turn_away(&stream, peer, &refusal, beside)),
            }
        };

        self.hold(launcher, say, beside, first.0, first.1)
    }

    /// read the first message's headers and check the token on them
    ///
    /// the headers come back so the caller can put them in front of the rest of
    /// the stream: authenticating costs the client nothing, and the message it
    /// authenticated with is the `initialize` it was going to send anyway
    fn admit(&self, stream: &Socket, beside: &dyn Beside) -> Result<Admitted, Refusal> {
        // a client waits on each answer before it asks again, and nagle would
        // hold an answer back until the client acknowledged the one before it,
        // which linux delays by up to 40ms. the control connection to the
        // agent is set the same way, for the same reason
        stream
            .set_nodelay(true)
            .map_err(|error| format!("the connection would not take `TCP_NODELAY`: {error}"))?;
        let reading = stream.clone();
        reading
            .set_read_timeout(Some(PRESENTATION))
            .map_err(|error| format!("the connection would not take a read timeout: {error}"))?;

        let mut buffered = BufReader::new(reading);
        let presented = wire::authenticate(&mut buffered, &self.token).map_err(|refused| {
            let reason = match &refused.error {
                // a connection that presents nothing is indistinguishable from
                // one that is slow, right up until it is not. saying which
                // deadline it missed is what makes that actionable
                wire::Error::Connection { source }
                    if matches!(
                        source.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    format!(
                        "the connection presented no `{TOKEN_HEADER}` header within \
                         {PRESENTATION:?}, so it was dropped and this adapter went back \
                         to waiting"
                    )
                }
                error => crate::describe(error),
            };
            Refusal {
                beside: refused
                    .protocol
                    .is_some_and(|asked| asked.eq_ignore_ascii_case(beside.protocol())),
                reason,
            }
        })?;
        let beside = match presented.protocol {
            None => false,
            Some(asked) if asked.eq_ignore_ascii_case(beside.protocol()) => true,
            Some(asked) => {
                return Err(crate::describe(&wire::Error::UnknownProtocol {
                    asked,
                    spoken: vec![DAP, beside.protocol()],
                })
                .into());
            }
        };

        // the session spends most of its life waiting for the program, and a
        // read that timed out would end it. the deadline was for the handshake
        // and it is over
        buffered
            .get_ref()
            .set_read_timeout(None)
            .map_err(|error| format!("the connection's read timeout would not clear: {error}"))?;

        Ok(Admitted {
            headers: presented.raw,
            buffered,
            beside,
        })
    }

    /// serve the first client, and every later connection beside it
    fn hold(
        &self,
        launcher: &(dyn Launcher + Sync),
        say: &(dyn Fn(&str) + Send + Sync),
        beside: &dyn Beside,
        stream: Socket,
        admitted: Admitted,
    ) -> Result<Option<std::process::ExitStatus>, Error> {
        self.listener
            .set_nonblocking(true)
            .map_err(|source| Error::Accept {
                port: self.port,
                source,
            })?;

        let ended = Arc::new(AtomicBool::new(false));
        let cut = Arc::new(AtomicBool::new(false));
        let transport = self.transport();
        // scoped, so `say` and `launcher` can be borrowed rather than owned:
        // what the later connections serve is a session of the **same**
        // debuggee, which is the thing the launcher holds
        std::thread::scope(|scope| {
            let more = scope.spawn(|| {
                let later = Later {
                    listening: self,
                    ended: &ended,
                    cut: &cut,
                    launcher,
                    say,
                    beside,
                    transport: &transport,
                };
                admit_the_rest(&later, &self.listener);
            });

            let input = Cursor::new(admitted.headers).chain(admitted.buffered);
            let served =
                crate::adapter::serve(launcher, Box::new(input), Box::new(stream), &transport);

            ended.store(true, Ordering::Relaxed);
            match more.join() {
                Ok(()) => served.map_err(|source| Error::Client { source }),
                // a panic there means a client that was told to start a session
                // was left waiting on a socket nothing answers, which is the
                // hang this exists to rule out. it is carried rather than
                // summarised
                Err(panicked) => std::panic::resume_unwind(panicked),
            }
        })
    }

    /// what a second session of this debuggee is told to connect to
    fn transport(&self) -> Transport {
        Transport::Listening {
            host: Ipv4Addr::LOCALHOST.to_string(),
            port: self.port,
            header: TOKEN_HEADER,
            token: self.token.clone(),
        }
    }
}

/// a later connection's reading end, which stops when the session does
///
/// every read is bounded by [`SESSION_POLL`], and a timeout is answered by
/// looking at whether the first client has gone: while it has not, the read is
/// retried and nothing is lost — the timeout took nothing off the stream —
/// and once it has, this reports the end of the stream, which is what the wire
/// reader already treats as a session ending cleanly
///
/// it exists because `shutdown` is not enough on windows. it is **not** a
/// deadline on the session: a connection with something to say is answered the
/// moment it says it, exactly as before
struct UntilTheSessionEnds {
    reading: Socket,
    ended: Arc<AtomicBool>,
}

impl io::Read for UntilTheSessionEnds {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.reading.read(into) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if self.ended.load(Ordering::Relaxed) {
                        return Ok(0);
                    }
                }
                answered => return answered,
            }
        }
    }
}

/// a later connection's writing end, which stops when the session has
///
/// a client that has stopped reading blocks the thread writing to it once the
/// buffers between them are full, and **on windows no `shutdown` wakes one** —
/// measured with each half and with both, and the adapter then never exited. so
/// nothing is written until there is room for it, and while there is none this
/// looks at whether the connection has been cut
struct UntilItIsCut {
    writing: Socket,
    cut: Arc<AtomicBool>,
}

impl Write for UntilItIsCut {
    fn write(&mut self, from: &[u8]) -> io::Result<usize> {
        while !self.cut.load(Ordering::Relaxed) {
            if self.writing.writable_within(SESSION_POLL)? {
                // no more than there is sure to be room for: a blocking write
                // of the whole of a long answer waits for the whole of it
                return self.writing.write(&from[..from.len().min(AHEAD_BYTES)]);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the session ended with the client reading nothing",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writing.flush()
    }
}

/// a connection that presented this session's token
struct Admitted {
    /// the first message's header bytes, exactly as they arrived
    headers: Vec<u8>,
    /// the rest of the connection, with whatever was read past the headers
    buffered: BufReader<Socket>,
    /// whether it asked for the front end beside DAP rather than for DAP
    beside: bool,
}

/// why a connection is not served, and whose framing it reads
struct Refusal {
    /// whether it asked for the front end beside DAP
    beside: bool,
    /// why
    reason: String,
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        Self {
            beside: false,
            reason,
        }
    }
}

/// serve an admitted connection that speaks the protocol beside DAP
///
/// its client is read on a thread of its own rather than by whoever answers it,
/// because what answers it may be waiting for the program for as long as a
/// deadline allows, and a client that hung up meanwhile has nobody to be
/// answered to
fn serve_beside(
    beside: &dyn Beside,
    mut input: impl io::Read + Send,
    output: UntilItIsCut,
) -> Result<(), Failed> {
    let over = Arc::new(AtomicBool::new(false));
    let closing = output.writing.clone();
    let (ahead, chunks) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(AHEAD);
    std::thread::scope(|scope| {
        let reading = Arc::clone(&over);
        scope.spawn(move || {
            loop {
                let mut chunk = vec![0; AHEAD_BYTES];
                let read = match input.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        chunk.truncate(read);
                        Ok(chunk)
                    }
                    Err(error) if bpd_core::peer_is_gone(&error) => break,
                    Err(error) => Err(error),
                };
                let failed = read.is_err();
                // refused once the serving end is done, and then there is
                // nobody to read for
                if ahead.send(read).is_err() || failed {
                    break;
                }
            }
            reading.store(true, Ordering::Relaxed);
        });
        let served = beside.serve(Connection {
            input: Box::new(Ahead {
                chunks,
                chunk: Cursor::default(),
            }),
            output: Box::new(output),
            over: Arc::clone(&over),
        });
        // the thread above may be blocked in a read of a client that is still
        // there, and this is what ends it. a client that has gone has nothing
        // to shut down, and says so here
        let shut = closing.shutdown(Shutdown::Both);
        drop(shut);
        served
    })
}

/// say nothing more on a refused connection, and read what is left of it for up
/// to [`LINGER`]
///
/// a failure anywhere here is the client having gone, which is what this waits
/// for
fn linger(mut stream: &TcpStream) {
    let until = Instant::now() + LINGER;
    if stream.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let mut unread = [0; 1024];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        // a timeout of zero is not one the operating system takes
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return;
        }
        match stream.read(&mut unread) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// the reading end of what [`serve_beside`] read ahead
struct Ahead {
    chunks: std::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    chunk: Cursor<Vec<u8>>,
}

impl io::Read for Ahead {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.chunk.read(into)?;
            if read > 0 || into.is_empty() {
                return Ok(read);
            }
            match self.chunks.recv() {
                Ok(chunk) => self.chunk = Cursor::new(chunk?),
                // the client hung up, and everything it sent has been read
                Err(_) => return Ok(0),
            }
        }
    }
}

/// serve every connection that arrives while the first client is being served
///
/// each is a session of the same debuggee, on a thread of its own, and each is
/// authenticated the same way the first was. a connection that cannot present
/// the token is dropped and the listener goes on waiting
///
/// **the authentication happens on the connection's own thread**, not here.
/// [`Listening::admit`] waits up to [`PRESENTATION`] for a token, and doing that
/// on the accept loop would let anything that can reach the port hold up the
/// session a `startDebugging` reverse request asked a client to start — by
/// connecting and saying nothing. that is the same slot-holding this used to
/// refuse a second client to prevent, and it is what has to stay prevented now
/// that a second client is the point
///
/// the threads are scoped to this one, so when the first client goes every
/// session it opened is waited for rather than abandoned mid-write — and it is
/// **shut down** first. a later session's thread is blocked reading its own
/// client, which would never return on its own, and a debuggee whose original
/// client has gone is a program with nothing watching it: the adapter does not
/// outlive the client that launched, and neither does anything it opened
fn admit_the_rest(later: &Later<'_>, listener: &TcpListener) {
    // every later connection being served, so that each can be shut down when
    // the first client goes. a `shutdown` is what ends the read its thread is
    // blocked in; nothing else in this process can reach that thread
    let open = Open::default();
    let mut accepted = 0;

    std::thread::scope(|scope| {
        while !later.ended.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let open = &open;
                    accepted += 1;
                    let number = accepted;
                    scope.spawn(move || later.serve(open, number, stream.into(), peer));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL);
                }
                Err(error) => {
                    // nothing was accepted and nothing was refused, so the loop
                    // keeps going: an exhausted descriptor table is a state a
                    // machine gets out of, and stopping here would turn it into
                    // a port that queues silently forever
                    (later.say)(&format!(
                        "a connection could not be accepted while a client was \
                         being served: {error}"
                    ));
                    std::thread::sleep(ACCEPT_POLL);
                }
            }
        }

        // the first client has gone, so every session it opened goes with it.
        // a failure here is nothing to report: the connection is being ended
        // and one that was already closed is the request already satisfied
        for (connection, how) in open.0.lock().expect(SERVING).values() {
            let shut = connection.shutdown(*how);
            drop(shut);
        }
        // the ones that still had something to say have had a chance to
        let until = Instant::now() + LAST_ANSWER;
        while Instant::now() < until && !open.0.lock().expect(SERVING).is_empty() {
            std::thread::sleep(ACCEPT_POLL);
        }
        later.cut.store(true, Ordering::Relaxed);
        // and one already in a write that found less room than it was told of.
        // the writing half by name: macos answers a shutdown of both halves of a
        // socket whose reading half is already shut with `ENOTCONN`, and leaves
        // a write blocked in it blocked
        for (connection, _) in open.0.lock().expect(SERVING).values() {
            let shut = connection.shutdown(Shutdown::Write);
            drop(shut);
        }
    });
}

/// what every connection after the first is served with
struct Later<'a> {
    listening: &'a Listening,
    ended: &'a Arc<AtomicBool>,
    /// set once the last answers have had their time to be read
    cut: &'a Arc<AtomicBool>,
    launcher: &'a (dyn Launcher + Sync),
    say: &'a (dyn Fn(&str) + Send + Sync),
    beside: &'a dyn Beside,
    transport: &'a Transport,
}

impl Later<'_> {
    /// admit one, and serve it until it or the first client's session is over
    fn serve(&self, open: &Open, number: u64, stream: Socket, peer: SocketAddr) {
        let Self {
            listening,
            ended,
            cut,
            launcher,
            say,
            beside,
            transport,
        } = *self;
        // the listener this was accepted from is non-blocking,
        // and on the BSDs — macos among them — an accepted
        // socket **inherits** that flag where on linux it does
        // not. a connection left non-blocking answers every
        // read with `EAGAIN`, which the adapter reads as the
        // client having failed the instant it connected
        if let Err(error) = stream.set_nonblocking(false) {
            say(&turn_away(
                &stream,
                peer,
                &format!(
                    "the connection would not go back to blocking, so \
                     nothing could be read from it: {error}"
                )
                .into(),
                beside,
            ));
            return;
        }
        // what it is shut down through, without which it would hold the adapter
        // open after its client had gone
        let kept = open.keep(number, stream.clone());

        let admitted = match listening.admit(&stream, beside) {
            Ok(admitted) => admitted,
            Err(refusal) => {
                say(&turn_away(&stream, peer, &refusal, beside));
                return;
            }
        };

        // this connection's reads are bounded so that the end
        // of the **first** client's session can reach a thread
        // blocked in one. `shutdown` alone does not do that on
        // windows, and the adapter never exited
        // **whatever was read past the headers comes with it.**
        // `into_inner` drops a `BufReader`'s buffer, and the
        // first message's body is usually in it — one segment
        // carries the whole message. taken out first, replayed
        // below, and the session reads exactly what arrived
        let waiting = admitted.buffered.buffer().to_vec();
        let reading = admitted.buffered.into_inner();
        if let Err(error) = reading.set_read_timeout(Some(SESSION_POLL)) {
            say(&turn_away(
                &stream,
                peer,
                &format!(
                    "the connection would not take a read timeout, so \
                     the session could not be ended with the first \
                     client's: {error}"
                )
                .into(),
                beside,
            ));
            return;
        }
        let rest = Cursor::new(waiting).chain(UntilTheSessionEnds {
            reading,
            ended: Arc::clone(ended),
        });
        let output = UntilItIsCut {
            writing: stream,
            cut: Arc::clone(cut),
        };
        if admitted.beside {
            if !beside.ready() {
                say(&turn_away(
                    &output.writing,
                    peer,
                    &Refusal {
                        beside: true,
                        reason: NOTHING_TO_JOIN.to_string(),
                    },
                    beside,
                ));
                return;
            }
            kept.answers_on_its_way_out();
            if let Err(error) = serve_beside(beside, rest, output) {
                say(&format!(
                    "the {} connection from {peer} failed: {}",
                    beside.protocol(),
                    crate::describe(error.as_ref())
                ));
            }
            return;
        }
        let input = Cursor::new(admitted.headers).chain(BufReader::new(rest));
        let served = crate::adapter::serve(launcher, Box::new(input), Box::new(output), transport);
        if let Err(error) = served {
            // it is one session of several, so this is not the
            // adapter's outcome. saying nothing would leave a
            // session that ended badly invisible
            say(&format!(
                "the session with the client from {peer} failed: {}",
                crate::describe(&error)
            ));
        }
    }
}

/// the later connections being served, and which half of each is shut down
/// when the first client goes
#[derive(Default)]
struct Open(Mutex<BTreeMap<u64, (Socket, Shutdown)>>);

impl Open {
    fn keep(&self, number: u64, connection: Socket) -> Kept<'_> {
        let shutting = (connection, Shutdown::Both);
        self.0.lock().expect(SERVING).insert(number, shutting);
        Kept { open: self, number }
    }
}

/// one of them, for as long as it is being served
///
/// a socket is closed when its last handle is, and [`Open`] holds one. kept past
/// the end of the serving, it would leave a client that was refused or has
/// finished waiting on a connection nobody is at, and a client that makes one
/// connection for each call would have this process hold every one of them
struct Kept<'a> {
    open: &'a Open,
    number: u64,
}

impl Kept<'_> {
    /// shut only the reading half: a call that was waiting is answered that the
    /// session is over, and the answer still has to go
    fn answers_on_its_way_out(&self) {
        if let Some((_, how)) = self.open.0.lock().expect(SERVING).get_mut(&self.number) {
            *how = Shutdown::Read;
        }
    }
}

impl Drop for Kept<'_> {
    fn drop(&mut self) {
        self.open.0.lock().expect(SERVING).remove(&self.number);
    }
}

/// tell a connection why it is not being served, and describe that for the log
///
/// the reason goes out as an `output` event, which is the only message DAP
/// lets an adapter send unprompted — there is no request to answer, because a
/// refused connection has not sent one this adapter would act on. the stream is
/// closed by the drop that follows
///
/// a connection that asked for the protocol beside DAP is told in that one's
/// framing instead, because it reads no other
fn turn_away(
    mut stream: &TcpStream,
    peer: SocketAddr,
    refusal: &Refusal,
    beside: &dyn Beside,
) -> String {
    let reason = &refusal.reason;
    let told = if refusal.beside {
        stream
            .write_all(&beside.refusal(reason))
            .map_err(|source| wire::Error::Connection { source })
    } else {
        Writer::new(stream).event(
            "output",
            &serde_json::json!({ "category": "console", "output": format!("{reason}\n") }),
        )
    };
    if told.is_ok() {
        linger(stream);
    }
    match told {
        Ok(()) => format!("refused a connection from {peer}: {reason}"),
        Err(error) => format!(
            "refused a connection from {peer}: {reason} — and it hung up before it \
             could be told: {error}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_to_a_client_that_reads_nothing_ends_when_it_is_cut() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("a loopback port is free");
        let endpoint = listener.local_addr().expect("the listener is bound");
        let client = TcpStream::connect(endpoint).expect("it is listening");
        let (stream, _) = listener.accept().expect("it connected");
        let cut = Arc::new(AtomicBool::new(false));
        let mut writing = UntilItIsCut {
            writing: stream.into(),
            cut: Arc::clone(&cut),
        };

        // more in one go than the buffers between them hold, and for ever
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let answer = vec![0; 4 << 20];
            let ended = loop {
                if let Err(error) = writing.write_all(&answer) {
                    break error.kind();
                }
            };
            tell.send(ended).expect("the test is waiting for it");
        });
        let early = told.recv_timeout(Duration::from_secs(1));
        assert!(early.is_err(), "it ended with nobody cutting it: {early:?}");
        cut.store(true, Ordering::Relaxed);
        assert_eq!(
            told.recv_timeout(Duration::from_secs(10)),
            Ok(io::ErrorKind::ConnectionAborted),
            "a write that was cut went on"
        );
        drop(client);
    }

    /// a front end that is only ever named
    struct Named;

    impl Beside for Named {
        fn protocol(&self) -> &'static str {
            "other"
        }

        fn ready(&self) -> bool {
            false
        }

        fn serve(&self, _: Connection) -> Result<(), Failed> {
            unreachable!("nothing connects to a listener that is only announced")
        }

        fn refusal(&self, reason: &str) -> Vec<u8> {
            reason.as_bytes().to_vec()
        }
    }

    #[test]
    fn an_announcement_names_the_port_that_was_really_bound() {
        let listening = Listening::bind(0).expect("loopback binds an arbitrary port");
        let announced: serde_json::Value = serde_json::from_str(&listening.announcement(&Named))
            .expect("the announcement is json");

        assert_eq!(announced["listening"]["host"], "127.0.0.1");
        assert_eq!(announced["listening"]["header"], TOKEN_HEADER);
        assert_eq!(
            announced["listening"]["protocol_header"], PROTOCOL_HEADER,
            "a client learns how to ask for the front end beside DAP"
        );
        assert_eq!(
            announced["listening"]["protocols"],
            serde_json::json!(["dap", "other"])
        );

        // the whole point of binding zero: the number that comes back is the one
        // a client can connect to, so nothing has to guess and then race
        let port = announced["listening"]["port"]
            .as_u64()
            .expect("a port is a number");
        assert_ne!(
            port, 0,
            "a client cannot connect to the port that means any"
        );
        assert_eq!(
            u16::try_from(port).expect("a port is sixteen bits"),
            listening
                .listener
                .local_addr()
                .expect("a bound listener has an address")
                .port()
        );
    }

    #[test]
    fn two_listeners_do_not_share_a_token() {
        let one = Listening::bind(0).expect("loopback binds an arbitrary port");
        let other = Listening::bind(0).expect("loopback binds an arbitrary port");
        assert_ne!(
            one.token, other.token,
            "a token minted per session is what stops one session's client \
             driving another's"
        );
        assert_eq!(one.token.len(), TOKEN_BYTES * 2, "hex is two per byte");
    }

    #[test]
    fn a_bound_port_that_is_taken_names_the_port_rather_than_the_errno() {
        let taken = Listening::bind(0).expect("loopback binds an arbitrary port");
        let error = Listening::bind(taken.port).expect_err("that port is this test's");

        let said = error.to_string();
        assert!(said.contains(&taken.port.to_string()), "said {said}");
        assert!(
            said.contains("--listen 0"),
            "the refusal has to say what to do instead, and said {said}"
        );
    }
}
