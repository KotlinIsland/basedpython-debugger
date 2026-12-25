//! what happens to the agent when the debuggee forks
//!
//! `fork` copies the process and keeps **only the calling thread**. what the
//! child inherits is measured rather than assumed — on 3.13, 3.14 and 3.15, on
//! a gil build and a free-threaded one:
//!
//! - the `sys.monitoring` tool id, still held, still named `bpd`
//! - every global and local event, unchanged, with the callbacks still
//!   registered and still firing
//! - the breakpoint table, the code registry and the stop registry, because
//!   they are memory
//! - **the file descriptors of the control connection**, and of the pair its reader is
//!   woken through
//!
//! and what it does not inherit is the thread that reads that connection. so a
//! forked child would be an armed debuggee that can write to the session socket
//! and can never be answered: `bpd_protocol` frames are length prefixed, two
//! writers interleaving mid-frame desynchronise the stream, and a child that
//! reached a breakpoint would report a stop and then wait for a resume that no
//! process is able to send
//!
//! **that is reachable without any propagation being built.** a forked child
//! that runs a line holding a breakpoint calls `session::stop` today
//!
//! ## what the child does instead
//!
//! it stops being a debuggee, before `os.fork()` has returned to python. it
//! gives up the tool id and every event with it, closes its copies of the
//! session's descriptors, and then runs exactly as it would have if the program
//! had never been launched under `bpd` — same monitoring state, same argv, same
//! exit code, same output. `crates/bpd_engine/tests/forks.rs` compares a forked
//! child of a debugged run against a forked child of a bare one and requires
//! the two records to be identical
//!
//! it is **not** debugged, and nothing pretends otherwise. the report the
//! parent already makes for `os.fork` is what says so, and closing this hole is
//! what makes that report true rather than merely quiet. a child that is to be debugged
//! gives the session up just the same, and then opens one of its own — see
//! [`DEBUGGING_CHILDREN`]
//!
//! ## why `os.register_at_fork` and not `pthread_atfork`
//!
//! both exist and only one of them can do the work.
//!
//! a `pthread_atfork` child handler is called by the C library from **inside**
//! `fork()`, before cpython has put its own runtime back together. at that
//! point the GIL, the import lock and the per-interpreter locks are in whatever
//! state the fork left them, and this handler's whole job — `set_local_events`,
//! `set_events`, `register_callback`, `free_tool_id` — is calls into the
//! interpreter that need the GIL held by the calling thread. a handler there
//! could not take the events off, which would leave the child
//! armed
//!
//! cpython runs `after_in_child` from `PyOS_AfterFork_Child`, **after**
//! reinitialising the runtime, its evaluation locks and the import lock, and
//! before `os.fork()` returns to python. measured on 3.13, 3.14, 3.15 and a
//! free-threaded 3.14: the handler sees one thread, runs attached to the
//! interpreter, and finds the tool id and the local events exactly as the
//! parent left them. in a program bpd started nothing of the program's runs before
//! it, because the agent registers first. one bpd attached to can have registered
//! handlers of its own, which reach their breakpoints while the child is still armed
//!
//! so two things are `pthread_atfork` handlers' all the same, because they need nothing
//! of the interpreter: taking the agent's own threads off the process, which has to be
//! the last thing done before the copy — see [`at_the_copy`] — and saying in the copy
//! that it has no session, which has to be the first thing done in it — see
//! [`in_the_copy`]
//!
//! ## what this relies on being safe in a forked child
//!
//! a fork handler is a constrained place and the constraints are stated rather
//! than hoped for:
//!
//! - **the interpreter.** it is attached to the only surviving thread — the
//!   GIL, on a build that has one — and cpython's own locks have been
//!   reinitialised, which is what `PyOS_AfterFork_Child` is for. every python
//!   object this handler calls was resolved at attach, so it imports nothing. a child
//!   forked while its parent was being given back is the exception, and what that
//!   imports, `os` and `sys`, is there already
//! - **no lock, anywhere.** a fork keeps only the calling thread, so a lock
//!   another thread held at the instant of the fork is one the child's copy
//!   would wait on for ever. on a gil build the forking thread holds the GIL
//!   and so does nearly every program thread that could be holding one of these, which
//!   keeps them apart, but not one that takes a lock with the GIL given back, as
//!   [`crate::stream::flush`] and a thread parking in [`crate::world`] do; on a free-threaded build nothing does, and free-threaded
//!   builds are a first-class target rather than a variant to argue around. and the
//!   agent's own reader, which is there at the copy while a thread is held, never has
//!   the GIL on any build. so
//!   the descriptors are closed by number, the code objects to disarm come from
//!   [`crate::events`]'s published snapshot, and the session's own state —
//!   the writing end, the reader, the stop registry — is **replaced** cell by
//!   cell rather than emptied. every one of those is an atomic store or an
//!   atomic read. see [`crate::cells`]
//! - **the descriptors.** closing one is a `close(2)`, which needs nothing of
//!   the interpreter at all
//! - **allocation.** the handler allocates, and it is the platform's own
//!   allocator that makes that safe: both the one on macos and glibc's take
//!   their own locks across a fork. that is not a favour to this module — it is
//!   what makes cpython able to run arbitrary python in `after_in_child` at all
//!
//! ## a child of a child
//!
//! the handler is inherited too, and it is idempotent: the second run finds the
//! session already given up and returns, on [`crate::attach::detach`]'s answer
//!
//! ## the parent is not left changed either
//!
//! since 3.12 cpython counts the process's operating system threads at
//! `os.fork()` and raises a `DeprecationWarning` when there is more than one.
//! the agent reads the control connection on a thread of its own, so a debuggee
//! is multi-threaded where a bare run of the same program is not — and a
//! program can put that warning in **its own data** with
//! `warnings.catch_warnings(record=True)`, which makes it a parity violation
//! rather than a line of output
//!
//! so the reader thread is not on the process while it is copied. it stands down inside
//! `fork()` itself and `after_in_parent` starts it again, and
//! `a_program_that_forks_records_exactly_the_warnings_it_would_have` in
//! `crates/bpd/tests/launch_parity.rs` compares what the program itself
//! recorded, both ways. what the window costs is
//! [`crate::attach::stand_down_for_a_fork`]'s to state. the thread that writes the trace
//! stream of [`crate::stream`] is a second thread of the agent's and goes the same way.
//! the one that answers a running program in [`crate::unheld`] is a third, and is stood
//! down by `before`, because it can be waiting for the GIL and only python can give that
//! back
//!
//! not in `before`, for the first two, because a fork can wait **after** it for a thread
//! the reader is what lets go: cpython takes the import lock then, and a program bpd
//! attached to has its own `before` handlers run then. measured with a thread held inside
//! an import, and with one held at a breakpoint in such a handler: the resume was never
//! read, and the program stayed as it was for ever
//!
//! that is not enough by itself, because a program bpd attached to has its own
//! `after_in_parent` handlers run before the agent's as well, and they can wait for a held
//! thread just as well. so the reader is not taken off while a thread is held, and is put
//! back for one that is held while it is off — see [`Held`]
//!
//! the three handlers compose in one direction only, and it is the one cpython
//! decides: a fork runs every `before` handler, then either the child's
//! handlers or the parent's, never both. so the child never puts back its parent's reader, and
//! what `before` stood down is put back by the parent's half alone

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use bpd_core::StopReason;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule};

