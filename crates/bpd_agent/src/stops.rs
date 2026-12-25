//! which threads are held, and which of them a request is about
//!
//! a stop holds **one thread**. every other thread in the process goes on
//! running, so more than one can be held at a time and each of them has to be
//! reachable independently. that is what this module is: a registry of held
//! threads, a mailbox per thread, and the routing that decides which mailbox a
//! request belongs in
//!
//! nothing here touches the interpreter. the routing runs on the connection's
//! reader thread, which has no GIL and must not take one while the program has a
//! thread — see [`crate::attach`]. every answer is computed on the python thread
//! the question is about, because an expression evaluated anywhere else would run
//! the program's code on the wrong thread

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use bpd_core::{FrameId, Holding, Refusal, Reported, StepKind, StopReason, Which};
use bpd_protocol::message::{FromAgent, FromEngine};

use crate::cells::ForkCell;
use crate::{attach, pause};

/// what a held thread is asked to do next
#[derive(Debug)]
pub(crate) enum Command {
    /// answer this, and stay held
    Answer(FromEngine),
    /// answer this as a [`FromAgent::Aside`], and stay held
    Aside(FromEngine),
    /// stop being held
    Resume,
    /// stop being held, and be held again where this step lands — into the
    /// call at that offset of the line, when one is named
    Step(StepKind, Option<u32>),
}

/// one held thread's queue of work
///
/// a mutex and a condition variable rather than a channel, because the held
/// thread waits on this with the GIL released and a `Receiver` cannot be shared
/// across that boundary
#[derive(Debug, Default)]
struct Mailbox {
    queue: Mutex<VecDeque<Command>>,
    ready: Condvar,
}

impl Mailbox {
    fn post(&self, command: Command) {
        self.queue
            .lock()
            .expect("a mailbox lock is only ever held to push or pop one command")
            .push_back(command);
        self.ready.notify_one();
    }

    /// the next command, waiting for one if there is none
    ///
    /// called with the GIL released, so the interpreter goes on running the
    /// rest of the program while this thread waits
    fn take(&self) -> Command {
        let mut queue = self
            .queue
            .lock()
            .expect("a mailbox lock is only ever held to push or pop one command");
        loop {
            if let Some(command) = queue.pop_front() {
                return command;
            }
            queue = self
                .ready
                .wait(queue)
                .expect("a mailbox lock is only ever held to push or pop one command");
        }
    }
}

#[derive(Debug)]
struct Entry {
    stop: u64,
    thread: u64,
    mailbox: Arc<Mailbox>,
    /// whether the thread was held with no python frame on it, which a step
    /// cannot start from
    frameless: bool,
    /// what the thread is answering aside, while it is — see
    /// [`FromEngine::Aside`]
    ///
    /// the thread takes nothing off its mailbox until it is done, so a request
    /// posted meanwhile would be waited on for as long as that takes
    aside: Option<&'static str>,
}

/// the last stop number handed out, so no two stops share one
///
/// outside the table it numbers, and an atomic, because a **forked child keeps
/// it**. the child's copy of the table names threads the fork did not copy and
/// is given up with the rest of the session, but the counter is inherited
/// memory and is left exactly where the fork found it
///
/// that is not a claim that two processes cannot land on the same number.
/// counting on from the same place, they can and will. what inheriting removes
/// is the collision resetting to one guarantees: a child that started again at
/// one would reissue, immediately, numbers its parent had **already reported**.
/// that a number can still name a stop in two sessions is why a
/// [`bpd_core::Stop`] is named by the session it arrived on, and why
/// `bpd_core::Addressed::of` refuses rather than picks when a number names two
static MINTED: AtomicU64 = AtomicU64::new(0);

