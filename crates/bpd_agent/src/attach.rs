//! the control connection to the engine
//!
//! this module is transport only: it connects, it holds the socket, and it
//! serialises access to it. what a stop *means* is [`crate::stops`]'s problem,
//! because deciding it needs the interpreter and this does not
//!
//! ## why a thread of its own reads it
//!
//! a stop holds one thread and leaves the rest of the program running, so
//! several threads can be held at once and the engine has to be able to talk to
//! any of them. if a held thread read the connection itself, a second held
//! thread would have to wait for the first to be finished with it — and a
//! thread waiting on the debugger is a thread that is not running, which is the
//! opposite of what the model promises
//!
//! so a rust thread owns the reading end and routes each request to the thread
//! it is addressed to. while the program has a thread it never touches the
//! interpreter: everything that needs the GIL is answered on a python thread that
//! bpd is already holding, because evaluating an expression anywhere else would run
//! the program's code on the wrong thread and quietly report another thread's
//! `threading.current_thread()`. once no thread of the program's is left it does what
//! is still queued itself, and nothing can be waiting on it then — see
//! `crate::unheld::finish`
//!
//! ## it is not on the process while it forks
//!
//! since 3.12 cpython counts the process's **operating system** threads at
//! `os.fork()` and raises a `DeprecationWarning` when there is more than one —
//! and a program can put that in its own data with
//! `warnings.catch_warnings(record=True)`, not only on its stderr. this thread
//! is registered with nothing, so `threading.active_count()` and
//! `threading.enumerate()` are the same under bpd as without it, and the count
//! cpython takes is the one place its existence shows
//!
//! so it does not exist across a fork. it stands down inside `fork()` itself, once
//! there is nothing left that the fork can wait for, and `after_in_parent=…` starts
//! it again, which is [`crate::forks`]'s doing and [`stand_down_for_a_fork`] and [`resume_reading`]'s work.
//! the one time it stays is while a thread is held, which it is what lets go: the program
//! has another thread of its own then, and is warned with or without this one.
//! the count cpython takes is after every `before` handler has run and, since
//! python/cpython#137109, before every `after_in_parent` one does — measured on 3.13,
//! 3.14, 3.15 and a free-threaded 3.14, from both sides: a thread stopped in a `before` handler
//! is not counted, and one started in an `after_in_parent` handler is not
//! either. the thread that writes the trace stream — [`crate::stream`] — is
//! stood down and put back in the same two places, and waits the same way:
//! [`awaited`] is the one wait both make
//!
//! it goes and comes back the same way once more, when the thread the session was
//! opened on ends — see [`crate::last_thread`]

use std::io;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

#[cfg(unix)]
use rustix::event::PollFlags;

use bpd_core::socket::Socket;
use bpd_protocol::message::{FromAgent, FromEngine};
use bpd_protocol::{TOKEN_LEN, frame, message};

use crate::cells::{ForkCell, Replaceable};
use crate::own_thread::{self, OwnThread};
use crate::stops;

/// the exit code used when the debugger disappears mid-session
///
/// borrowed from `EX_SOFTWARE`. any exit code is a lie of some kind here; what
/// matters is that the debuggee does **not** carry on running unobserved after
/// the thing that was supposed to be watching it has gone
const ENGINE_LOST: i32 = 70;

/// the writing end, or nothing before `attach`
///
/// in a [`ForkCell`] because a program thread can be inside [`send`], holding
/// it across a socket write, while another thread of the same process calls
/// `os.fork()` — there is no GIL on a free-threaded build to keep the two
/// apart. the child's copy would then be locked by a thread the fork did not
/// keep
static WRITER: ForkCell<Option<Socket>> = ForkCell::new(no_writer);

/// what the writing end is before `attach`, and in a forked child
const fn no_writer() -> Option<Socket> {
    None
}

/// whether this side has ended the session, so that the other end closing is no loss
///
/// the reader thread treats a closed connection as the debugger vanishing, which is
/// right for as long as the program has a thread. the engine hangs up in turn when it
/// has read the end of this side, and exiting 70 for that would report a failure where
/// there was none. so it is set where this side ends the session and nowhere before:
/// a main thread that has run off the end of the program is not that
static FINISHED: AtomicBool = AtomicBool::new(false);

/// whether this side has hung up, so that nothing more is written
///
/// windows only, and read in [`send`] under the writing end's lock, so a frame
/// is either written whole before the hang-up or not at all. see [`hang_up`]
#[cfg(windows)]
static HUNG_UP: AtomicBool = AtomicBool::new(false);

/// whether this process has given up the session it inherited
///
/// set in a forked child, and in a program bpd attached to once it has been given back,
/// so it is false for the whole of a session and false everywhere on a platform that has
/// no `fork`. a fork copies the descriptors of the control connection and **not** the thread
/// that reads them, so a child that went on being a debuggee would write frames
/// into a socket another process owns, interleaved with that process's own, and
/// would wait for answers nothing can send
///
/// an atomic rather than anything larger because of where it is read: in a
/// forked child, and in [`send`] *before* the writing end is locked. a fork
/// handler that had to take a lock to find out whether this process still owns
/// a session would be waiting on whatever a thread the fork did not keep was
/// holding. see [`crate::forks`] and [`crate::cells`]
static DETACHED: AtomicBool = AtomicBool::new(false);