use crate::{attach, events, frames, session, spawns, stream, unheld};

/// whether a forked child opens a session of its own
///
/// **off unless the engine says otherwise**, and off is what every version of
/// this before child debugging did: the child gives the session up and runs
/// exactly as it would have without a debugger. on means it stops, and a stop
/// nothing can resume is a hung program — so the decision belongs to a front end
/// that knows whether it can reach a second session, and not to a default
///
/// an atomic because of where it is read: in `after_in_child`, on the only
/// thread the fork kept, where a lock another thread was holding at the instant
/// of the fork would never be released. it is inherited memory, which is the
/// whole of how the child learns — the engine cannot be asked once the fork has
/// started, so it has to have been told before
static DEBUGGING_CHILDREN: AtomicBool = AtomicBool::new(false);

/// what a forked child of this process will do from now on
pub(crate) fn debugging_children() -> bool {
    DEBUGGING_CHILDREN.load(Ordering::SeqCst)
}

/// decide what a forked child of this process does
pub(crate) fn debug_children(on: bool) {
    DEBUGGING_CHILDREN.store(on, Ordering::SeqCst);
}

/// whether the fork handlers are registered, which they are for the rest of
/// the process once they are
static REGISTERED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// how many forks this thread is inside that [`going_to_fork`] stood the
    /// agent down for
    ///
    /// whether there is a session is asked **once** per fork, there. one can
    /// end between a fork's two handlers, and another can begin, and asking
    /// again in [`forked`] put back what was never taken off or left a fork
    /// counted that was over. both halves run on the forking thread, so what
    /// was decided is kept on it. a count, because a `before` handler of the
    /// program's can fork too
    static STOOD_DOWN: Cell<usize> = const { Cell::new(0) };

    /// how many forks of python's this thread is inside, session or none
    static FORKING: Cell<usize> = const { Cell::new(0) };

    /// whether [`at_the_copy`] took the reader and the stream's writer off the process
    /// for a fork this thread has yet to come out of
    static OFF: Cell<bool> = const { Cell::new(false) };
}

