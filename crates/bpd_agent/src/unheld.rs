//! answering a request about the process while the program runs
//!
//! almost every request in the agent is answered on a thread bpd is already
//! holding, because almost every request is about a frame and a frame belongs
//! to a thread. the ones that are not — the breakpoint table, the source maps,
//! the exception filters, what a forked child does, the thread census, the code
//! of a file, the trail and the ui's ring — are about the **process**, and
//! [`bpd_protocol::message::FromEngine::about_the_process`] is the one place
//! that says which those are
//!
//! a held thread answers them when there is one, because it is already there
//! and already attached. when there is none they are answered here, on a thread
//! of the agent's own, and the program goes on running underneath it. before
//! this module they were refused, and what that cost was not theoretical: an
//! editor asks `threads` before it asks anything else, so a program with
//! nothing held could not be asked its threads, could not be given a
//! breakpoint, and — because the editor was still waiting for the answer to
//! `threads` — was never sent the pause that would have held one
//!
//! ## it is the same implementation
//!
//! [`crate::session::about_the_process`] is what runs, whichever thread runs
//! it. a second implementation for the unheld case is how a breakpoint comes to
//! bind differently depending on whether the program happened to be stopped
//!
//! ## one thread, and the order requests arrive in
//!
//! a queue and one thread rather than a thread per request. the engine has one
//! request outstanding at a time, so the queue rarely holds more than one — but
//! "rarely" is not an argument, and two answers computed at once would be two
//! answers written onto one connection in whatever order they finished
//!
//! the thread is started by the **first** request that needs it and stays for
//! the rest of the session. it is idle on a condition variable with no
//! interpreter attached, so what it costs while nothing is asked is a thread
//! that is not scheduled
//!
//! ## it is not on the process while it forks
//!
//! for the reason the connection's reader is not — see [`crate::attach`]:
//! cpython counts the process's operating system threads at `os.fork()`, and a
//! program can put the resulting warning in its own data. so [`stand_down`]
//! joins it before a fork and [`resume_answering`] starts it again in the
//! parent, and a request that arrives inside the window waits in the queue for
//! the thread that comes after it, or for a thread that is held before then, which
//! answers it instead — see `taken_over`
//!
//! **a fork that lands while an answer is in flight gives the GIL back to wait
//! for it.** the thread is inside `Python::attach` then, and the thread that is
//! forking is the one holding what it is waiting for: joining without letting
//! go would be the debugger deadlocking a program that forked at the wrong
//! moment. the window that opens is one other threads of the *program* can run
//! in, which is a window a bare `os.fork()` does not have — and it opens only
//! for a program that already has threads of its own, which is the program
//! cpython raises the fork warning about in the first place. a single-threaded
//! program has nothing that could run in it, and that is the program whose
//! record the warning would otherwise change
//!
//! and the fork **waits for the answer**, all of it: a thread cannot be joined
//! half way through one, and an answer abandoned half way would be a request
//! the engine waits on for ever. for most requests that is the time it takes
//! to bind a breakpoint or read a ring; for a thread census it is the settle
//! interval the client asked for. both halves are pinned in
//! `crates/bpd_engine/tests/forks.rs` — a fork with the thread idle, and one in
//! the middle of a census, which deadlocks if the GIL is kept here
//!
//! a forked child gets a queue and a thread of its own — [`abandon`], from
//! [`crate::attach::detach`] — because the requests its parent had queued are
//! its parent's
//!
//! ## it is also where a data breakpoint's work goes that its callback cannot do
//!
//! a dict watcher runs in the middle of a mutation, where nothing that could
//! let the thread go is allowed — see [`crate::watches`]. what it leaves
//! undone is queued here as one job, [`Job::Watches`], and this thread does it:
//! it is already the thread that does work for a program with nothing held, it
//! already stands down for a fork, and a second thread doing the same would be
//! a second thread cpython counts at `os.fork()`

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, MutexGuard};