/// every descriptor this session opened in the debuggee
///
/// [`attach`] makes one socket, which the reader thread and whoever writes
/// share, and a socket pair the reader thread is woken through. a fork copies
/// all three. the numbers are kept because a forked child has to close all three
/// and can reach none of them: the writing end is behind a lock it must not
/// take, the wakeup's writing half is behind another, and what the reader holds
/// lives in a `static` a detached process must not read
///
/// `-1` before `attach`, which is not a descriptor on any platform bpd runs on
#[cfg(unix)]
static DESCRIPTORS: [AtomicI32; 3] = [AtomicI32::new(-1), AtomicI32::new(-1), AtomicI32::new(-1)];

/// the reading end of the control connection, and the wakeup beside it
///
/// what a reader thread is handed, and what it hands back when it stands down.
/// it is one value because the two are read together and a reader that had one
/// without the other could not be stood down
struct Reading {
    /// the frames arrive here
    stream: Socket,
    /// the reading half of the pair [`take_off`] writes a byte into
    ///
    /// non blocking, because it is drained rather than waited on: the wait is
    /// the `poll` over both descriptors
    #[cfg(unix)]
    wakeup: UnixStream,
}

/// who is reading the control connection, and what is keeping them off it
///
/// **nothing under this lock needs the interpreter.** that is what makes it
/// safe to hold while a python thread is inside `os.fork()` with the GIL: a
/// thread holding it always makes progress, so a thread waiting for it cannot
/// be waiting on something that is waiting for the GIL
struct Reader {
    /// how many forks are between standing the thread down and their
    /// `after_in_parent` handler
    ///
    /// a count rather than a flag because two threads can fork at once. the
    /// thread is put back when the **last** of them is through, so a fork that
    /// starts while another is in flight still finds it gone
    #[cfg(unix)]
    forking: usize,
    /// the writing half of the wakeup pair, or nothing before [`attach`]
    #[cfg(unix)]
    waker: Option<UnixStream>,
    /// the reading end while no thread holds it
    idle: Option<Reading>,
    /// the thread that holds it, which hands it back when it stands down
    running: Option<OwnThread<Reading>>,
}

/// in a [`ForkCell`] for the reason [`WRITER`] is: [`stand_down_for_a_fork`] takes this,
/// and the `forking` count above exists because two threads can fork at once —
/// so a fork can land while a *concurrent* fork holds it, and the child's copy
/// would be locked by neither of them
static READER: ForkCell<Reader> = ForkCell::new(no_reader);

/// what the reader is before `attach`, and in a forked child
const fn no_reader() -> Reader {
    Reader {
        #[cfg(unix)]
        forking: 0,
        #[cfg(unix)]
        waker: None,
        idle: None,
        running: None,
    }
}

/// where the engine listens, and what this session presents to it
///
/// kept for the life of the process so that a **forked child** can open a
/// connection of its own. a fork inherits memory, so nothing about debugging one
/// has to go through the environment — which is why this is the only channel a
/// child needs and why the parity guarantee is untouched by it
///
/// an atomic pointer to a box that is never freed rather than anything larger
/// because of where it is read: in a fork handler, where taking a lock a
/// thread the fork did not keep was holding would wait for ever. reading one
/// is an atomic load. it is replaced — the old box leaked, a few dozen bytes —
/// only when a program bpd attached to is attached to again, which is a new
/// session with a new endpoint
static ENGINE: Replaceable<Engine> = Replaceable::new();

/// the endpoint and token [`attach`] was given
struct Engine {
    endpoint: String,
    token: [u8; TOKEN_LEN],
}

/// the engine this process's session is with, if it has had one
fn engine() -> Option<&'static Engine> {
    ENGINE.get()
}

/// connect to the engine, complete the handshake, and start reading
pub(crate) fn attach(endpoint: &str, token_hex: &str) -> io::Result<()> {
    let token = decode_token(token_hex)?;
    let before = ENGINE.replace(Engine {
        endpoint: endpoint.to_string(),
        token,
    });
    assert!(
        !before || adopted(),
        "a session is opened once per process, except in a program bpd attached \
         to, which can be attached to again after a detach"
    );
    FINISHED.store(false, Ordering::SeqCst);
    DETACHED.store(false, Ordering::SeqCst);
    #[cfg(unix)]
    crate::forks::not_a_copy();
    connect(endpoint, &token)
}

/// whether this process's session is one bpd attached to rather than started
///
/// what decides what losing the engine means. a launched program is bpd's and
/// ends with it; an attached one is not, and is given back
static ADOPTED: AtomicBool = AtomicBool::new(false);

/// mark this process as one bpd attached to, before its session is opened
#[cfg(unix)]
pub(crate) fn adopt() {
    ADOPTED.store(true, Ordering::SeqCst);
}

/// whether this process is one bpd attached to rather than started
pub(crate) fn adopted() -> bool {
    ADOPTED.load(Ordering::SeqCst)
}

/// say something on the program's own stderr, when nobody else is listening
///
/// it is prefixed `bpd:` because it is the debugger talking and not the program
///
/// not `eprintln!`, which **panics** when it cannot write. under `bpd dap` and `bpd mcp`
/// the program's stderr is a pipe bpd reads, so a bpd that is gone took the reader with
/// it, and a terminal that is gone refuses a write as well. the panic ended the thread
/// that was about to do something about it: measured, a program held at a stop when its
/// `bpd dap` was killed was held for ever
pub(crate) fn tell(reason: &str) {
    use std::io::Write as _;

    let said = io::stderr().write_all(format!("bpd: {reason}\n").as_bytes());
    // this was the last place there was to say anything, so there is nowhere to say
    // that it failed, and what the caller does next matters more
    drop(said);
}