/// the threads held right now
///
/// in a [`ForkCell`] because the connection's reader can be holding it at the copy, while
/// a thread is held, and a program thread can be inside [`enter`] holding
/// it while another thread of the same process calls `os.fork()`. what keeps
/// the last two apart today is the GIL on a gil build and `os.fork()`'s
/// stop-the-world on a free-threaded one — neither of which is a property of
/// this agent, and the second of which is an interpreter internal nothing
/// promises. so the child's copy is replaced rather than relied on
#[derive(Debug)]
struct Registry {
    held: Vec<Entry>,
}

static REGISTRY: ForkCell<Registry> = ForkCell::new(nothing_held);

/// what the registry holds before the first stop, and in a forked child
const fn nothing_held() -> Registry {
    Registry { held: Vec::new() }
}

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY
        .get()
        .lock()
        .expect("the stop registry is only ever held to look a thread up or add one")
}

/// give up the held-thread table this process was forked holding
///
/// the entries name threads the fork did not copy, so none of them is a thread
/// this process can answer for. the table is **replaced** rather than emptied
/// because emptying it means locking it, and a thread that was holding it at
/// the instant of the fork is one of the threads that did not survive
///
/// [`MINTED`] is deliberately not touched — see its own note
#[cfg(unix)]
pub(crate) fn abandon() {
    REGISTRY.abandon();
    FORKS.fetch_add(1, Ordering::Relaxed);
}

/// how many forks lie between this process and the one the agent was loaded in
///
/// what a [`Ticket`] is read against to say whose stop it is: a fork copies the
/// stack it was called on, and the stop it was called inside is on it
static FORKS: AtomicU64 = AtomicU64::new(0);

impl Registry {
    fn stops(&self) -> Vec<u64> {
        self.held.iter().map(|entry| entry.stop).collect()
    }

    /// the held thread that answers what is asked of the process, if one can
    ///
    /// the lowest-numbered held stop, so which thread answers a
    /// process-wide question is decided rather than raced. one that is
    /// answering something aside would answer this only after it
    fn free(&self) -> Option<&Entry> {
        self.held
            .iter()
            .filter(|entry| entry.aside.is_none())
            .min_by_key(|entry| entry.stop)
    }

    fn threads(&self) -> Vec<u64> {
        self.held.iter().map(|entry| entry.thread).collect()
    }
}

/// a thread's place in the registry, for as long as it is held
#[derive(Debug)]
pub(crate) struct Ticket {
    /// the stop number, which is what a frame id carries
    pub(crate) stop: u64,
    mailbox: Arc<Mailbox>,
    /// what [`FORKS`] was when the thread was held
    forks: u64,
}

impl Ticket {
    /// whether this is a stop of the process this one was forked from
    ///
    /// an expression evaluated at a stop can fork, and the child comes back out
    /// of it on a copy of the stack that was answering. the stop, and what was
    /// asked at it, are the parent's: the parent has the thread that is held and
    /// answers for it, and the mailbox here is one nothing will ever post to
    pub(crate) fn of_the_parent(&self) -> bool {
        // no stop is entered in a copy, so one it finds itself in is not its own
        #[cfg(unix)]
        if crate::forks::a_copy() {
            return true;
        }
        self.forks != FORKS.load(Ordering::Relaxed)
    }

    /// the next thing the engine wants, waiting with the GIL released
    pub(crate) fn next(&self) -> Command {
        self.mailbox.take()
    }
}

/// register a thread as held and tell the engine, in that order
///
/// the registration comes first so that a request naming this stop cannot
/// arrive before there is anything to route it to
pub(crate) fn enter(
    thread: u64,
    reason: StopReason,
    holding: Vec<Holding>,
    taken_off: Option<bpd_core::TakenOff>,
) -> Ticket {
    let mailbox = Arc::new(Mailbox::default());
    // minted outside the table's lock, which changes nothing about uniqueness:
    // the counter is what makes a number unique, and the table is only where
    // the thread holding it is looked up. what it buys is that the number
    // survives a fork while the table does not
    let stop = MINTED.fetch_add(1, Ordering::Relaxed) + 1;
    let frameless = matches!(
        reason,
        StopReason::Caught { file: None, .. } | StopReason::CatchFailed { file: None, .. }
    );
    {
        let mut registry = registry();
        #[cfg(unix)]
        take_over(&mailbox);
        registry.held.push(Entry {
            stop,
            thread,
            mailbox: Arc::clone(&mailbox),
            frameless,
            aside: None,
        });
    }

    attach::send(&FromAgent::Stopped {
        stop: Reported {
            stop,
            thread,
            reason,
            holding,
            taken_off: taken_off.map(Box::new),
        },
    });
    Ticket {
        stop,
        mailbox,
        forks: FORKS.load(Ordering::Relaxed),
    }
}