use bpd_core::Refusal;
use bpd_protocol::message::{FromAgent, FromEngine};
use pyo3::prelude::*;

use crate::attach;
use crate::cells::ForkCell;
use crate::own_thread::{self, OwnThread};

/// one thing for the thread to do
enum Job {
    /// answer a request about the process
    Answer(FromEngine),
    /// do what a data breakpoint's callback left for a thread of the agent's
    /// own — see [`crate::watches::deliver`]
    ///
    /// one job however many writes left work, because the work is taken in
    /// one go: a second one queued behind it would find nothing left to do
    Watches,
}

impl Job {
    fn done(self) {
        match self {
            Self::Answer(request) => answer_one(request),
            Self::Watches => watches_one(),
        }
    }
}

/// what is waiting to be answered, and who is answering it
///
/// **nothing under this lock needs the interpreter**, which is what makes it
/// safe to take from a fork handler — and from a dict watcher, in the middle of
/// a mutation: a thread holding it always makes progress
struct Answering {
    /// the jobs waiting, oldest first
    queue: VecDeque<Job>,
    /// a request has been taken off the queue and is being answered
    ///
    /// the answer needs the interpreter, so this is what [`stand_down`] reads
    /// to decide whether it has to give the GIL back to wait for one
    in_flight: bool,
    /// the thread is to return the moment it can
    stopping: bool,
    /// the thread that takes requests off the queue, while there is one
    running: Option<OwnThread<()>>,
    /// how many forks are between their `before` handler and their
    /// `after_in_parent` one
    #[cfg(unix)]
    forking: usize,
    /// woken by a request arriving and by a stand-down
    wake: Arc<Condvar>,
}

fn nothing_asked() -> Answering {
    Answering {
        queue: VecDeque::new(),
        in_flight: false,
        stopping: false,
        running: None,
        #[cfg(unix)]
        forking: 0,
        wake: Arc::new(Condvar::new()),
    }
}

/// in a [`ForkCell`] for the reason the reader's own state is: a fork can land
/// while a concurrent fork holds it, and the child's copy would be locked by
/// neither of them
static ANSWERING: ForkCell<Answering> = ForkCell::new(nothing_asked);

const HELD_FOR: &str = "nothing panics while holding the unheld answerer's lock: every path through one is a push, a pop, or a field read";

fn answering() -> MutexGuard<'static, Answering> {
    ANSWERING.get().lock().expect(HELD_FOR)
}

/// answer a request about the process, with nothing held
///
/// called from the connection's reader, which has no interpreter and must not
/// wait for one, and which holds the stop registry — see `taken_over`
pub(crate) fn answer(request: FromEngine) {
    queue(Job::Answer(request));
}

/// what the answering thread was still to answer when a fork took it off, for a thread
/// that is held to answer
///
/// it comes back when the fork is over, and the fork can be waiting for the held thread.
/// the engine waits for an answer before it asks anything else, so with a request left
/// here it never asks for the thread to be let go
///
/// the caller holds the stop registry, and so does [`answer`]'s: a request is either
/// queued by the time this looks, or finds the thread held
#[cfg(unix)]
pub(crate) fn taken_over() -> Vec<FromEngine> {
    let mut state = answering();
    if state.forking == 0 {
        return Vec::new();
    }
    let mut requests = Vec::new();
    for job in std::mem::take(&mut state.queue) {
        match job {
            Job::Answer(request) => requests.push(request),
            Job::Watches => state.queue.push_back(Job::Watches),
        }
    }
    requests
}

/// have the thread do what the data breakpoints' callback left for it
///
/// called from a dict watcher, in the middle of a mutation: it takes a lock
/// nothing that waits for the interpreter is done under, and at most starts a
/// thread, and neither lets this one go
pub(crate) fn deliver_watches() {
    let mut state = answering();
    if state.queue.iter().any(|job| matches!(job, Job::Watches)) {
        return;
    }
    push(&mut state, Job::Watches);
}