/// whether this process has a session open now
///
/// a copy that has not given up the one it inherited still has it: a new one is not to
/// be opened over it
pub(crate) fn in_session() -> bool {
    engine().is_some() && !DETACHED.load(Ordering::Acquire)
}

/// end the session of a program bpd attached to, leaving the program running
///
/// the end of the stream follows everything already written, so the engine
/// reads the detach's answer and then the end. the reader sees the end too and
/// returns, because the session is marked finished first; it is joined here,
/// so a second attach starts with no reader of the old connection left. the
/// agent's two other threads end with it, for the same reason and one more: a
/// fork stands them down only while there is a session, so one left behind
/// would be counted by every `os.fork()` of a program bpd has given back
///
/// it waits for the thread that answers a running program, which can be waiting
/// for the GIL, so **it is not called holding it**
#[cfg(unix)]
pub(crate) fn hang_up_detached() {
    mark_finished();
    DETACHED.store(true, Ordering::SeqCst);
    // the answers first, because one can start the stream
    crate::unheld::hang_up();
    crate::stream::hang_up();
    if let Some(stream) = writer().take() {
        // the reader is woken by this whatever it returns: a connection that
        // is already closed has nothing left to say either way
        if let Err(error) = stream.shutdown(std::net::Shutdown::Both)
            && error.kind() != io::ErrorKind::NotConnected
        {
            tell(&format!("closing the control connection failed: {error}"));
        }
    }
    // one hold of the lock for all of it, as a stand-down is, so a fork's
    // `after_in_parent` handler finds the reader's state before this or after
    // it and never part way
    let mut reader = reader();
    let ended = reader.running.take().map(OwnThread::join);
    // the numbers before anything they name is closed: a child forked after that would
    // close by number a descriptor the program had been given since
    for descriptor in &DESCRIPTORS {
        descriptor.store(-1, Ordering::SeqCst);
    }
    // a reader that panicked has nothing to hand back, and the connection it held is
    // closed above
    if matches!(ended, Some(Err(_))) {
        tell("the control connection's reader ended by panicking");
    }
    drop(ended);
    reader.idle = None;
    reader.waker = None;
}

/// open a control connection of this process's own, and start reading it
///
/// the same work for the first connection and for the one a forked child makes:
/// there is one description of what a session's transport is, rather than one
/// that is correct and one that has to be kept in step with it
fn connect(endpoint: &str, token: &[u8; TOKEN_LEN]) -> io::Result<()> {
    // this thread is one of the program's, and while it lives the program is not over.
    // see [`crate::last_thread`]
    #[cfg(unix)]
    crate::last_thread::watch_this_thread()?;

    let mut stream = Socket::from(TcpStream::connect(endpoint)?);
    // every message on this connection is a request or the answer to one, and
    // the next is not written until the last has arrived. nagle holds a small
    // write back until what went before it is acknowledged, and linux delays
    // that acknowledgement by up to 40ms, so a stop's `stopTheWorld` took 88ms
    // where it takes 1 — the rest of the program ran on in between
    stream.set_nodelay(true)?;

    // the agent announces itself first: an engine that is listening for
    // something else finds out before it has sent anything
    frame::write_handshake(&mut stream, token).map_err(|error| framing(&error))?;
    frame::read_handshake(&mut stream, token).map_err(|error| framing(&error))?;

    // shared between the reading and the writing. the reader is blocked in a
    // read whenever the session is idle, and a held thread has to be able to
    // answer while it is
    let reading = stream.clone();

    #[cfg(unix)]
    let (waker, wakeup) = {
        let (waker, wakeup) = UnixStream::pair()?;
        wakeup.set_nonblocking(true)?;
        (waker, wakeup)
    };

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        DESCRIPTORS[0].store(stream.as_raw_fd(), Ordering::Relaxed);
        DESCRIPTORS[1].store(waker.as_raw_fd(), Ordering::Relaxed);
        DESCRIPTORS[2].store(wakeup.as_raw_fd(), Ordering::Relaxed);
    }

    *writer() = Some(stream);

    let mut reader = reader();
    #[cfg(unix)]
    {
        reader.waker = Some(waker);
    }
    reader.idle = Some(Reading {
        stream: reading,
        #[cfg(unix)]
        wakeup,
    });
    // a session can open while another thread is inside `os.fork()`, and that
    // fork's `after_in_parent` handler starts the reader, as it does for one it
    // stood down
    #[cfg(unix)]
    if reader.forking > 0 {
        return Ok(());
    }
    start_reading(&mut reader)
}

fn lock<T>(mutex: &'static Mutex<T>) -> MutexGuard<'static, T> {
    mutex
        .lock()
        .expect("nothing panics while holding an agent lock: every path through one is a send, a receive, or a field read")
}

fn writer() -> MutexGuard<'static, Option<Socket>> {
    lock(WRITER.get())
}

fn reader() -> MutexGuard<'static, Reader> {
    lock(READER.get())
}

/// hand the reading end to a thread of its own
///
/// the caller holds the lock for the whole transition, so there is never a
/// moment at which the connection has two readers or none unaccounted for
fn start_reading(reader: &mut Reader) -> io::Result<()> {
    let reading = reader
        .idle
        .take()
        .unwrap_or_else(|| unreachable!("the reading end is idle whenever no thread holds it"));

    // the reading end goes with the closure, so a spawn that fails closes it.
    // that is the right end of a bad choice: the alternative is a session whose
    // connection is open and unread, which looks exactly like a debuggee that
    // is busy. every caller of this reports the failure and stops
    let handle = own_thread::spawn("bpd-control", move || read_requests(reading))?;
    reader.running = Some(handle);
    Ok(())
}