/// how many threads are held, or on their way to be
static HOLDING: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// how many of [`HOLDING`] are this thread, which can be held again by what it is
    /// asked to evaluate while it is held
    static HOLDING_THIS: Cell<usize> = const { Cell::new(0) };
}

/// a thread that is held, or on its way to be, which only the reader can let go
///
/// so while there is one the reader is on the process, fork or no fork, and the
/// stream's writer with it, which the thread waits for before it is held. a fork can be
/// waiting for the held thread: a `before` handler, an `after_in_parent` one that runs
/// ahead of the agent's, or cpython itself for the import lock
///
/// the program loses nothing by it. what a fork takes the agent's threads off for is
/// the warning about there being others, and a held thread is another of the program's
/// own. the one held inside its own fork is not at the copy, which takes them off
/// again
///
/// the thread that answers a running program is not put back, because it could not be
/// taken off again without the GIL. what it was still to answer is answered by the held
/// thread instead — see [`crate::unheld::taken_over`]
pub(crate) struct Held(());

impl Held {
    pub(crate) fn begin() -> Self {
        // counted before the threads are looked for: a fork that takes them off
        // later sees this, and one that already has is what the rest is for
        HOLDING.fetch_add(1, Ordering::SeqCst);
        HOLDING_THIS.set(HOLDING_THIS.get() + 1);
        attach::read_for_a_held_thread();
        stream::write_for_a_held_thread();
        Self(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HOLDING.fetch_sub(1, Ordering::SeqCst);
        HOLDING_THIS.set(HOLDING_THIS.get() - 1);
    }
}

/// whether any thread is held
pub(crate) fn holding() -> bool {
    HOLDING.load(Ordering::SeqCst) > 0
}

/// whether any thread but this one is held
pub(crate) fn holding_another() -> bool {
    HOLDING.load(Ordering::SeqCst) > HOLDING_THIS.get()
}

/// arrange for a fork to change nothing the program can see, and for a forked
/// child to stop being a debuggee
///
/// in a program bpd started this is called from the agent's entry point, after the
/// connection is up and before the program runs — a program that forks in its first
/// statement is one this has to have been ready for
///
/// all three handlers go on in one call, so cpython holds them in one place and
/// their order relative to each other is its own: `before` handlers run in
/// reverse registration order, which puts this one **last** there, nearest the fork,
/// and the two `after` ones run in registration order, which puts them first. in one bpd
/// attached to, what the program registered before that is nearer the fork on both sides
pub(crate) fn install(python: Python<'_>) -> PyResult<()> {
    // a program bpd attached to again already has them: `os.register_at_fork`
    // has no way to take one off, and a second set would give the session up
    // twice in every child
    //
    // marked once they are registered, and not before: an attach that failed
    // before they were is taken back, and the next one registers them
    if REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
    // first, because it is the one that can fail and be asked for again: a second of these
    // finds nothing left to do
    register_at_the_copy()?;
    let arguments = PyDict::new(python);
    arguments.set_item("before", wrap_pyfunction!(going_to_fork, python)?)?;
    arguments.set_item("after_in_parent", wrap_pyfunction!(forked, python)?)?;
    arguments.set_item(
        "after_in_child",
        wrap_pyfunction!(gave_up_the_session, python)?,
    )?;

    // `os` is already imported — the entry point uses it to take bpd's own
    // variables back out of `os.environ` — so this adds nothing to the
    // debuggee's `sys.modules`
    PyModule::import(python, "os")?.call_method("register_at_fork", (), Some(&arguments))?;
    REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

/// have the C library call [`at_the_copy`] and [`in_the_copy`] inside every `fork()` of
/// this process
fn register_at_the_copy() -> std::io::Result<()> {
    // SAFETY: it keeps two functions that live as long as the agent does, which cpython
    // never unloads
    #[expect(unsafe_code, reason = "`pthread_atfork` is only reached through C")]
    let failed = unsafe { libc::pthread_atfork(Some(at_the_copy), None, Some(in_the_copy)) };
    if failed == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(failed))
    }
}