fn queue(job: Job) {
    let mut state = answering();
    push(&mut state, job);
}

fn push(state: &mut Answering, job: Job) {
    // a program being given back is asked nothing more. looked at under the lock, so a
    // job is either here for `hang_up` to clear or is never queued
    #[cfg(unix)]
    if crate::running::detaching() {
        return;
    }
    state.queue.push_back(job);
    state.wake.notify_one();
    if state.running.is_some() {
        return;
    }
    #[cfg(unix)]
    if state.forking > 0 {
        // the fork's `after_in_parent` handler starts it, because a thread
        // started inside the window is one cpython counts
        return;
    }
    start(state);
}

/// put the answering thread on the process
///
/// the caller holds the lock for the whole transition, so there is never a
/// moment at which two threads are taking from the queue. `stopping` is cleared
/// here rather than after a join, because this is the one place it has to be
/// false and the only place that knows it is not about to be set again by a
/// concurrent fork
fn start(state: &mut Answering) {
    state.stopping = false;
    // the reader thread outlives this, so a thread that cannot be started is a
    // request the debugger would wait on for ever
    let spawned = own_thread::spawn("bpd-answer", answer_requests);
    match spawned {
        Ok(handle) => state.running = Some(handle),
        Err(error) => attach::fatal(&format!(
            "a request about a program that is running needs a thread of the \
             agent's own to answer it, and one could not be started: {error}"
        )),
    }
}

/// do jobs for as long as this thread holds the queue
fn answer_requests() {
    loop {
        let job = {
            let mut state = answering();
            loop {
                if state.stopping {
                    // the queue is left exactly as it is: what is in it is
                    // answered by the thread that comes after the fork, or by
                    // one that is held before then
                    return;
                }
                if let Some(job) = state.queue.pop_front() {
                    state.in_flight = true;
                    break job;
                }
                let wake = Arc::clone(&state.wake);
                state = wake.wait(state).expect(HELD_FOR);
            }
        };

        job.done();

        answering().in_flight = false;
    }
}

/// attach to the interpreter, answer one request, and detach
///
/// `try_attach` rather than `attach`: the interpreter can be finalizing, and a
/// thread that asks for one that is going never gets it back. that is refused
/// rather than passed over in silence, because the engine is waiting for an
/// answer to this one and the alternative is for it to learn only when the
/// connection closes under it
///
/// an error answering is handed back as one, exactly as it is on a held thread
/// — this is not inside a monitoring callback, so there is no frame of the
/// program's for it to be raised into, and there is nothing else it could be
fn answer_one(request: FromEngine) {
    let wanted = request
        .about_the_process()
        .unwrap_or_else(|| unreachable!("only a request about the process is answered here"))
        .to_string();

    let attached = Python::try_attach(|python| {
        // a thread of the agent's own, so what it writes answering is bpd's
        let _bpds = crate::watches::bpds_own();
        if let Err(error) = crate::session::about_the_process(python, request) {
            attach::send(&FromAgent::Refused {
                reason: Refusal::CouldNotAnswer {
                    wanted: wanted.clone(),
                    error: crate::conditions::capture(python, &error),
                },
            });
        }
    });

    if attached.is_none() {
        attach::send(&FromAgent::Refused {
            reason: Refusal::ProgramEnding { wanted },
        });
    }
}

/// do what the data breakpoints' callback left, attached
///
/// an interpreter that is finalizing is one whose program has ended, and what
/// was left is left: there is no thread to arm a landing for and no client
/// left to tell
fn watches_one() {
    // `None` is the interpreter going, and nothing is said about that here:
    // the engine is about to see the connection close
    let _finished = Python::try_attach(|python| {
        // a thread of the agent's own, so what it writes is bpd's
        let _bpds = crate::watches::bpds_own();
        crate::watches::deliver(python);
    });
}