/// take the reader thread off the process, because it is about to fork
///
/// called inside `fork()`, on the thread that is forking, with every lock cpython
/// takes for a fork held and, on a free-threaded build, the world stopped. **nothing
/// here may need the interpreter**, and nothing the reader does may either, or the join
/// would wait for ever: this is a socket write and a join, and what the reader is asked
/// for that needs the interpreter is done on a thread of its own
///
/// the thread is joined rather than signalled and left, because what cpython
/// counts is operating system threads, and a join that waits for the kernel —
/// [`OwnThread::join`] — is the only thing that says one has gone
///
/// it stands down **between frames**, so what has arrived and not been read
/// stays in the kernel's receive buffer for the next reader. a request that
/// arrives inside the window is therefore delayed and never lost, and the
/// length-prefixed stream cannot desynchronise: no reader ever holds half a
/// frame
///
/// not while another thread is held, which this is what lets go — see
/// [`crate::forks::Held`]. asked under the reader's lock, which a thread takes once it
/// has said that it is held: so either it is seen here, or it finds the reader gone and
/// puts it back
///
/// called through [`crate::forks`], which decides once per fork whether there is a
/// session to stand down for and calls the other half exactly when it called this one
#[cfg(unix)]
pub(crate) fn stand_down_for_a_fork(first: bool) {
    let mut reader = reader();
    if first {
        reader.forking += 1;
    }
    if !crate::forks::holding_another() {
        take_off(&mut reader);
    }
}

/// have the reader replaced by one that begins now
///
/// for [`crate::last_thread`]. it goes and comes back under one hold of the lock, so a
/// fork is before it or after it, and one that has the reader off leaves it off
#[cfg(unix)]
pub(crate) fn replace_the_reader() {
    let mut reader = reader();
    if reader.running.is_none() {
        // the one that comes back after the fork begins then
        return;
    }
    take_off(&mut reader);
    put_back(&mut reader);
}

/// put the reader back for a thread that is about to be held, if a fork has it off
#[cfg(unix)]
pub(crate) fn read_for_a_held_thread() {
    let mut reader = reader();
    if reader.forking > 0 {
        put_back(&mut reader);
    }
}

/// join the reader, if it is on the process, and keep what it was reading
#[cfg(unix)]
fn take_off(reader: &mut Reader) {
    let Some(handle) = reader.running.take() else {
        // another fork is already in flight and has taken it off
        return;
    };

    {
        use std::io::Write as _;
        let waker = reader
            .waker
            .as_mut()
            .unwrap_or_else(|| unreachable!("`attach` installs the waker before the first reader"));
        if let Err(error) = waker.write_all(&[0]) {
            fatal(&format!(
                "the reader of the control connection could not be told to \
                 stand down: {error}. it cannot be joined, and a fork with it \
                 still on the process would change what the program records"
            ));
        }
    }

    match handle.join() {
        Ok(mut reading) => {
            reading.drain_wakeup();
            reader.idle = Some(reading);
        }
        // a panic in the agent is a broken invariant, and this is the one place
        // it would otherwise be swallowed: the thread is gone either way, so
        // the fork would succeed and the session would be dead
        Err(_) => fatal(
            "the reader of the control connection panicked. the session cannot \
             be answered and the program is not being left to run undebugged",
        ),
    }
}

/// put the reader thread back, now that the fork is over
///
/// called from `os.register_at_fork(after_in_parent=…)`, in the process that
/// did the forking. the child registers nothing here — it has given the session
/// up and there is nothing for it to read
#[cfg(unix)]
pub(crate) fn resume_reading() {
    let mut reader = reader();
    assert!(
        reader.forking > 0,
        "the reader is put back only by a fork that stood it down"
    );
    reader.forking -= 1;
    if reader.forking > 0 {
        // another fork is still in flight, and the thread it is waiting to be
        // rid of is this one
        return;
    }
    put_back(&mut reader);
}

/// start the reader again, if there is a connection no thread is reading
#[cfg(unix)]
fn put_back(reader: &mut Reader) {
    if reader.idle.is_none() {
        // it was never taken off, for a thread that is held, or was put back for one.
        // or the session this fork began in was given back while it was under
        // way, and there is no connection to read. one that is being opened
        // now is read from the moment it is there — see `connect`
        return;
    }

    if let Err(error) = start_reading(reader) {
        fatal(&format!(
            "the reader of the control connection could not be started again \
             after it stood down: {error}. the session is over — nothing can \
             answer a stop or deliver a resume — and the program is not being \
             left to run undebugged"
        ));
    }
}

/// whether this process has ever opened a session of its own
///
/// what makes the `sitecustomize` an `exec`'d child is entered through
/// **idempotent**, which the design requires of it: the directory holding that
/// file is on the debuggee's own `sys.path` as well, so a program that imports
/// `sitecustomize` by hand reaches the child entry point in a process that
/// already has a session. it answers `true` there and the entry point returns
///
/// it is [`ENGINE`] rather than a flag of its own because that cell is set by
/// the one call that opens a session, so there is nothing to keep in step
#[cfg(unix)]
pub(crate) fn attached() -> bool {
    engine().is_some()
}

/// this side is ending the session, so a connection that closes now is not a loss
fn mark_finished() {
    FINISHED.store(true, Ordering::Relaxed);
}