/// the process is about to be copied, and the agent must not be a thread on it
///
/// on the thread that is forking, inside `fork()`. it has every lock cpython takes for a
/// fork by then, and the program's `before` handlers have all run, so there is nothing
/// left for the fork to wait for that the reader would have to be there to bring about
///
/// the interpreter is as those locks leave it, and nothing here needs it: what is reached
/// is a socket write and a `pthread_join`
///
/// a `fork()` that is not one of python's own, which is how `subprocess` can start a child
/// on macos, is left alone. cpython counts no threads for one and calls no handler after
/// it. one made inside a fork of python's, by a handler of the program's, cannot be told
/// from that fork's own, so this can run more than once for one. it is counted the first
/// time, and takes the threads off each time: a thread held in between has them put back
extern "C" fn at_the_copy() {
    if STOOD_DOWN.get() == 0 {
        return;
    }
    let first = !OFF.replace(true);
    attach::stand_down_for_a_fork(first);
    stream::stand_down(first);
}

/// whether this process is a copy that still has what is its parent's to give up
///
/// a copy python made comes to [`gave_up_the_session`], and until it does an attach would
/// open a session for that to end. one C code made never does, so it is only this when
/// there was a session, open or being given back, to inherit
static A_COPY: AtomicBool = AtomicBool::new(false);