/// have a held thread answer what a fork took the answering thread off before
///
/// the caller holds the registry — see [`crate::unheld::taken_over`]
#[cfg(unix)]
fn take_over(mailbox: &Mailbox) {
    for request in crate::unheld::taken_over() {
        mailbox.post(Command::Answer(request));
    }
}

/// [`take_over`], for a thread that was held before the fork took the answering thread off
#[cfg(unix)]
pub(crate) fn hand_over() {
    let registry = registry();
    if let Some(entry) = registry.free() {
        take_over(&entry.mailbox);
    }
}

/// the threads that are held right now
pub(crate) fn held_threads() -> Vec<u64> {
    registry().threads()
}

/// take a stop out of the registry from the thread it is holding
///
/// every other way out of the registry is the connection's reader thread
/// removing an entry and then waking the thread it belonged to. a **restart**
/// is the one request whose answer ends the stop that answered it: the thread
/// has to run for the caller to make the call again, so it lets itself go, and
/// it deregisters here so nothing routes a later request to a mailbox no thread
/// is waiting on
///
/// no acknowledgement is sent from here. the answer to the restart is what says
/// the thread was let go, and a second message saying so would be a resume the
/// client never asked for
///
/// an entry that is already gone is **not** an error. the reader thread takes
/// one out for a resume without waiting for the held thread to notice, so a
/// resume that arrived while this stop was answering has already done this —
/// and both of them wanted the same thing. what would be an error is leaving one
/// behind, which is what this is here to prevent
pub(crate) fn leave(stop: u64) {
    let mut registry = registry();
    if let Some(index) = registry.held.iter().position(|entry| entry.stop == stop) {
        registry.held.remove(index);
    }
}

/// answer what was asked aside of `stop`
///
/// the thread is free again before the answer goes out, so a client that reads
/// it and asks something else at once is not told the thread is busy
pub(crate) fn answer_aside(stop: u64, answer: FromAgent) {
    if let Some(entry) = registry().held.iter_mut().find(|entry| entry.stop == stop) {
        entry.aside = None;
        // asked while this was busy, with no other thread to ask
        #[cfg(unix)]
        take_over(&entry.mailbox);
    }
    attach::send(&FromAgent::Aside {
        stop,
        answer: Box::new(answer),
    });
}

/// the stop holding a thread, if bpd is holding it
pub(crate) fn held_for(thread: u64) -> Option<u64> {
    registry()
        .held
        .iter()
        .find(|entry| entry.thread == thread)
        .map(|entry| entry.stop)
}

/// what a request is addressed to
#[derive(Debug, Clone, Copy)]
enum Address {
    /// any held thread will do, because the answer is about the process
    ///
    /// and when there is none, [`crate::unheld`]'s own thread does: the answer
    /// is about the process either way, and a program that is running is a
    /// process
    Any,
    /// the thread one stop is holding
    Stop(u64),
    /// the thread the stop a frame id belongs to is holding
    Frame(FrameId),
}