/// wait for the engine to have read everything, before the process may exit
///
/// **windows resets a socket its process exits holding, and a reset throws
/// away what the other end has not read yet.** unix closes it, and a close
/// leaves everything already sent readable up to the end of the stream. so on
/// windows a debuggee that wrote faster than the engine read lost the tail of
/// what it said at exit — measured in ci as a trace stream that ended part way
/// through a frame, and as one that ended cleanly with 120 of its records
/// neither forwarded nor counted as dropped
///
/// so this side hangs up first, and the process waits for the engine to hang
/// up in turn. `shutdown` sends the end of the stream **after** everything
/// already written, and the engine hangs up the moment it reads that end —
/// `next_event` in `bpd_engine` — so when the reader sees the engine's end,
/// the engine has read all of this one's. the reset the exit then sends
/// discards nothing
///
/// it runs from `Py_AtExit`, after the interpreter has finalized, because that
/// is the last moment there is: an `atexit` handler or a thread still running
/// during finalization can reach a breakpoint and has to be able to report it.
/// what waits is the exit, for the engine's next read — the wait
/// [`crate::stream::finish`] already makes for a stream the engine was not
/// reading. an engine that has gone ends the wait too, with its own end or a
/// reset
#[cfg(windows)]
pub(crate) fn hang_up() {
    // whatever the reader sees now is the end of a session whose program is over
    mark_finished();

    {
        let mut writer = writer();
        HUNG_UP.store(true, Ordering::SeqCst);
        let Some(stream) = writer.as_mut() else {
            unreachable!("the hang-up is registered after `attach` installed the writing end");
        };
        match stream.shutdown(std::net::Shutdown::Write) {
            Ok(()) => {}
            // the engine is gone, and there is nothing left for it to lose
            Err(error)
                if error.kind() == io::ErrorKind::NotConnected
                    || bpd_core::peer_is_gone(&error) =>
            {
                return;
            }
            Err(error) => fatal(&format!(
                "the control connection could not be ended in order: {error}. \
                 exiting without that would reset it, and the engine would lose \
                 whatever it had not read yet"
            )),
        }
    }

    let running = reader().running.take();
    if let Some(handle) = running {
        // a panic in the agent is a broken invariant, and this is the one place
        // it would otherwise be swallowed
        if handle.join().is_err() {
            fatal(
                "the reader of the control connection panicked while waiting for \
                 the engine to finish reading",
            );
        }
    }
}

/// run [`hang_up`] once the interpreter has finalized
///
/// # errors
///
/// when the interpreter has no room left for another exit function. it holds
/// a fixed number, and a debuggee that could not register this one would lose
/// the end of what it said
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "`Py_AtExit` is the only hook that runs after the interpreter has \
              finalized. an `atexit` function runs while the program's own, and \
              its threads, can still reach a breakpoint — see `hang_up`"
)]
pub(crate) fn hang_up_at_exit() -> io::Result<()> {
    extern "C" fn at_exit() {
        hang_up();
    }

    // SAFETY: `Py_AtExit` stores the pointer and calls it once, from
    // `Py_FinalizeEx`, after the interpreter is gone. the function it is handed
    // is a plain `extern "C"` one that touches no python object
    let registered = unsafe { pyo3::ffi::Py_AtExit(Some(at_exit)) };
    if registered == 0 {
        Ok(())
    } else {
        Err(io::Error::other(
            "the interpreter has no room for another exit function, and without \
             one the end of what the debuggee says can be lost when it exits",
        ))
    }
}

/// whether this process has given up the session it inherited, or is a copy that is
/// about to
pub(crate) fn detached() -> bool {
    #[cfg(unix)]
    if crate::forks::a_copy() {
        return true;
    }
    // whoever sees the session over sees everything stored before that, which is how an
    // attach knows a give-back has been claimed
    DETACHED.load(Ordering::Acquire)
}

/// give up the session this process was forked holding
///
/// `true` when this call was the one that gave it up, and `false` when there was none
/// to give up — a child of a child, inheriting a connection its parent had already let
/// go of, or a child of a program that was given back
///
/// the descriptors are closed rather than left open, and that is not tidiness.
/// a socket is closed when the **last** descriptor referring to it is, so a
/// forked child that kept its copies would hold this session's connection open
/// for as long as it ran: the engine would go on waiting to read from a
/// debuggee that had exited, on a connection whose only remaining owner is a
/// process it is not debugging. every worker pool and every reloader has
/// exactly that shape
///
/// closing them here does nothing whatever to the process this one was forked
/// from. a fork copies the descriptor **table**, so the parent's own entries
/// are untouched, and no FIN is sent while it still holds them — measured
/// against a real socket, and pinned by
/// `a_fork_leaves_the_parents_session_exactly_as_it_was`, which has the parent
/// reach a breakpoint after the fork and read its own tool id back
///
/// the wakeup pair goes the same way and for the same reason: it is two more
/// descriptors this session opened in a process that is no longer a debuggee
///
/// **no lock is taken, on any build**, because a thread this process does not have can
/// be holding one. the reader can: it is on the process at the copy while a thread is
/// held, answering what it reads with the stop registry and the writing end, and never
/// with the GIL. so can a thread of the **program's**: one inside [`send`] holds the
/// writing end across a socket write, and one inside [`crate::stops::enter`] holds the
/// stop registry. `os.fork()` holding the GIL keeps those apart on a gil build, and
/// nothing does on a free-threaded one
///
/// so the three cells are **replaced** rather than emptied, with an atomic
/// store each — see [`crate::cells`], which is also where the abandoned cells
/// are accounted for. the numbered closes above are why they must not be
/// dropped: what they hold owns these descriptor numbers, and a later `close`
/// of a number this process has recycled would close a file the program opened
#[cfg(unix)]
pub(crate) fn detach() -> bool {
    let gave_up = !DETACHED.swap(true, Ordering::SeqCst);
    // whether or not this call gave it up: a session that is ending in the parent is
    // marked over before its connection is closed. each number is taken once
    close_by_number(&DESCRIPTORS);

    // and now the cells those values live in, so that this process can use the
    // writing end, the reader and the stop registry again without waiting on a
    // lock a thread the fork did not keep was holding. it does not take any of
    // them to do it. the trace stream's own descriptors and cells go the same
    // way, and its watch goes off: a child that inherited its parent's watch
    // would forward its own ui's records onto a session that asked about the
    // parent's
    //
    // whether or not there was a session to give up. one that ended in the parent while
    // this fork was under way left the fork counted in them, and a lock held by the
    // thread that was ending it: a child attached to after that was never answered
    WRITER.abandon();
    READER.abandon();
    stops::abandon();
    crate::world::abandon();
    crate::stream::abandon();
    crate::unheld::abandon();
    crate::conditions::abandon();
    gave_up
}