/// this process is the copy, and has no session from its first instruction
///
/// [`gave_up_the_session`] is what gives the session up, and a program bpd attached to has
/// `after_in_child` handlers of its own that run before it. one that reached a breakpoint
/// reported it on the parent's connection and was held with nobody to let it go, and one
/// that forked again had the parent's requests read here
///
/// the forks this thread was inside go with it: their other halves run in the parent, and
/// one of the copy's own would have been taken for theirs, and put back a reader
///
/// stores and nothing else, because the C library calls this before cpython has put its
/// runtime back together
extern "C" fn in_the_copy() {
    // what a copy was still to give up, one of its own has too
    let to_give_up =
        a_copy() || FORKING.get() > 0 || attach::in_session() || crate::running::giving_back();
    A_COPY.store(to_give_up, Ordering::SeqCst);
    STOOD_DOWN.set(0);
    OFF.set(false);
    crate::world::does_not_park();
    // none of the agent's threads came through the fork, and a count that said one had
    // could end this process while the program is running
    crate::own_thread::abandon();
    // nor did the thread of a give-back, under way or over: an attach would join it
    crate::running::abandon();
    // the threads that were held are the parent's, but for this one
    HOLDING.store(HOLDING_THIS.get(), Ordering::SeqCst);
    if !to_give_up {
        // there is no session, and nothing will come to say so. a fork of python's that
        // another thread was inside is still counted in what the last one left, and that
        // thread is not here to end it
        attach::detach();
    }
}

/// see [`A_COPY`]
pub(crate) fn a_copy() -> bool {
    A_COPY.load(Ordering::SeqCst)
}

/// a session is being opened in this process, whatever it was copied from
pub(crate) fn not_a_copy() {
    A_COPY.store(false, Ordering::SeqCst);
}

/// this process is about to fork, and the thread that answers a running program goes
///
/// the reader and the stream's writer go later — see [`at_the_copy`]
///
/// the GIL is given back only when an answer about the process is in flight: that thread
/// is waiting for the GIL this one holds, and joining it without letting go would be the
/// debugger deadlocking a program that forked at the wrong moment. otherwise it is kept,
/// because releasing it would add a wait for the GIL inside `os.fork()` that a bare run of
/// the program does not have, and a C extension holding the GIL somewhere else would then
/// be able to hold the program's fork up. see [`crate::unheld::stand_down`]
#[pyfunction]
fn going_to_fork(python: Python<'_>) {
    let _ours = crate::catches::ours();
    FORKING.set(FORKING.get() + 1);
    // a session that is over is not stood down for. the threads that are ending it can
    // still be on the process, and a forked child that gave its session up must take no
    // lock to find that out
    if attach::detached() {
        return;
    }
    STOOD_DOWN.set(STOOD_DOWN.get() + 1);
    unheld::stand_down(python);
}

/// the fork is over in the process that did it, and the agent is a thread again
///
/// this runs in the **parent** only. the child registers
/// [`gave_up_the_session`] instead, and there is nothing of this session's there to start:
/// it has given the session up and closed the descriptors a reader would read
#[pyfunction]
fn forked() {
    let _ours = crate::catches::ours();
    // one that began before these handlers were on the process was not counted
    FORKING.set(FORKING.get().saturating_sub(1));
    let Some(others) = STOOD_DOWN.get().checked_sub(1) else {
        // the fork began with no session, or before these handlers were on the
        // process: nothing was stood down for it
        return;
    };
    STOOD_DOWN.set(others);
    if OFF.replace(false) {
        attach::resume_reading();
        stream::resume_writing();
    }
    unheld::resume_answering();
}