/// hand a request to the thread it is about, or refuse it saying why there is
/// no such thread
pub(crate) fn route(request: FromEngine) {
    // about the process rather than about one thread of it — the breakpoint
    // table, the source maps, the thread census, the code of a file. which
    // those are is decided once, in `bpd_protocol`, because the engine reads
    // the same list to decide what it may send to a running program
    if request.about_the_process().is_some() {
        deliver(Address::Any, request);
        return;
    }
    let request = match request {
        FromEngine::Aside { asked } => {
            aside(*asked);
            return;
        }
        FromEngine::Ending { at } => {
            crate::conditions::ending(at);
            return;
        }
        request => request,
    };

    let address = match &request {
        FromEngine::Resume { which } => {
            resume(which);
            return;
        }
        // a step is a resume with instrumentation, so it leaves the registry
        // the way a resume does rather than being answered inside the stop
        FromEngine::Step { stop, kind, target } => {
            step(*stop, *kind, *target);
            return;
        }
        // the one request that holds a thread rather than being answered on
        // one. it is armed on a thread of the agent's own, because there is no
        // thread of the debuggee's waiting to be asked
        FromEngine::Pause => {
            pause::request();
            return;
        }
        // the same, and for the same reason: it lets threads go, and it is
        // answered on a thread of the agent's own
        #[cfg(unix)]
        FromEngine::Detach if attach::adopted() => {
            crate::running::request_detach();
            return;
        }
        // a program bpd started is ended with its session, not given back,
        // and the engine never asks one to detach — see `Debuggee::detach`
        FromEngine::Detach => attach::lost(
            "the debugger asked a program it started to detach, which only a \
             program it attached to can",
        ),
        request => addressed(request),
    };
    deliver(address, request);
}

/// the thread a request about one stop is answered on
fn addressed(request: &FromEngine) -> Address {
    match request {
        FromEngine::Stack { stop, .. } | FromEngine::StopTheWorld { stop, .. } => {
            Address::Stop(*stop)
        }
        FromEngine::Variables { frame, .. }
        | FromEngine::Facts { frame, .. }
        | FromEngine::TemplateContext { frame, .. }
        | FromEngine::Evaluate { frame, .. }
        | FromEngine::Retainers { frame, .. }
        | FromEngine::Source { frame, .. }
        | FromEngine::SetVariable { frame, .. }
        | FromEngine::SetNextStatement { frame, .. }
        | FromEngine::RestartFrame { frame, .. }
        | FromEngine::StepInTargets { frame }
        | FromEngine::DataBreakpointInfo { frame, .. } => Address::Frame(*frame),
        // `FromEngine` is non-exhaustive, so a newer engine could ask for
        // something this build cannot do. carrying on regardless would leave a
        // request unanswered and a debugger waiting for it
        other => attach::lost(&format!(
            "the debugger asked for {other:?}, which this agent does not understand"
        )),
    }
}

/// hand a request to the thread it is about, to be answered whenever it is done
fn aside(request: FromEngine) {
    let address = addressed(&request);
    let (Address::Stop(stop) | Address::Frame(FrameId { stop, .. })) = address else {
        unreachable!("only a request about one stop is asked aside, and this was {request:?}")
    };
    let mut registry = registry();
    let refused = match registry.held.iter_mut().find(|entry| entry.stop == stop) {
        Some(entry) => match entry.aside {
            None => {
                entry.aside = Some(request.wanted());
                entry.mailbox.post(Command::Aside(request));
                return;
            }
            // an answer names the stop and no more, so the engine keeps to one
            // at a time. a refusal here would read as the answer to the other
            Some(answering) => attach::lost(&format!(
                "the debugger asked for {} aside of stop {stop}, whose thread is \
                 still answering {answering}",
                request.wanted()
            )),
        },
        None => not_held(address, &registry),
    };
    drop(registry);
    attach::send(&FromAgent::Aside {
        stop,
        answer: Box::new(FromAgent::Refused { reason: refused }),
    });
}

fn busy(stop: u64, answering: &str) -> Refusal {
    Refusal::Busy {
        stop,
        answering: answering.to_string(),
    }
}

/// why nothing answers a request about a stop that is not held
fn not_held(address: Address, registry: &Registry) -> Refusal {
    let held = registry.stops();
    match address {
        Address::Stop(stop) => Refusal::NoSuchStop { stop, held },
        Address::Frame(frame) => Refusal::StaleFrame { frame, held },
        Address::Any => unreachable!("a request about the process names no stop to be held"),
    }
}