/// close descriptors a forked child inherited, by number, and forget them
///
/// each is closed once: the number is swapped for `-1` first, so a second
/// call finds nothing. what makes the close sound is stated by the caller —
/// [`detach`] for the connection's own, [`crate::stream::abandon`] for the
/// stream's — and it is the same argument for both: the values that own these
/// numbers live in cells the child abandons and never frees, so nothing will
/// ever drop a `TcpStream` or a `UnixStream` for one of them, and this is the
/// only close they will get
#[cfg(unix)]
pub(crate) fn close_by_number(descriptors: &[AtomicI32]) {
    for descriptor in descriptors {
        let raw = descriptor.swap(-1, Ordering::SeqCst);
        if raw < 0 {
            continue;
        }
        // SAFETY: these are descriptors opened in the process this one was
        // forked from, and nothing in *this* process will close any of them
        // again — see above
        #[expect(
            unsafe_code,
            reason = "the owning values are unreachable in a forked child, so \
                      taking the descriptors back by number is the only way to \
                      close them — see above"
        )]
        drop(unsafe {
            use std::os::fd::FromRawFd as _;
            std::os::fd::OwnedFd::from_raw_fd(raw)
        });
    }
}

/// a handle of its own on the control connection, for a thread that polls it
///
/// the stream's writer waits for room on the socket before it writes, and the
/// wait needs a descriptor no lock guards: the writing end is behind
/// [`WRITER`]'s, and a thread holding that across a poll would hold every
/// answer up. a duplicate refers to the same socket, so room on it is room on
/// the one [`send`] writes to. its number is the stream's to keep and a forked
/// child's to close
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "what it is refused for is windows, and this is a handle whose \
              number a forked child closes, so it has to be one of its own"
)]
pub(crate) fn clone_connection() -> io::Result<TcpStream> {
    let writer = writer();
    let Some(stream) = writer.as_ref() else {
        unreachable!("nothing clones the control connection before `attach` installed it");
    };
    stream.try_clone()
}

/// open a session of this forked child's own, on the endpoint it inherited
///
/// called from `os.register_at_fork(after_in_child=…)`, **after** [`detach`] has
/// closed the three descriptors this process inherited and replaced the three
/// cells they lived in. so what this opens is a descriptor of its own rather than a
/// second owner of the parent's, and there is no instant at which this process
/// holds a writable handle on a socket it does not own
///
/// the endpoint and the token come out of [`ENGINE`], which is inherited memory.
/// nothing goes through the environment, nothing is written to disk, and a
/// program that reads its own `os.environ` and its own `sys.path` sees exactly
/// what it would have — the fork's whole advantage over an exec
///
/// the engine keeps the listener the first agent attached on open for the life
/// of the debuggee, and a peer that presents that debuggee's token becomes a
/// second session of it. so this needs no new token and no new port: a second
/// token would be a second lifetime to get wrong, and this connection is
/// authenticated by exactly the thing the first one was
///
/// **[`DETACHED`] is cleared before the connection is made**, and the ordering
/// is safe for a reason that is about the process rather than about the code: a
/// fork keeps only the calling thread, this *is* that thread, and it is inside a
/// fork handler. there is no other thread in this process that could reach
/// [`send`] in the window, and the reader that could route a request into one
/// does not exist until the last line
#[cfg(unix)]
pub(crate) fn reattach() -> io::Result<()> {
    let engine = engine()
        .unwrap_or_else(|| unreachable!("a forked child inherits the endpoint `attach` stored"));
    DETACHED.store(false, Ordering::SeqCst);
    match connect(&engine.endpoint, &engine.token) {
        Ok(()) => Ok(()),
        Err(error) => {
            // back to what a child gets with child debugging off. it is not a
            // debuggee, so nothing of it may write to a connection it does not
            // have — and the caller says so on this process's own stderr
            DETACHED.store(true, Ordering::SeqCst);
            Err(error)
        }
    }
}

/// where the engine listens, for a message about not having reached it
#[cfg(unix)]
pub(crate) fn endpoint() -> &'static str {
    engine().map_or("the engine", |engine| engine.endpoint.as_str())
}