/// this process is the forked child, and it is not being debugged
///
/// the session goes first and the instrumentation second, and that is the order
/// a failure decides. nothing runs between them — the child is one thread and
/// this is the whole of what it is doing — so it is not a race being avoided:
/// it is that if `disarm` raises, the process it leaves behind is one that
/// still has events armed and **cannot write a frame**, which is survivable,
/// where the other order would leave one that can write into a socket it does
/// not own
///
/// a raise here reaches the child's stderr through cpython's unraisable hook
/// and nothing else, because `os.fork()` has nowhere to return an error to.
/// that is the right outcome for a `sys.monitoring` call failing on a tool this
/// process holds, which is a broken invariant rather than anything the program
/// did
///
/// it is a native function rather than a python one for the reason everything
/// else the interpreter calls into is: there is no python here, only a callable
/// the interpreter can hold
#[pyfunction]
fn gave_up_the_session(python: Python<'_>) -> PyResult<()> {
    let _ours = crate::catches::ours();
    // one that began before these handlers were on the process was not counted. one this
    // was made in the middle of still is, and goes on here as it does in the parent
    FORKING.set(FORKING.get().saturating_sub(1));
    crate::pause::abandon();
    events::Inside::abandon();
    // before the session is asked about, because an unwind outlives one
    crate::unwinds::abandon(python)?;
    let gave_up = attach::detach();
    not_a_copy();
    if !gave_up {
        return Ok(());
    }
    // the parent's places are named by the parent's session. the child's, if
    // it gets one, was given none — see `crate::watches::abandon`
    crate::watches::abandon();
    // a session that is being given back gives its children none. the setting is put back
    // by the thread that does it, which may not have run yet, and a session of the child's
    // would inherit that it is being given back: it would hold nothing and answer nothing
    if crate::running::detaching() {
        // the tool id can have been freed already, and there is nothing to take off then
        if crate::holds_the_tool_id(python)? {
            events::disarm(python)?;
        }
        // both halves of it, as the parent's give-back does: with the environment left as
        // it was, what this child starts would look for the session that is ending
        crate::children::announce(python, false)?;
        debug_children(false);
        return Ok(());
    }
    if !debugging_children() {
        return events::disarm(python);
    }

    if let Err(error) = attach::reattach() {
        // said on this process's own stderr because there is no other channel
        // left: the connection it inherited has been closed, and one of its own
        // is what could not be opened. it is not silence and it is not a
        // process left half instrumented either — what follows puts the child
        // back to exactly what it would have been with child debugging off
        attach::tell(&format!(
            "this program forked, and the child could not open a debug session \
             of its own on {}: {error}. the child is not being debugged and is \
             running as it would have without bpd",
            attach::endpoint()
        ));
        return events::disarm(python);
    }

    hold_where_it_forked(python)
}

/// report this child's first stop and hold it there
///
/// the line that forked is the right place, and it is reachable: measured on
/// 3.13, 3.14, 3.15 and a free-threaded 3.14, `after_in_child` runs with the
/// python frame chain of the `os.fork()` caller intact and with
/// `sys.monitoring.get_tool` still naming this tool. so the child has a stack to
/// walk, a breakpoint table it inherited, and one thread — which is the whole
/// program it has
///
/// it is the child's [`StopReason::Entry`]: nothing of the child has run but fork handlers
/// registered before the agent's, and
/// what a client does with it is what it does with an entry stop. the parent's
/// pid is carried because the two sessions are otherwise unrelated numbers
fn hold_where_it_forked(python: Python<'_>) -> PyResult<()> {
    // this process's children are this session's to report now. the hook
    // compares the pid against the one recorded at attach and stayed silent in
    // a forked child, which was right while the child had no session of its own
    spawns::now_this_process();

    let frame = events::current_frame(python)?;
    let (file, line) = frames::file_and_line(&frame)?;
    // a fork copies the forking thread's thread locals, so a restart that
    // thread was carrying out — an `os.fork()` in a `finally` a retry's
    // exception runs — is armed in the child too, and this is a hold like any
    // other
    let taken_off = crate::left_armed_here(python)?;
    session::stop_taking_off(
        python,
        taken_off,
        events::thread_ident(python)?,
        StopReason::Forked {
            parent: parent_process(),
            file,
            line,
            restarting: crate::unwinds::part_way_through(python)?,
        },
    )
}

/// the process this one was forked from, or started by
///
/// shared with [`crate::children`], because an `exec`'d child names its parent
/// for the same reason a forked one does and there is one way to ask
pub(crate) fn parent_process() -> u32 {
    // SAFETY: `getppid` takes nothing, returns the parent's pid, and cannot
    // fail. it is not in `std`, and rustix's process module is already a
    // dependency of this crate for `poll`
    rustix::process::getppid().map_or(0, |parent| parent.as_raw_nonzero().get().unsigned_abs())
}