fn deliver(address: Address, request: FromEngine) {
    let registry = registry();
    let found = match address {
        Address::Any => registry.free(),
        Address::Stop(stop) => registry.held.iter().find(|entry| entry.stop == stop),
        Address::Frame(frame) => registry.held.iter().find(|entry| entry.stop == frame.stop),
    };

    match found {
        Some(&Entry {
            stop,
            aside: Some(answering),
            ..
        }) => {
            drop(registry);
            attach::send(&FromAgent::Refused {
                reason: busy(stop, answering),
            });
        }
        Some(entry) => {
            let mailbox = Arc::clone(&entry.mailbox);
            drop(registry);
            mailbox.post(Command::Answer(request));
        }
        None => {
            // no held thread is free and the answer is about the process, so it
            // is answered on a thread of the agent's own while the program goes
            // on running
            //
            // with the registry still held, so a thread that is held next finds it
            // queued
            if matches!(address, Address::Any) {
                crate::unheld::answer(request);
                drop(registry);
                return;
            }
            let reason = not_held(address, &registry);
            drop(registry);
            attach::send(&FromAgent::Refused { reason });
        }
    }
}

/// let one held thread go, with a step armed on it
///
/// acknowledged as a resume of that thread, before it is woken, for the same
/// reason a resume is: the landing is a stop of its own and must not arrive
/// ahead of the acknowledgement that the thread was let go at all
fn step(stop: u64, kind: StepKind, target: Option<u32>) {
    let mut registry = registry();
    let Some(index) = registry.held.iter().position(|entry| entry.stop == stop) else {
        let held = registry.stops();
        drop(registry);
        attach::send(&FromAgent::Refused {
            reason: Refusal::NoSuchStop { stop, held },
        });
        return;
    };
    // refused here, while the thread is still held, rather than after it was
    // let go and found nothing to arm the step on
    if registry.held[index].frameless {
        let thread = registry.held[index].thread;
        drop(registry);
        attach::send(&FromAgent::Refused {
            reason: Refusal::NoFrameToStepFrom { stop, thread },
        });
        return;
    }

    let entry = registry.held.remove(index);
    drop(registry);
    attach::send(&FromAgent::Resumed {
        threads: vec![entry.thread],
    });
    entry.mailbox.post(Command::Step(kind, target));
}

/// let held threads go
///
/// all or nothing when threads are named: a resume that let some of them go and
/// refused the rest would leave the client's idea of what is held different
/// from the agent's, with nothing saying which is right
/// let every held thread go, saying so — what a detach does for a stop that
/// raced the engine's own resume
pub(crate) fn resume_all() {
    resume(&Which::All);
}

fn resume(which: &Which) {
    let mut registry = registry();

    let taken = match which {
        Which::All => std::mem::take(&mut registry.held),
        Which::Named { threads } => {
            let mut taken = Vec::with_capacity(threads.len());
            for thread in threads {
                let found = registry
                    .held
                    .iter()
                    .position(|entry| entry.thread == *thread);
                let Some(index) = found else {
                    registry.held.append(&mut taken);
                    registry.held.sort_by_key(|entry| entry.stop);
                    let held = registry.threads();
                    drop(registry);
                    attach::send(&FromAgent::Refused {
                        reason: Refusal::ThreadNotHeld {
                            thread: *thread,
                            held,
                        },
                    });
                    return;
                };
                taken.push(registry.held.remove(index));
            }
            taken
        }
    };

    let threads = taken.iter().map(|entry| entry.thread).collect();
    drop(registry);

    // acknowledged before anything is woken, so a thread that stops again
    // immediately cannot report it ahead of being told it was resumed
    attach::send(&FromAgent::Resumed { threads });
    for entry in taken {
        entry.mailbox.post(Command::Resume);
    }
}