/// tell the engine something
///
/// the connection is taken for the write and released, so nothing holds it
/// across a stop. a write that fails means the engine is gone, and the debuggee
/// does not carry on without it
///
/// **a detached process writes nothing.** this is the one place that is
/// enforced, because it is the only place a frame is written: the socket
/// belongs to the process this one was forked from, two writers interleaving
/// mid-frame desynchronise a length-prefixed stream, and the engine renders
/// that as a peer sending a message it does not understand. silence is not this
/// degrading quietly — the decision was taken and reported by the process that
/// owns the session, which says of every fork that bpd is not debugging the
/// child
pub(crate) fn send(message: &FromAgent) {
    if detached() {
        return;
    }

    let mut writer = writer();
    // only the interpreter's own exit comes after a hang-up, so what would
    // have been said here is said by the end of the stream instead: the
    // program is over
    #[cfg(windows)]
    if HUNG_UP.load(Ordering::SeqCst) {
        return;
    }
    let Some(stream) = writer.as_mut() else {
        // a program bpd attached to is without a connection between one
        // session and the next, and this thread looked just before the last
        // one's was taken down
        assert!(
            adopted(),
            "nothing sends on the control connection before `attach` installed it"
        );
        return;
    };
    if let Err(error) = message::write(stream, message) {
        #[cfg(unix)]
        if adopted() {
            // before the writing end is let go of, so that the session claimed
            // is the one this connection is of
            crate::running::engine_gone();
            return;
        }
        drop(writer);
        lost(&format!("the control connection failed: {error}"));
    }
}

/// what a thread waiting on the connection does next
#[cfg(unix)]
pub(crate) enum Next {
    /// the descriptor it watches is ready — a frame has begun to arrive, or
    /// there is room to write one
    Ready,
    /// the process is about to fork, and this thread must not be on it
    StandDown,
    /// nothing happened for as long as it was asked to wait, or a signal cut that
    /// wait short
    Quiet,
}