/// take the answering thread off the process, because it is about to fork
///
/// called from `os.register_at_fork(before=…)`, on the thread that is forking,
/// with the GIL held. the GIL is given back **only** when an answer is in
/// flight, because that answer is what the join is waiting for and the GIL is
/// what it is waiting on — see the module note
#[cfg(unix)]
pub(crate) fn stand_down(python: Python<'_>) {
    let (handle, in_flight) = {
        let mut state = answering();
        state.forking += 1;
        state.stopping = true;
        state.wake.notify_all();
        let Some(handle) = state.running.take() else {
            // never started, or another fork is already in flight and has taken
            // it off
            return;
        };
        let in_flight = state.in_flight;
        (handle, in_flight)
    };

    if in_flight {
        python.detach(|| join(handle));
    } else {
        join(handle);
    }
    // what it had not come to, when a thread was held before this. one that is held from
    // here on finds it for itself
    crate::stops::hand_over();
}

/// wait for the answering thread to have gone
///
/// a join rather than a flag, because what cpython counts is operating system
/// threads, and a join that waits for the kernel — [`OwnThread::join`] — is
/// the only thing that says one has gone
#[cfg(unix)]
fn join(handle: OwnThread<()>) {
    // a panic in the agent is a broken invariant, and this is the one place it
    // would otherwise be swallowed
    if handle.join().is_err() {
        attach::fatal(
            "the thread that answers a running program panicked. requests about \
             the process would go unanswered, and the program is not being left \
             to run undebugged",
        );
    }
}

/// put the answering thread back, now that the fork is over
///
/// called from `os.register_at_fork(after_in_parent=…)`, in the process that
/// did the forking. it is started again only when something is waiting for it:
/// a session that never asked anything of a running program does not get a
/// thread because it forked
#[cfg(unix)]
pub(crate) fn resume_answering() {
    let mut state = answering();
    assert!(
        state.forking > 0,
        "every fork's `after_in_parent` handler follows its own `before` one"
    );
    state.forking -= 1;
    if state.forking > 0 || state.queue.is_empty() {
        return;
    }
    start(&mut state);
}

/// the program is over: do what is still queued, on this thread
///
/// called by the connection's reader once no thread of the program's is left —
/// see [`crate::last_thread`]. the answering thread is joined first, so that
/// one thread does the rest in order and nothing starts another: only the
/// reader and the program queue anything. what a data breakpoint's callback
/// left is part of it, as it is when a program ends on its main thread
#[cfg(unix)]
pub(crate) fn finish() {
    let running = {
        let mut state = answering();
        state.stopping = true;
        state.wake.notify_all();
        state.running.take()
    };
    if let Some(handle) = running {
        join(handle);
    }
    loop {
        // taken in a statement of its own, so the queue is not held while the
        // job is done
        let job = answering().queue.pop_front();
        let Some(job) = job else {
            return;
        };
        job.done();
    }
}

/// end the answering thread with the session it answered
///
/// for a program bpd gives back, which goes on running. an answer that is in
/// flight is finished first, and needs the interpreter, so **this is not called
/// holding the GIL**. what is still queued was asked by a client that has gone
#[cfg(unix)]
pub(crate) fn hang_up() {
    let running = {
        let mut state = answering();
        state.queue.clear();
        state.stopping = true;
        state.wake.notify_all();
        state.running.take()
    };
    if let Some(handle) = running {
        join(handle);
        return;
    }
    // a fork that is under way can have taken the thread to join it, with an answer
    // still in flight
    while answering().in_flight {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// give up the queue this process was forked holding
///
/// the requests in it were addressed to the process this one was forked from,
/// and the thread that was answering them did not survive the fork. the cell is
/// **replaced** rather than emptied, for the reasons [`crate::cells`] gives
#[cfg(unix)]
pub(crate) fn abandon() {
    ANSWERING.abandon();
}