/// wait until `watched` is ready for `wanted`, or until the thread is to go
///
/// standing down **wins** over readiness: whatever the kernel is holding stays
/// there, and the thread started after the fork finds it. that is what makes
/// the window lossless for the reader — the alternative is one that stands
/// down owning part of a frame, and a length-prefixed stream cannot be resumed
/// from the middle — and for the stream's writer it is what keeps a fork from
/// waiting on an engine that is not reading
///
/// `every` is how long to wait before saying [`Next::Quiet`], and `None` waits without
/// a limit
#[cfg(unix)]
pub(crate) fn awaited(
    wakeup: &UnixStream,
    watched: BorrowedFd<'_>,
    wanted: PollFlags,
    every: Option<std::time::Duration>,
) -> Next {
    use std::os::fd::AsFd as _;

    use rustix::event::{PollFd, Timespec, poll};

    let every = every
        .map(|every| Timespec::try_from(every).expect("the agent waits for fractions of a second"));
    loop {
        let mut polled = [
            PollFd::from_borrowed_fd(wakeup.as_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(watched, wanted),
        ];
        match poll(&mut polled, every.as_ref()) {
            Ok(0) => return Next::Quiet,
            Ok(_) => {}
            // a signal the *program* installed a handler for arrives on
            // whichever thread the operating system picks, and this thread
            // is as eligible as any. it is not a failure of the connection.
            // a wait with a limit is cut short by it rather than started over:
            // a program's own timer shorter than the limit would otherwise
            // keep the limit from ever being reached
            Err(rustix::io::Errno::INTR) if every.is_some() => return Next::Quiet,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => lost(&format!("the control connection failed: {error}")),
        }

        if polled[0].revents().intersects(PollFlags::IN) {
            return Next::StandDown;
        }

        // an end of stream and an error are the reading or the writing path's
        // to report, in the words it already has for them
        if !polled[1].revents().is_empty() {
            return Next::Ready;
        }
    }
}

/// take back every byte that was written to wake a thread
///
/// the invariant it keeps is that a wakeup is **empty whenever the end it
/// belongs to is idle**, established by making a fresh pair and re-established
/// here. a byte left behind would stand the next thread down the instant it
/// started, with no fork in flight to join it — and then nothing would be
/// reading the connection, or writing the stream, and nothing would have said
/// so
///
/// it is done by the thread that joined the other rather than by that thread
/// itself, because a reader can also return when the session ends, on a path
/// that never looked at the wakeup at all
#[cfg(unix)]
pub(crate) fn drain_wakeup(wakeup: &mut UnixStream) {
    use std::io::Read as _;

    let mut swallowed = [0u8; 8];
    loop {
        match wakeup.read(&mut swallowed) {
            Ok(read) if read > 0 => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
            // the writing half lives in a `static` for the life of the
            // process, so there is no end of stream to reach here and no
            // error left that is about anything but the pair itself
            other => fatal(&format!(
                "a wakeup of the control connection could not be read back \
                 ({other:?}). the next thread on that end would stand down the \
                 moment it started, and the session would go unread"
            )),
        }
    }
}

#[cfg(unix)]
impl Reading {
    /// wait until there is a frame to read, or until this thread is to go
    fn awaited(&self) -> Next {
        use std::os::fd::AsFd as _;

        awaited(
            &self.wakeup,
            self.stream.as_fd(),
            PollFlags::IN,
            crate::last_thread::look_every(),
        )
    }

    /// take back every byte that was written to wake a reader
    fn drain_wakeup(&mut self) {
        drain_wakeup(&mut self.wakeup);
    }
}

/// read requests for as long as this thread holds the connection, and hand each
/// to the thread it names
///
/// it gives the reading end back rather than closing it. on unix that is a
/// stand-down for a fork, and the connection outlives this thread by design; on
/// every platform it is also how a session that has ended lets go
fn read_requests(mut reading: Reading) -> Reading {
    let mut buffer = Vec::new();
    loop {
        #[cfg(unix)]
        match reading.awaited() {
            Next::Ready => {}
            Next::StandDown => return reading,
            Next::Quiet => {
                if crate::last_thread::program_is_over() {
                    crate::last_thread::finish();
                    // the last thread of the process, so returning ends it
                    return reading;
                }
                continue;
            }
        }

        match message::read::<_, FromEngine>(&mut reading.stream, &mut buffer) {
            Ok(Some(request)) => stops::route(request),
            Ok(None) => {
                if FINISHED.load(Ordering::Relaxed) {
                    return reading;
                }
                #[cfg(unix)]
                if adopted() {
                    crate::running::engine_gone();
                    return reading;
                }
                lost("the debugger closed the control connection while the program was running");
            }
            Err(error) => {
                if FINISHED.load(Ordering::Relaxed) {
                    return reading;
                }
                #[cfg(unix)]
                if adopted() {
                    crate::running::engine_gone();
                    return reading;
                }
                lost(&format!("the control connection failed: {error}"));
            }
        }
    }
}

/// the debugger is gone, and the debuggee must not carry on without it
///
/// written and exited rather than raised: there is nothing on the other end to
/// receive an error, and an exception here would unwind into whatever user
/// frame happened to be running and could be caught by it. a program that
/// swallowed the loss of its debugger and kept going is the outcome this
/// prevents
pub(crate) fn lost(reason: &str) -> ! {
    fatal(&format!(
        "{reason}. the program was stopped and is not being resumed"
    ));
}

/// the agent cannot do what it was asked and cannot say so over the connection
///
/// the same exit as [`lost`], and for the same reason: there is nothing on the
/// other end that would receive an error, and an exception raised here would
/// unwind into whatever user frame happened to be running
///
/// saying why must not keep the process from ending, because a thread that is held then
/// is held for ever by a debugger that is gone. a write to a pipe that is full or a
/// terminal that is paused does not return, so it is given [`SAID_WITHIN`] on a thread of
/// its own
pub(crate) fn fatal(reason: &str) -> ! {
    let (saying, said) = std::sync::mpsc::channel::<()>();
    let words = reason.to_owned();
    let spoken = std::thread::Builder::new()
        .name("bpd-last-words".to_string())
        .spawn(move || {
            tell(&words);
            drop(saying);
        });
    match spoken {
        // said, or not said in time, and it ends either way
        Ok(_) => assert!(
            said.recv_timeout(SAID_WITHIN).is_err(),
            "nothing is sent: the other end is dropped when the words are out"
        ),
        // no thread to be had, which can be the very thing there is to say
        Err(_) => {
            if stderr_takes_a_write() {
                tell(reason);
            }
        }
    }
    end();
}

/// how long the agent's last words have to be written before the program is ended
const SAID_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// whether a write of a line to stderr would return
#[cfg(unix)]
fn stderr_takes_a_write() -> bool {
    use rustix::event::{PollFd, Timespec, poll};

    let stderr = io::stderr();
    let mut polled = [PollFd::new(&stderr, PollFlags::OUT)];
    // a stderr that cannot be asked about is one not to wait on
    matches!(poll(&mut polled, Some(&Timespec::default())), Ok(1))
}

/// whether a write of a line to stderr would return
///
/// windows does not say it of a handle that can be anything, and what a write waits for
/// there is a console with text selected in it, which goes on when the selection does
#[cfg(not(unix))]
fn stderr_takes_a_write() -> bool {
    true
}

/// end this process, whatever its other threads are doing
///
/// `_exit` and not `exit`, which runs the program's exit handlers beside threads that are
/// still running or held, and flushes the c library's streams, waiting for any that is
/// locked. measured on linux: with a thread in `input()` on a terminal, which holds
/// `stdin`'s lock while it waits, `exit` never returned. what the program had buffered in
/// one of those streams is lost, as what it had buffered in python is either way
#[cfg(unix)]
fn end() -> ! {
    // SAFETY: it takes a number, touches nothing of the process's and does not return
    #[expect(unsafe_code, reason = "`_exit` is only reached through C")]
    unsafe {
        libc::_exit(ENGINE_LOST)
    }
}

/// end this process, whatever its other threads are doing
///
/// `ExitProcess`, which ends every other thread before it runs anything
#[cfg(not(unix))]
#[expect(
    clippy::exit,
    reason = "the debuggee has no other channel left, and continuing is not an \
              option — see `fatal`"
)]
fn end() -> ! {
    std::process::exit(ENGINE_LOST);
}

fn framing(error: &frame::Error) -> io::Error {
    io::Error::other(error.to_string())
}

fn decode_token(hex: &str) -> io::Result<[u8; TOKEN_LEN]> {
    if hex.len() != TOKEN_LEN * 2 {
        return Err(io::Error::other(format!(
            "the session token is {} characters, expected {}",
            hex.len(),
            TOKEN_LEN * 2
        )));
    }

    let mut token = [0u8; TOKEN_LEN];
    for (byte, pair) in token.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let text = std::str::from_utf8(pair).map_err(io::Error::other)?;
        *byte = u8::from_str_radix(text, 16).map_err(io::Error::other)?;
    }
    Ok(token)
}
