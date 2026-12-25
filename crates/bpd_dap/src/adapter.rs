//! the adapter: DAP messages in, [`Request`]s out, events back
//!
//! ## what it does not do
//!
//! it makes no decision about the program. every question a client asks becomes
//! a [`Request`], and the answer is rendered rather than interpreted — where a
//! breakpoint bound, why one did not, what a value was cut by. the two things
//! that look like decisions are not:
//!
//! - **the breakpoint set is reassembled.** DAP replaces the breakpoints of one
//!   *file*; [`Request::SetBreakpoints`] replaces the whole set, because a
//!   debugger that accumulates edits has two ideas of what is set. so the
//!   adapter keeps what each file last asked for and sends the union. it is
//!   bookkeeping about what the client said, not about the program
//! - **a reference is a handle.** DAP needs an opaque number where bpd has a
//!   [`bpd_core::FrameId`] that carries its stop. [`crate::handles`] is that
//!   table, and it is what keeps the staleness detection that DAP's model
//!   throws away
//!
//! ## the two threads, and why there are two
//!
//! while the program is running the main thread waits for it in slices, and
//! between slices it answers whatever the client has already sent: what is
//! about the process — `threads`, the breakpoints, the process-wide `bpd/`
//! extensions — is answered by the agent on a thread of its own while the
//! program runs, and what is read off a frame is refused at once, naming what
//! to do. the two things that must reach the program **during** a slice — stop
//! it, or end it — cannot wait for one to end, so a reader thread owns the
//! client's input and an [`Interrupt`], and answers `pause` and `disconnect`
//! itself, and sends `terminate`'s signal before queueing it; everything else
//! is queued for the main thread
//!
//! an editor depends on that order. intellij asks `threads` before anything
//! else and waits for the answer — including before it sends the `pause` a
//! person has just clicked — so an adapter that left `threads` for the next
//! stop was one whose program could not be paused from the editor at all
//!
//! ## the configuration phase, which happens before there is a program
//!
//! DAP's handshake is not "launch, then configure". the adapter answers
//! `initialize`, sends `initialized` — which the spec defines as "the debug
//! adapter is ready to accept configuration requests" — and the client then
//! sends `setBreakpoints`, `setExceptionBreakpoints` and `configurationDone`.
//! **`launch` is ordered against none of that.** the spec says only that the
//! client sends it "at any point after the client receives the capabilities",
//! and the two real clients sit at the two ends of that: vs code sends `launch`
//! immediately and configures afterwards, and the intellij platform configures
//! first and sends `launch` last
//!
//! so the adapter has to be able to be configured with no program in it, and
//! this is what that costs:
//!
//! - **a breakpoint set before there is a program is held, not refused.** it is
//!   answered with [`bpd_core::Resolved::without_a_program`] — unbound,
//!   `pending`, with the reason — and armed for real the moment a session
//!   exists, which the client hears as a `breakpoint` event. refusing it
//!   instead is what made every intellij breakpoint vanish: the request was
//!   answered `nothing has been launched yet`, the client dropped it, and the
//!   program ran to the end past a line the user was waiting at
//! - **nothing is claimed to be armed.** a pre-launch answer says `verified:
//!   false`, because at that moment there is no interpreter watching anything.
//!   this is the whole rule the debugger exists for and it does not bend for a
//!   handshake: an answer never says more than is known
//! - **`configurationDone` may arrive before `launch`.** it is recorded and the
//!   program is let go at whichever of the two comes second — see [`Adapter::begin`]
//!
//! what the adapter is *not* doing here is deciding anything about the program.
//! "there is no session on this connection" is a fact about the connection, and
//! the word for what a breakpoint is then is [`bpd_core::Unbound::NoProgram`],
//! in the core, where both front ends read the same one

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bpd_core::watch::{
    DataBreakpoint, Held as Kept, Hop, Target, WatchAccess, Watchable, Write as Written,
};
use bpd_core::{
    Accessed, Addressed, Binding, Detail, Evaluated, Forwarded, FrameId, LogRecord, Progress,
    Reporting, Request, Resolved, Response, Running, Scope, Selection, SessionId, SourceBreakpoint,
    StepKind, Stop, StopReason, Suspend, Value, Which, exit_code,
};

use crate::capabilities::capabilities;
use crate::configuration::Configuration;
use crate::exceptions::{self, Exceptions};
use crate::handles::{Handle, Handles, Step};
use crate::render::{expandable, summary};
use crate::session::{
    Elsewhere, Failed, Interrupt, Launcher, ProgramOutput, Session, Started, Stream, Transport,
    describe,
};
use crate::wire::{Incoming, Reader, Writer};

/// the shared writing end of the client connection
type Output = Arc<Mutex<Writer<Box<dyn Write + Send>>>>;

/// the handle the reader thread uses to reach a running program
type Held = Arc<Mutex<Option<Box<dyn Interrupt>>>>;

/// how long a refused launch waits for a client to say goodbye
///
/// long enough for a client that answers a failed launch by disconnecting —
/// which is one round trip on a connection that is already open — and short
/// enough that a client which never answers is not what the run is waiting on
const FAREWELL: Duration = Duration::from_secs(2);

/// how often that wait looks
const FAREWELL_POLL: Duration = Duration::from_millis(10);

/// how the adapter's loop ended, which decides whether to wait for the client
///
/// the difference is whether there is anything left to hear. a session that ran
/// ends when the client hangs up, and joining the reader is what puts the answer
/// to its `disconnect` on the wire before this process goes away — but a session
/// that never began ends with a client which may say nothing ever again, and
/// waiting on one is the hang this distinction exists to remove
enum Ended {
    /// the client went away, asked to disconnect, or the program finished
    WithTheClient,
    /// `launch` or `attach` was refused, and there was never a session
    NothingToDebug,
}

/// whether this request is one a session's existence depends on
///
/// the two that bring a session into being. every other request is asked *of* a
/// session and refusing one leaves it standing
fn begins_a_session(message: &Incoming) -> bool {
    matches!(message.command.as_deref(), Some("launch" | "attach"))
}

/// serve one DAP client over `input` and `output`
///
/// returns when the client hangs up or disconnects, or when a `launch` this
/// adapter refused leaves no session to serve. the debuggee never outlives it:
/// a client that vanishes leaves a program running with nothing watching it,
/// which is the state the agent itself refuses to be in
///
/// what it returns is what the program this session launched exited with, when
/// bpd read one: the same status the client was sent in `exited`. `None` is a
/// session whose program bpd did not see exit — it never launched one, the
/// client ended it, or it was not bpd's child to read. what the caller does
/// with it is the caller's: whoever started a `--listen` adapter started it in
/// the program's place, and an editor that spawned one on its pipes did not
///
/// # errors
///
/// when the connection to the client fails
pub fn serve(
    launcher: &dyn Launcher,
    input: Box<dyn Read + Send>,
    output: Box<dyn Write + Send>,
    transport: &Transport,
) -> Result<Option<ExitStatus>, crate::wire::Error> {
    serve_writing(launcher, input, Writer::new(output), transport)
}

/// [`serve`], writing through a writer that may already have said something —
/// the introduction an adapter that connected out makes, see [`crate::connect`]
pub(crate) fn serve_writing(
    launcher: &dyn Launcher,
    input: Box<dyn Read + Send>,
    output: Writer<Box<dyn Write + Send>>,
    transport: &Transport,
) -> Result<Option<ExitStatus>, crate::wire::Error> {
    let output: Output = Arc::new(Mutex::new(output));
    let interrupt: Held = Arc::new(Mutex::new(None));
    let stopping = Arc::new(AtomicBool::new(false));
    let adopted = Arc::new(AtomicBool::new(false));
    let (queue, commands) = channel();

    let reader = std::thread::Builder::new()
        .name("bpd-dap-client".to_string())
        .spawn({
            let output = Arc::clone(&output);
            let interrupt = Arc::clone(&interrupt);
            let stopping = Arc::clone(&stopping);
            let adopted = Arc::clone(&adopted);
            move || {
                read_client(
                    Reader::new(input),
                    &output,
                    &interrupt,
                    &queue,
                    &Leaving {
                        stopping: &stopping,
                        adopted: &adopted,
                    },
                )
            }
        })
        .map_err(|source| crate::wire::Error::Connection { source })?;

    let mut adapter = Adapter::new(output, interrupt, stopping, adopted, transport.clone());
    let served = adapter.run(launcher, &commands);

    // whatever the client sent and has not been answered, before the connection
    // goes. a `disconnect` is answered by the reader thread the moment it
    // arrives — which is the whole point of there being a reader thread — so it
    // overtakes every request already queued for the session, and those would
    // otherwise reach the end of this function unanswered
    //
    // an unanswered request is not a small thing on this protocol: a DAP client
    // holds a future per request, and a stream that ends with them outstanding
    // is a client completing them with "the connection closed" rather than with
    // an answer. it is the same rule the deferred queue follows — a client is
    // entitled to send whatever it likes; what it is not entitled to is having
    // it silently disappear
    adapter.refuse_what_is_left(&commands);

    // the reader owns the client's input and ends when the client hangs up.
    // joining it means the answer to a `disconnect` is written before this
    // process goes away
    //
    // **except when the session never began.** a refused `launch` has already
    // had its error response and its `terminated` written — every send flushes,
    // so nothing of ours is outstanding — and what is left is a client that has
    // been told everything and may never speak again. waiting for one to hang
    // up is precisely the hang this avoids: under `by run` bpd *is* `$PYTHON`,
    // so bpd lingering is the whole run lingering, and the temporary build tree
    // lingering with it
    if matches!(served, Ok(Ended::NothingToDebug)) {
        // a client that tears a failed launch down itself is answered: its
        // `disconnect` is handled by the reader thread, which ends once it has.
        // so the wait is for that and nothing else, and it is **bounded** —
        // a client that says nothing costs this and not the rest of the run,
        // which is the whole failure being fixed
        let deadline = Instant::now() + FAREWELL;
        while !reader.is_finished() && Instant::now() < deadline {
            std::thread::sleep(FAREWELL_POLL);
        }
        return Ok(adapter.program_exit);
    }

    let read = reader.join();
    served?;
    match read {
        Ok(read) => read.map(|()| adapter.program_exit),
        Err(panicked) => std::panic::resume_unwind(panicked),
    }
}

/// the configuration fields that say how to **start** a program, which an
/// `attach` naming `processId` refuses, each with what it would have done
const STARTING_FIELDS: [(&str, &str); 8] = [
    ("program", "names a script to run"),
    ("args", "are the arguments a program is started with"),
    ("launcher", "says the script started is a launcher"),
    ("python", "names the interpreter to start it under"),
    ("console", "says where a started program's streams go"),
    (
        "inheritStdin",
        "hands a started program this adapter's stdin",
    ),
    (
        "noDebug",
        "asks for a program to be started without a debugger",
    ),
    (
        "stopOnEntry",
        "holds a program before its first statement, and this one ran its first \
         statement before bpd arrived. set a breakpoint, or pause it",
    ),
];

/// what the reader shares with the session about how this connection ends
struct Leaving<'a> {
    /// set when the session is stopping and takes no more messages
    stopping: &'a AtomicBool,
    /// set when the program is one bpd attached to rather than started
    adopted: &'a AtomicBool,
}

/// read the client, answering the two things a running program can be asked
fn read_client(
    mut reader: Reader<Box<dyn Read + Send>>,
    output: &Output,
    interrupt: &Held,
    queue: &Sender<Incoming>,
    leaving: &Leaving<'_>,
) -> Result<(), crate::wire::Error> {
    let stopping = leaving.stopping;
    // whether a `terminate` has asked the program to end and its grace is
    // running, which a `disconnect` after it must not cut short
    let mut terminating = false;
    loop {
        let message = match reader.next_message() {
            Ok(Some(message)) => message,
            // a client going during a `terminate` is a client that has said how
            // it wants the program ended and is not staying to watch: the grace
            // runs its course, which is what the session waits out when this
            // thread has gone without saying the session is stopping
            Ok(None) if terminating => return Ok(()),
            Err(error) if terminating => return Err(error),
            Ok(None) => {
                // the client vanished without saying so. the debuggee is not
                // left running with nothing watching it — and a failure here is
                // not reportable, because the only thing left that could be
                // told is the process that has just been asked to stop existing
                stopping.store(true, Ordering::Relaxed);
                drop(end_debuggee(interrupt));
                return Ok(());
            }
            Err(error) => {
                stopping.store(true, Ordering::Relaxed);
                drop(end_debuggee(interrupt));
                return Err(error);
            }
        };

        // a response is the client answering **this adapter**, and it is queued
        // whatever it is called: a response carries the command it answers, so
        // dispatching on the name alone would read the answer to a question of
        // the adapter's as a request of the client's
        if message.kind == "response" {
            if queue.send(message).is_err() {
                return Ok(());
            }
            continue;
        }

        match message.command.as_deref() {
            Some("pause") => {
                let delivered = match interrupt.lock().expect(REACHING).as_mut() {
                    Some(reaching) => reaching
                        .deliver(&Request::Pause)
                        .map_err(|error| describe(error.as_ref())),
                    None => Err("no program is running yet, so there is no thread to hold. \
                                 a pause is answered by whichever thread reaches a line first"
                        .to_string()),
                };
                let mut writer = output.lock().expect(WRITING);
                match delivered {
                    Ok(()) => writer.respond(&message, None)?,
                    Err(reason) => writer.refuse(&message, &reason)?,
                }
            }

            // the graceful end. the program is asked the way it can handle, at
            // once, and the session goes on: the program ending is reported as
            // any end is — `exited` with what it exited with, then
            // `terminated` — and the request itself goes to the session, which
            // lets go of whatever is held so the program can act on it. one that
            // has not ended within `GRACE` is ended
            //
            // the spec asks no more than the signal — *"typically a debug
            // adapter implements terminate by sending a software signal which
            // the debuggee intercepts in order to clean things up properly
            // before terminating itself"* — and lets a debuggee veto it. the
            // bound is bpd's: a client that pressed Stop is not asking to be
            // vetoed, and the intellij platform ends the process itself after
            // asking. debugpy 1.8.20 kills on `terminate`, measured: a `SIGTERM`
            // handler never runs there
            //
            // on windows there is no signal to ask with, and `terminate` ends
            // the program the way `disconnect` does, below
            Some("terminate") if cfg!(unix) && ask_debuggee_to_end(interrupt) => {
                let interrupt = Arc::clone(interrupt);
                let watching = std::thread::Builder::new()
                    .name("bpd-dap-grace".to_string())
                    .spawn(move || {
                        std::thread::sleep(GRACE);
                        // a program that ended in time is reaped, and ending a
                        // reaped one is the request already satisfied
                        drop(end_debuggee(&interrupt));
                    });
                if let Err(source) = watching {
                    return Err(crate::wire::Error::Connection { source });
                }
                terminating = true;
                if queue.send(message).is_err() {
                    return Ok(());
                }
            }

            // a `disconnect` that does not end the program: `terminateDebuggee:
            // false`, which bpd advertises honouring, and one that leaves it
            // unsaid while a `terminate`'s grace is running. the spec ends a
            // launched debuggee on `disconnect` *unless* that field says
            // otherwise, and a graceful end under way is the debuggee being
            // ended — measured in pycharm 263.7649, whose Stop sends
            // `terminate` and then `disconnect` with `terminateDebuggee: false`
            // 3 ms later: a kill here gave the program's handler 26 ms
            //
            // the session lets the program go and waits for it to end — so it
            // goes to the session, and this thread reads no further: the
            // client going after this is not a reason to end the program
            //
            // a program bpd **attached** to is given back unless the client
            // asks for it to be ended, which is the spec's default for a
            // session that began with `attach` — and the session is what
            // detaches it
            Some("disconnect")
                if !message.arguments["terminateDebuggee"]
                    .as_bool()
                    .unwrap_or(!terminating && !leaving.adopted.load(Ordering::Relaxed)) =>
            {
                // a session that has stopped taking messages has ended
                // already, and there is nothing left to let go
                drop(queue.send(message));
                return Ok(());
            }

            Some("disconnect" | "terminate") => {
                stopping.store(true, Ordering::Relaxed);
                let ended = end_debuggee(interrupt);
                let mut writer = output.lock().expect(WRITING);
                writer.respond(&message, None)?;
                // a program bpd did not start cannot be ended by bpd, and the
                // client is told which of the two happened rather than reading
                // the `terminated` below as a program that has been stopped.
                // what really ends one is the agent inside it: the control
                // connection goes when this process does, and the agent will
                // not carry the debuggee on without a debugger
                if let Err(reason) = ended {
                    writer.event(
                        "output",
                        &serde_json::json!({
                            "category": "console",
                            "output": format!("bpd did not end the program: {reason}\n"),
                        }),
                    )?;
                }
                writer.event("terminated", &serde_json::json!({}))?;
                return Ok(());
            }

            _ => {
                if queue.send(message).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

/// where a released program's reports go: nowhere, because the client that
/// would have been told has disconnected
struct Unheard;

impl Reporting for Unheard {
    fn logged(&mut self, _: LogRecord) {}
    fn pausing(&mut self, _: Vec<u64>) {}
    fn spawned(&mut self, _: bpd_core::Spawn) {}
    fn blind_to(&mut self, _: bpd_core::Blindspot) {}
    fn attached(&mut self, _: SessionId) {}
    fn recomposed(&mut self, _: bpd_core::Recomposed) {}
    fn missed(&mut self, _: bpd_core::Missed) {}
    fn unheld(&mut self, _: bpd_core::Unheld) {}
}

/// ask the debuggee to end, the way it can handle, if one was ever started
///
/// `false` when bpd did not start it: there is nothing to signal, and the
/// `disconnect` path is what says so to the client
fn ask_debuggee_to_end(interrupt: &Held) -> bool {
    interrupt
        .lock()
        .expect(REACHING)
        .as_mut()
        .is_none_or(|reaching| reaching.ask_to_end().is_ok())
}

/// how long a program asked to end by `terminate` has before it is ended
///
/// long enough for a handler that saves its work or closes what it holds, and
/// short enough for a person who pressed Stop. a handler that needs longer is
/// asked with a `SIGTERM` to bpd, which waits for as long as the program takes
const GRACE: Duration = Duration::from_secs(5);

/// end the debuggee, if one was ever started, and say why not if it was not
///
/// the one that cannot be ended is the one bpd did not **start**: a session
/// that arrived on bpd's listener, and a launch the client ran in a terminal it
/// owns. there is nothing to signal and nothing to reap, and it is refused by
/// name rather than quietly doing nothing — so the reason comes back here for
/// a caller that still has a client to tell
fn end_debuggee(interrupt: &Held) -> Result<(), String> {
    match interrupt.lock().expect(REACHING).as_mut() {
        Some(reaching) => reaching
            .terminate()
            .map_err(|error| describe(error.as_ref())),
        None => Ok(()),
    }
}

/// how long one turn of the adapter's wait sits on the program
///
/// the wait is sliced rather than open ended, and it is the price of a second
/// connection. two DAP connections serve two sessions of **one** debuggee, and
/// the engine is one object: a wait that blocked in it until the program stopped
/// would hold it for as long as the program ran, and the other connection could
/// not ask anything — including the resume a held child is waiting for
///
/// nothing is reported at the end of a slice. the client's `continue` was
/// answered before the wait began, so there is nothing outstanding for a timeout
/// to be the answer to, and the loop simply waits again. the engine already
/// polls its listener inside a wait, so this changes what is held rather than
/// what is done
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// how long the adapter waits for a client to answer a `runInTerminal`
///
/// generous, because answering it means a client opening a terminal and a
/// person may be asked to allow it. bounded all the same: the whole point of
/// waiting for the answer is that a client which cannot start the program says
/// so, and a wait with no end would turn one that says nothing into a session
/// that hangs with no cause
const TERMINAL_PATIENCE: Duration = Duration::from_secs(30);

/// the field a `startDebugging` configuration names the session in
///
/// bpd's own, because DAP has no field for one: a session **is** a connection
/// there, so what the spec provides is this reverse request and a configuration
/// the adapter fills in
const SESSION_FIELD: &str = "bpdSession";

/// the field an `attach` names a running process in
///
/// the name debugpy and the VS Code python extension use for the same thing,
/// so a configuration written for one reads the same here
const PROCESS_FIELD: &str = "processId";

const WRITING: &str =
    "nothing panics holding the client's output: every path through it is a write";
const REACHING: &str =
    "nothing panics holding the interrupt: every path through it is a send or a kill";

/// how the DAP adapter answers one client
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a separate fact about the session that the protocol's order \
              of events decides, and they do not make up one state machine"
)]
struct Adapter {
    output: Output,
    interrupt: Held,
    stopping: Arc<AtomicBool>,
    /// whether the program is one bpd attached to, shared with the reader so
    /// that a `disconnect` gives it back rather than ending it
    adopted: Arc<AtomicBool>,
    /// where a second session of this debuggee could reach this adapter
    ///
    /// read once, when a launch asks for the program's forked children to be
    /// debugged: a `startDebugging` reverse request is only honest if the
    /// session it asks for can arrive
    transport: Transport,
    /// what the client said it could do, in `initialize`
    client: ClientCan,
    /// what the client has sent and has not been answered yet, oldest first
    ///
    /// two things put a message here. the answer to a `runInTerminal` is the
    /// one thing the adapter waits for on the client's own channel, and
    /// anything else that arrives in that window is set aside rather than
    /// dropped or answered out of turn. and a message the run loop found waiting
    /// is parked here while it looks at the program first, so a turn that ends
    /// early still leaves it where it will be answered. a client is entitled to
    /// send whatever it likes; what it is not entitled to is having it silently
    /// disappear
    deferred: Vec<Incoming>,
    session: Option<Box<dyn Session>>,
    configuration: Option<Configuration>,
    /// whether the client has sent `configurationDone`
    ///
    /// on its own it says nothing about whether there is a program: a client
    /// may finish configuring before it asks for one. what it decides is
    /// whether [`Self::begin`] can run yet, and the other half of that is
    /// [`Self::session`]
    configured: bool,
    /// whether the program has been armed and let go
    ///
    /// the gate that used to be [`Self::configured`], and it is not the same
    /// question. nothing is announced before this: a `stopped` event for the
    /// entry stop sent while the adapter is still arming the configuration is a
    /// stop the client is not ready to render — and the arming itself asks the
    /// session things, so a gate that was already open by then would announce
    /// the entry stop of a program the client asked to run straight past
    begun: bool,
    /// whether a `terminate` has asked the program to end, so that whatever
    /// stops from here on is let go — see [`Self::terminate`]
    ending: bool,
    /// how this connection's session came to it — see [`Arrival`]
    arrival: Arrival,
    exited: bool,
    /// what the program this session launched exited with, once bpd read it
    ///
    /// kept for whoever started the adapter rather than for the client, which
    /// was told in the `exited` event. see [`serve`]
    program_exit: Option<ExitStatus>,
    handles: Handles,
    threads: ThreadIds,
    /// the stops the client has already been told about
    announced: Vec<Stop>,
    /// why each held thread stopped, for `exceptionInfo`
    reasons: BTreeMap<u64, StopReason>,
    /// whether each held stop was announced as holding the whole program
    ///
    /// remembered rather than recomputed, because a `stopped` event sent for a
    /// stop that is already held — which is what a `goto` and a `restartFrame`
    /// produce — has to say the same thing about the other threads as the event
    /// that announced it. asking again would be asking the world to stop a
    /// second time, and answering `false` because nothing was asked would tell
    /// the client threads are running that this stop is holding
    worlds: BTreeMap<u64, bool>,
    breakpoints: FileBreakpoints,
    /// the ids answered while there was no program to bind them in
    ///
    /// what [`Self::arm_what_was_held`] has to go back and correct. the client
    /// was told these are `pending` — true when it was said, and no longer true
    /// once an interpreter exists — so each one gets a `breakpoint` event with
    /// where it really went. an id that is not in here was answered against a
    /// real session and needs no second answer
    unarmed: BTreeSet<u32>,
    /// what the two requests that set exception rules last asked for
    ///
    /// held while there is no program for the reason the breakpoints are.
    /// `setExceptionBreakpoints` is part of the same configuration phase and
    /// arrives in the same place, and an adapter that held one and dropped the
    /// other would be a debugger that stops on breakpoints and not on
    /// exceptions depending on which client asked
    exceptions: Exceptions,
    /// what `bpd/setCatchpoints` last asked for, and whether it is still to be
    /// sent because there was no program to send it to
    ///
    /// held for the reason the exception filters are: a client sets them in the
    /// configuration phase, before there is an interpreter to check a name
    /// against
    catchpoints: (Vec<bpd_core::Catchpoint>, bool),
    /// whether the recomposition stream was last asked on or off while there
    /// was no program, if it was asked at all
    ///
    /// held for the reason the exception filters are. a client asks for the
    /// stream so that it sees the first frame, and a client that launches last
    /// asks before there is a program: refused there, the stream began at the
    /// first stop, after the frames it was asked for
    watch: Option<bool>,
    /// the data breakpoints the last `setDataBreakpoints` asked for, under the
    /// ids this adapter minted them with
    ///
    /// not held for a program that does not exist yet, and not sent again to
    /// one that starts later: a `dataId` names one dict of one process, and
    /// there is no place in a program that has not run
    data: Vec<DataBreakpoint>,
}

/// how a connection's session came to it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    /// it launched the program, or has not yet: the default before either
    Launched,
    /// it took up a session that was already held — a debugged child, arriving
    /// at the line that forked or at its own startup
    ///
    /// such a session is held **for the client**: it is what `startDebugging`
    /// asked the client to come and see. so configuring it ends in telling the
    /// client where it is held, whatever `stopOnEntry` the parent's
    /// configuration carried, rather than in letting it go
    TakenUp,
    /// it attached to a program that was already running, through PEP 768
    ///
    /// such a program arrives **running**, with nothing held, and it is
    /// somebody else's: ending the session gives it back rather than ending it
    Adopted,
}

impl Adapter {
    fn new(
        output: Output,
        interrupt: Held,
        stopping: Arc<AtomicBool>,
        adopted: Arc<AtomicBool>,
        transport: Transport,
    ) -> Self {
        Self {
            output,
            interrupt,
            stopping,
            adopted,
            transport,
            client: ClientCan::default(),
            deferred: Vec::new(),
            session: None,
            configuration: None,
            configured: false,
            begun: false,
            ending: false,
            arrival: Arrival::Launched,
            exited: false,
            program_exit: None,
            handles: Handles::default(),
            threads: ThreadIds::default(),
            announced: Vec::new(),
            reasons: BTreeMap::new(),
            worlds: BTreeMap::new(),
            breakpoints: FileBreakpoints::default(),
            unarmed: BTreeSet::new(),
            exceptions: Exceptions::default(),
            catchpoints: (Vec::new(), false),
            watch: None,
            data: Vec::new(),
        }
    }

    /// answer requests, and wait for the program whenever nothing is held
    fn run(
        &mut self,
        launcher: &dyn Launcher,
        commands: &Receiver<Incoming>,
    ) -> Result<Ended, crate::wire::Error> {
        loop {
            if self.stopping.load(Ordering::Relaxed) {
                return Ok(Ended::WithTheClient);
            }

            self.let_go_of_what_stopped_while_ending()?;

            // whether the client has already said something. it is taken off
            // the channel into `deferred` rather than into hand, so that
            // whatever ends this turn early — a disconnect, the program going —
            // leaves it where `refuse_what_is_left` will find and answer it
            let pending = if self.deferred.is_empty() {
                match commands.try_recv() {
                    Ok(message) => {
                        self.deferred.push(message);
                        true
                    }
                    Err(TryRecvError::Empty) => false,
                    Err(TryRecvError::Disconnected) => return self.client_left(),
                }
            } else {
                true
            };

            // a running program is looked at on **every** turn, and a client
            // with something to say is answered on every turn too. the wait is
            // a whole slice when the client is quiet and takes no time at all
            // when it is not: a client that answered only at a stop would
            // leave an editor that asks `threads` before it sends a pause
            // unable to send the pause, and one that answered the client
            // before ever looking at the program would never report a stop, or
            // the program's end, to a client that asks one question after
            // another — which is how this was found, measured, with the program
            // long exited and the client told nothing
            if self.waiting() {
                let mut events = Events::new(
                    &self.output,
                    self.client.understands.contains(RECOMPOSITION_EVENT),
                );
                let waited = self
                    .session
                    .as_mut()
                    .expect("the adapter only waits once a program has been launched")
                    .dispatch(
                        // a wait is about the program rather than about a held
                        // thread, so it names no session and is answered by the
                        // only one this connection serves
                        Addressed::unnamed(Request::Wait {
                            deadline: Some(if pending { Duration::ZERO } else { WAIT_SLICE }),
                        }),
                        &mut events,
                    );
                let written = events.finish();
                let outcome = match (waited, written) {
                    (_, Err(error)) => Err(Aborted::Wire(error)),
                    (Ok(Response::Ran(running)), Ok(joined)) => self
                        .tell_the_client_to_start(&joined)
                        .and_then(|()| self.report(running)),
                    (Ok(other), Ok(_)) => unreachable!("a wait was answered with {other:?}"),
                    (Err(error), Ok(_)) => {
                        if self.stopping.load(Ordering::Relaxed) {
                            return Ok(Ended::WithTheClient);
                        }
                        // there is no request outstanding, so there is nothing
                        // to refuse. the program is gone and the client is told
                        // in the only channel that is left
                        self.exited = true;
                        self.say(&format!(
                            "bpd stopped waiting for the program: {}\n",
                            describe(error.as_ref())
                        ))
                        .and_then(|()| self.event("terminated", &serde_json::json!({})))
                    }
                };
                self.finish(outcome)?;
                if !pending {
                    continue;
                }
            }

            let message = if !self.deferred.is_empty() {
                self.deferred.remove(0)
            } else if self.session.is_some() && !self.exited {
                // a stop holds one thread and the rest of the program runs on,
                // so a second thread can stop while the client is saying
                // nothing — and it arrives on the connection rather than as
                // the answer to anything. the client is looked at in slices so
                // that the session is looked at between them: a `stopped` the
                // client learns of at its next request is a thread it thinks
                // is running for as long as it stays quiet
                match commands.recv_timeout(WAIT_SLICE) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => {
                        let looked = self.look_at_the_program();
                        self.finish(looked)?;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return self.client_left(),
                }
            } else {
                let Ok(message) = commands.recv() else {
                    return self.client_left();
                };
                message
            };

            // and while a thread is held, the program is looked at before
            // **every** message too, not only when the client goes quiet. the
            // slice above is a look at the client's silence, and a client that
            // is never silent for a whole slice — an editor filling in a
            // variables view, the next request sent as the last is answered —
            // never gave it one: the second thread's stop sat unread on the
            // connection for as long as the client kept talking. measured
            // before this, with `scopes` asked back to back: the stop was
            // announced one to two seconds after the thread reached it, and
            // then only because the client happened to pause for a slice
            //
            // a request that goes to the program reads the connection anyway,
            // and `ask` announces whatever it read on the way. what this covers
            // is every request that does not — one answered from what the
            // adapter already holds, or refused before it reaches the program —
            // so that how soon a stop is reported does not depend on which
            // requests a client happens to send. the wait has no time in it, so
            // what it adds to a request is a look at two descriptors
            //
            // only once the program has been let go, for the reason nothing is
            // announced before then, and only while something is held: with
            // nothing held the turn was `waiting`, and has just looked
            if self.holding() {
                let looked = self.look_at_the_program();
                self.finish(looked)?;
            }

            let handled = self.handle(launcher, &message, commands);
            // the only `disconnect` the reader hands the session is one that
            // lets the program go — see [`Self::release`] — and what is left is
            // waiting for it to end
            if message.command.as_deref() == Some("disconnect") {
                return self.released(handled);
            }
            match handled {
                Ok(()) => {}
                Err(Aborted::Refuse(reason)) => {
                    // the refusal goes out **first**, always. it carries the
                    // only account of why, and it is the string the client puts
                    // in front of a person
                    self.refuse(&message, &reason)?;

                    // and then, for the two requests a session's existence
                    // depends on, the session is over. refusing `variables`
                    // leaves a session that still exists; refusing `launch`
                    // leaves one that never began, and every other exit from
                    // this adapter sends `terminated` while that one did not —
                    // so a client with nothing to react to sat on a live
                    // connection to a program that was never started
                    //
                    // scoped to these two rather than to `Aborted::Refuse`,
                    // which every refused request in a live session goes
                    // through: terminating on those would end a session because
                    // one `evaluate` was malformed
                    if begins_a_session(&message) {
                        // `terminated`, and not `exited`. no process was ever
                        // started, so there is no exit code and `exited` would
                        // be inventing one
                        self.event("terminated", &serde_json::json!({}))
                            .map_err(|aborted| match aborted {
                                Aborted::Wire(error) => error,
                                Aborted::Refuse(reason) => {
                                    unreachable!("an event cannot be refused, and was: {reason}")
                                }
                            })?;
                        return Ok(Ended::NothingToDebug);
                    }
                }
                Err(Aborted::Wire(error)) => return Err(error),
            }
        }
    }

    /// a stop that arrived after a `terminate` was answered holds a thread that
    /// runs no python, and the program's handler may be what that thread is in.
    /// nothing else would let it go, and the grace would end the program with
    /// its cleanup undone
    fn let_go_of_what_stopped_while_ending(&mut self) -> Result<(), crate::wire::Error> {
        if !self.ending || !self.holding() {
            return Ok(());
        }
        let let_go = self.resume(Which::All);
        self.ending = let_go.is_ok();
        self.finish(let_go)
    }

    /// read whatever the program has said while the client was quiet
    ///
    /// a wait is where the engine reads a session's connection, and a stop
    /// that nobody asked about — a second thread reaching a breakpoint while
    /// a first is held — is on that connection until something reads it. so a
    /// wait with no time in it: everything already there is read and
    /// reported, and nothing is waited for, because the client's next message
    /// is what this loop is otherwise for
    fn look_at_the_program(&mut self) -> Answered {
        let mut events = Events::new(
            &self.output,
            self.client.understands.contains(RECOMPOSITION_EVENT),
        );
        let looked = self
            .session
            .as_mut()
            .expect("the program is only looked at once one has been launched")
            .dispatch(
                Addressed::unnamed(Request::Wait {
                    deadline: Some(Duration::ZERO),
                }),
                &mut events,
            );
        let written = events.finish();
        match (looked, written) {
            (_, Err(error)) => Err(Aborted::Wire(error)),
            (Ok(Response::Ran(running)), Ok(joined)) => self
                .tell_the_client_to_start(&joined)
                .and_then(|()| self.report(running)),
            (Ok(other), Ok(_)) => unreachable!("a wait was answered with {other:?}"),
            (Err(error), Ok(_)) => {
                // the same account the waiting loop gives: the program is
                // gone, no request is outstanding, and the client is told in
                // the only channel that is left. a disconnect in flight is
                // the loop's to notice at its next turn
                if self.stopping.load(Ordering::Relaxed) {
                    return Ok(());
                }
                self.exited = true;
                self.say(&format!(
                    "bpd stopped waiting for the program: {}\n",
                    describe(error.as_ref())
                ))
                .and_then(|()| self.event("terminated", &serde_json::json!({})))
            }
        }
    }

    /// whether the adapter should be waiting for the program rather than for
    /// the client
    ///
    /// only when there is a program, it has been let go, nothing is held and it
    /// has not ended. anything else and the next thing to happen is the
    /// client's move
    ///
    /// `begun` rather than `configured`, because the two came apart when a
    /// client was allowed to configure before it launches: a `configurationDone`
    /// with no program behind it must not put this adapter into a wait on a
    /// session that is not there
    fn waiting(&self) -> bool {
        self.session.is_some() && self.begun && !self.exited && self.announced.is_empty()
    }

    /// whether the program has been let go and the client has been told of a
    /// stop that is still held — the other half of [`Self::waiting`]
    fn holding(&self) -> bool {
        self.session.is_some() && self.begun && !self.exited && !self.announced.is_empty()
    }

    fn handle(
        &mut self,
        launcher: &dyn Launcher,
        message: &Incoming,
        commands: &Receiver<Incoming>,
    ) -> Answered {
        // the client answering a reverse request. the one that is waited for —
        // `runInTerminal` — was taken off this channel by the launch that sent
        // it, so anything reaching here is a `startDebugging`, and there is
        // nothing to do about that answer: the session it asked for arrives on
        // a connection of its own, or it does not and the child stays held,
        // which is a fact the client already has. what must not happen is this
        // being refused as an unknown request, which is what every other `type`
        // gets
        if message.kind == "response" {
            return Ok(());
        }
        if message.kind != "request" {
            return Err(Aborted::Refuse(format!(
                "a debug adapter is sent requests, and this was a `{}`",
                message.kind
            )));
        }

        match message.command.as_deref() {
            Some("initialize") => self.initialize(message),
            Some("launch") => self.launch(launcher, message, commands),
            Some("attach") => self.attach(launcher, message),
            Some("configurationDone") => self.configuration_done(message),
            Some("setBreakpoints") => self.set_breakpoints(message),
            Some("setExceptionBreakpoints") => self.set_exception_breakpoints(message),
            Some("threads") => self.threads(message),
            Some("stackTrace") => self.stack_trace(message),
            Some("scopes") => self.scopes(message),
            Some("variables") => self.variables(message),
            Some("setVariable") => self.set_variable(message),
            Some("evaluate") => self.evaluate(message),
            Some("continue") => self.continue_(message),
            Some("terminate") => self.terminate(message),
            Some("disconnect") => self.release(message),
            Some("next") => self.step(message, StepKind::Over),
            Some("stepIn") => self.step(message, StepKind::In),
            Some("stepInTargets") => self.step_in_targets(message),
            Some("dataBreakpointInfo") => self.data_breakpoint_info(message),
            Some("setDataBreakpoints") => self.set_data_breakpoints(message),
            Some("stepOut") => self.step(message, StepKind::Out),
            Some("gotoTargets") => self.goto_targets(message),
            Some("goto") => self.goto(message),
            Some("bpd/understands") => self.understands(message),
            // a rule per class beside the filters rather than through them: an
            // IDE's DAP layer owns `setExceptionBreakpoints`, sends it on every
            // change, and has no field for a class's library choice
            Some("bpd/setExceptionClasses") => self.set_exception_classes(message),
            // what a breakpoint's hit holds, beside the breakpoints: DAP's
            // `SourceBreakpoint` has no field for it, and an IDE's DAP layer
            // owns `setBreakpoints`
            Some("bpd/setSuspendPolicies") => self.set_suspend_policies(message),
            Some("bpd/setAttributeBreakpoints") => self.set_attribute_breakpoints(message),
            // DAP's breakpoints are places in source, and a catchpoint is a thing
            // the program does — its function and data breakpoints are both
            // something else again, so neither is bent to carry it
            Some("bpd/setCatchpoints") => self.set_catchpoints(message),
            Some("restartFrame") => self.restart_frame(message),
            Some("exceptionInfo") => self.exception_info(message),
            // DAP has no request for a debug script and never will, so this is
            // an extension — which DAP provides for, and which a client sends
            // with its own `customRequest`. the parity rule is what puts it
            // here: the capability is the core's, and a capability an agent has
            // and a person does not is the thing that rule exists to prevent
            Some("bpd/runScript") => self.run_script(message),
            // the declarative state query and the difference between two of its
            // answers. DAP has no request for either — its own way of reading
            // state is the tree walk, which is still here and answers
            // identically — so they are extensions, for the reason a script is
            Some("bpd/state") => self.state(message),
            Some("bpd/diff") => self.diff(message),
            // `variables` says what a scope holds and has nowhere to put how
            // long that stays true. an editor drawing what a branch will do
            // needs the second half, and there is no field on a DAP `Variable`
            // that could carry it
            Some("bpd/facts") => self.facts(message),
            // DAP's own `restart` throws the process away, which is the opposite
            // of this. an editor is where the file gets edited, so an editor is
            // where a replacement is worth offering — and the parity rule does
            // not let it be an agent's alone
            Some("bpd/record") => self.record(message),
            Some("bpd/trail") => self.trail(message),
            Some("bpd/retainers") => self.retainers(message),
            Some("bpd/replaceCode") => self.replace_code(message),
            // the trace ring of basedpython-ui, and the switch that streams it.
            // DAP has nothing about a ui framework's own record of itself, and
            // an editor is where a person asks why something on screen changed
            Some("bpd/recompositions") => self.recompositions(message),
            Some("bpd/watchRecompositions") => self.watch_recompositions(message),
            Some(command) => Err(Aborted::Refuse(format!(
                "bpd's DAP adapter does not implement `{command}`, and does not \
                 advertise a capability that would make a client send it"
            ))),
            None => Err(Aborted::Refuse(
                "a request arrived with no command".to_string(),
            )),
        }
    }

    // ---- the requests ---------------------------------------------------

    fn initialize(&mut self, message: &Incoming) -> Answered {
        // bpd reports 1-based lines and columns because that is what cpython
        // reports. a client that asked for 0-based would be shown every line
        // number one off, so it is refused rather than quietly ignored
        for (field, meaning) in [("linesStartAt1", "lines"), ("columnsStartAt1", "columns")] {
            if message.arguments[field] == serde_json::Value::Bool(false) {
                return Err(Aborted::Refuse(format!(
                    "this client asked for 0-based {meaning}. bpd reports the \
                     {meaning} cpython reports, which are 1-based, and \
                     renumbering them is not something a debugger may get \
                     wrong quietly"
                )));
            }
        }
        if let Some(format) = message.arguments["pathFormat"].as_str()
            && format != "path"
        {
            return Err(Aborted::Refuse(format!(
                "this client asked for sources as `{format}`. bpd identifies a \
                 file by what the filesystem says it is, and only understands \
                 `path`"
            )));
        }

        // the **client** capabilities this adapter reads. the first two decide
        // whether something can be offered at all, and each is checked at
        // `launch` rather than discovered later: a client that
        // cannot start a session this adapter asks for would leave a debugged
        // child held for ever, and one that cannot run a command line in a
        // terminal would leave a launch waiting for an agent nothing started
        self.client = ClientCan {
            start_debugging: message.arguments["supportsStartDebuggingRequest"]
                == serde_json::Value::Bool(true),
            run_in_terminal: message.arguments["supportsRunInTerminalRequest"]
                == serde_json::Value::Bool(true),
            invalidated: message.arguments["supportsInvalidatedEvent"]
                == serde_json::Value::Bool(true),
            // carried across rather than reset. `bpd/understands` is its own
            // request precisely so it does not have to be part of this one, and
            // nothing says a client must send them in one order
            understands: std::mem::take(&mut self.client.understands),
        };

        self.respond(message, Some(capabilities()))?;

        // **here**, and not after a `launch`. the spec's own words for this
        // event are "the debug adapter is ready to accept configuration
        // requests", and the request it is ready for is the one the client
        // sends next — a client that waits for it before sending anything, and
        // sends `launch` only after `configurationDone`, waits for ever if the
        // adapter holds it back until there is a program
        //
        // it used to be sent from `launch`, so that breakpoints were bound
        // against a real interpreter rather than against a guess about one.
        // that reason has not been abandoned, it has been met somewhere it does
        // not cost the handshake: a breakpoint sent now is held and bound
        // against the real interpreter the moment there is one, and until then
        // it is reported as unbound rather than guessed at
        self.event("initialized", &serde_json::json!({}))?;
        Ok(())
    }

    /// take up a session of a debuggee this adapter's process already holds
    ///
    /// what a connection that arrived because of a `startDebugging` reverse
    /// request sends. it is not PEP 768 attaching — nothing is injected into
    /// anything — and the two are told apart by the `bpdSession` the reverse
    /// request put in the configuration it handed the client
    fn attach(&mut self, launcher: &dyn Launcher, message: &Incoming) -> Answered {
        let process = &message.arguments[PROCESS_FIELD];
        let named = &message.arguments[SESSION_FIELD];
        let named = if named.is_null() {
            None
        } else {
            let handle = named.as_str().ok_or_else(|| {
                Aborted::Refuse(format!(
                    "`{SESSION_FIELD}` is {named}, and it is the session's handle as the \
                     `startDebugging` configuration gave it — a string, passed back as it was"
                ))
            })?;
            Some(
                SessionId::from_handle(handle)
                    .map_err(|error| Aborted::Refuse(error.to_string()))?,
            )
        };
        match (process.is_null(), named) {
            (false, Some(_)) => Err(Aborted::Refuse(format!(
                "this `attach` names both `{PROCESS_FIELD}` and `{SESSION_FIELD}`, and they are \
                 two different things: `{PROCESS_FIELD}` attaches to a python process that is \
                 already running, and `{SESSION_FIELD}` takes up a session this adapter already \
                 holds. name one"
            ))),
            (false, None) => {
                let pid = process
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .ok_or_else(|| {
                        Aborted::Refuse(format!(
                            "`{PROCESS_FIELD}` is {process}, and a process id is a whole number"
                        ))
                    })?;
                self.attach_to_process(launcher, message, pid)
            }
            (true, Some(named)) => self.take_up(launcher, message, named),
            (true, None) => Err(Aborted::Refuse(format!(
                "this `attach` names neither `{PROCESS_FIELD}` nor `{SESSION_FIELD}`. \
                 `{PROCESS_FIELD}` is the pid of a running python 3.14 or newer to attach to, \
                 through PEP 768; `{SESSION_FIELD}` takes up a session this adapter already \
                 holds, which is what the `startDebugging` reverse request asks a client to \
                 start"
            ))),
        }
    }

    /// attach to a running program through PEP 768
    ///
    /// it arrives running and nothing is held, so there is no entry stop to
    /// announce or let go: the session begins as the program already is. a
    /// `stopOnEntry` would be asking for a stop at whatever instruction the
    /// main thread happened to be on, and is refused rather than ignored, with
    /// every other field that says how a program is started
    fn attach_to_process(
        &mut self,
        launcher: &dyn Launcher,
        message: &Incoming,
        pid: u32,
    ) -> Answered {
        if self.session.is_some() {
            return Err("this connection already has a program".into());
        }
        // each of these says how to start the program, and this one started
        // long ago. taking one and doing nothing with it would be a setting a
        // user wrote and never got
        for (field, why) in STARTING_FIELDS {
            if message.arguments.get(field).is_some() {
                return Err(Aborted::Refuse(format!(
                    "this `attach` names `{PROCESS_FIELD}`, a program that is already \
                     running, and `{field}`, which {why}. a program bpd attaches to was \
                     started without it: remove `{field}`, or `launch` the program \
                     instead"
                )));
            }
        }
        let configuration: Configuration = serde_json::from_value(message.arguments.clone())
            .map_err(|error| {
                Aborted::Refuse(format!("the attach configuration is not usable: {error}"))
            })?;
        let session = launcher
            .attach_to_process(pid)
            .map_err(|error| failed(&error))?;
        // nothing to signal: the program is not bpd's child, and ending the
        // session gives it back. the interrupt is still how a pause reaches it
        let reaching = session.interrupt().map_err(|error| failed(&error))?;
        *self.interrupt.lock().expect(REACHING) = Some(reaching);
        self.session = Some(session);
        self.hear_the_configuration(&configuration);
        self.configuration = Some(configuration);
        self.arrival = Arrival::Adopted;
        self.adopted.store(true, Ordering::Relaxed);
        self.respond(message, None)?;
        self.take_up_the_program()
    }

    /// take up a session this adapter's debuggee already holds
    fn take_up(
        &mut self,
        launcher: &dyn Launcher,
        message: &Incoming,
        named: SessionId,
    ) -> Answered {
        if self.session.is_some() {
            return Err("this connection already has a program".into());
        }

        let Started::Stopped(session) = launcher.attach(named).map_err(|error| failed(&error))?
        else {
            unreachable!("a session that is already held cannot have exited before stopping")
        };
        let reaching = session.interrupt().map_err(|error| failed(&error))?;
        *self.interrupt.lock().expect(REACHING) = Some(reaching);
        self.session = Some(session);
        // the configuration is the one the reverse request handed the client,
        // which carries no program: this connection did not start anything
        let configuration: Configuration = serde_json::from_value(message.arguments.clone())
            .map_err(|error| {
                Aborted::Refuse(format!("the attach configuration is not usable: {error}"))
            })?;
        self.hear_the_configuration(&configuration);
        self.configuration = Some(configuration);
        self.arrival = Arrival::TakenUp;
        self.respond(message, None)?;
        self.take_up_the_program()
    }

    /// take what a `launch` or `attach` says about the client rather than the
    /// program: the events it reads, and whether it wants the ui stream
    ///
    /// before the session is taken up, because that is where what was held is
    /// armed — and the watch said here is armed there with the one a
    /// `bpd/watchRecompositions` held, before the program runs a line. what the
    /// client reads only ever grows here: a `bpd/understands` it sent earlier
    /// is not taken back by a launch that names less
    fn hear_the_configuration(&mut self, configuration: &Configuration) {
        self.client
            .understands
            .extend(configuration.understands.iter().cloned());
        // only ever on. the default is off, and a launch that did not mention
        // the stream is not a launch that asked for it off: it must not undo a
        // watch the client asked for with its own request
        if configuration.watch_recompositions {
            self.watch = Some(true);
        }
        // the launch's rules are the set until a `bpd/setExceptionClasses`
        // replaces it, and a launch that names none is not a launch that asked
        // for none: it leaves a set asked for earlier alone
        if let Some(classes) = &configuration.exception_classes {
            self.exceptions.classes.clone_from(classes);
            self.exceptions.held = true;
        }
        // the same rule as the rules: the set until a `bpd/setCatchpoints`
        // replaces it, and a launch naming none leaves one asked for earlier
        // alone. held, because there is no program to check a name against yet
        if let Some(catchpoints) = &configuration.catchpoints {
            self.catchpoints = (catchpoints.clone(), true);
        }
        self.breakpoints.default = if configuration.stop_the_world {
            Suspend::All
        } else {
            Suspend::Thread
        };
        // the same rule as the rules: the launch's policies are the set until a
        // `bpd/setSuspendPolicies` replaces it, and a launch naming none leaves
        // one asked for earlier alone. they are read when the breakpoints are
        // armed, which comes after this
        if let Some(policies) = &configuration.suspend_policies {
            self.breakpoints.policies = policies
                .iter()
                .map(|policy| ((policy.path.clone(), policy.line), policy.suspend))
                .collect();
        }
        // and again for the breakpoints that are on an attribute's uses
        if let Some(attributes) = &configuration.attribute_breakpoints {
            self.breakpoints.attributes.clone_from(attributes);
        }
    }

    fn launch(
        &mut self,
        launcher: &dyn Launcher,
        message: &Incoming,
        commands: &Receiver<Incoming>,
    ) -> Answered {
        if self.session.is_some() {
            return Err("this session already has a program running".into());
        }

        let configuration: Configuration = serde_json::from_value(message.arguments.clone())
            .map_err(|error| {
                Aborted::Refuse(format!("the launch configuration is not usable: {error}"))
            })?;
        if configuration.program.is_none() {
            return Err(Aborted::Refuse(
                "the launch configuration names no `program`, and a launch is \
                 the running of one. to debug a program that is already running, \
                 send `attach` naming its `processId`"
                    .to_string(),
            ));
        }

        if configuration.debug_children {
            self.can_debug_children()?;
        }

        // the adapter's own stdin is the protocol on stdio, and handing it to the
        // program would make the program a second reader of the client's
        // messages. and a terminal is the client's own, with its own stdin
        if configuration.inherit_stdin {
            if self.transport.stdin_is_the_protocol() {
                return Err(Aborted::Refuse(
                    "`inheritStdin` hands the program the stdin this adapter was started \
                     with, and over stdio that stdin is the protocol: the program would \
                     read the client's next message. it needs `bpd dap --listen` or \
                     `bpd dap --connect`, where the protocol is on a socket"
                        .to_string(),
                ));
            }
            if configuration.console.kind().is_some() {
                return Err(Aborted::Refuse(
                    "`inheritStdin` and a terminal `console` both say where the program's \
                     input comes from, and they disagree: a terminal is its own stdin. \
                     choose one"
                        .to_string(),
                ));
            }
        }

        if configuration.no_debug {
            return Err(Aborted::Refuse(
                "`noDebug` asks for the program to be run without a debugger. bpd has \
                 no such path — its agent is how a program is launched at all — so \
                 running it from here would debug it anyway. run it without bpd"
                    .to_string(),
            ));
        }

        self.hear_the_configuration(&configuration);

        let started = match configuration.console.kind() {
            Some(kind) => self.start_in_a_terminal(launcher, &configuration, kind, commands)?,
            None => {
                let program = Arc::new(Console {
                    output: Arc::clone(&self.output),
                });
                launcher
                    .launch(&configuration, program)
                    .map_err(|error| failed(&error))?
            }
        };

        match started {
            Started::Stopped(session) => {
                let reaching = session.interrupt().map_err(|error| failed(&error))?;
                *self.interrupt.lock().expect(REACHING) = Some(reaching);
                self.session = Some(session);
                self.configuration = Some(configuration);
                self.respond(message, None)?;
                self.take_up_the_program()
            }
            Started::ExitedBeforeStopping { status } => {
                // the program has already said what went wrong, on its own
                // stderr, in the interpreter's own words. adding a line of
                // bpd's would be a line that is not there without the debugger
                self.respond(message, None)?;
                self.exited = true;
                self.program_exit = Some(status);
                self.event(
                    "exited",
                    &serde_json::json!({ "exitCode": exit_code(status) }),
                )?;
                self.event("terminated", &serde_json::json!({}))?;
                Ok(())
            }
        }
    }

    /// have the client start the program in a terminal it owns
    ///
    /// the `runInTerminal` reverse request, and the only honest way for a
    /// debuggee under this adapter to have a terminal: an adapter cannot make
    /// one, and a pseudo-terminal in front of a debug console would be
    /// `isatty()` answering `True` about a thing that is not a terminal — see
    /// [launching a debuggee](../../../docs/development/launching.md#runinterminal-the-client-owns-the-terminal-and-starts-the-program)
    ///
    /// what is handed over is exactly what bpd would have spawned, and the
    /// agent connects **back** as it always does. so the difference is the last
    /// step of a launch rather than a second kind of launch — and everything
    /// that follows from bpd not being the parent is already the rule for a
    /// session that arrived on its listener
    ///
    /// the answer is **waited for**. a client that could not run the command
    /// line says so, and a launch that went on to wait for the agent anyway
    /// would report a timeout thirty seconds later with the cause already in
    /// hand
    fn start_in_a_terminal(
        &mut self,
        launcher: &dyn Launcher,
        configuration: &Configuration,
        kind: &'static str,
        commands: &Receiver<Incoming>,
    ) -> Result<Started, Aborted> {
        if !self.client.run_in_terminal {
            return Err(Aborted::Refuse(
                "`console` asks for the program to run in a terminal, and that is \
                 the `runInTerminal` reverse request — which this client did not \
                 say it supports in `initialize`. an adapter cannot make a \
                 terminal: the client owns the one the program would run on, so \
                 a client that cannot be asked would leave this launch waiting \
                 for an agent nothing was going to start. take `console` out and \
                 the program runs on the debug console, which is what bpd does \
                 without it — its output arrives as `output` events, its stdin \
                 is `/dev/null`, and `isatty()` is `False`"
                    .to_string(),
            ));
        }

        let output = Arc::clone(&self.output);
        let title = format!(
            "bpd: {}",
            configuration
                .program
                .as_ref()
                .expect("a launch that names no program is refused before it starts")
                .display()
        );
        // set aside rather than dropped or answered out of turn: a client is
        // entitled to send whatever it likes while it is being asked something
        let mut deferred = Vec::new();
        // a connection that failed is not a refusal, and the closure below can
        // only report one. so it is kept and raised out here, where the
        // difference between "the client said no" and "there is no client" is
        // still expressible
        let mut wire = None;

        let started = launcher.launch_in_terminal(configuration, &mut |invocation| {
            let environment: serde_json::Map<String, serde_json::Value> = invocation
                .env
                .iter()
                .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
                .collect();
            let asked = output
                .lock()
                .expect(WRITING)
                .request(
                    "runInTerminal",
                    &serde_json::json!({
                        "kind": kind,
                        "title": title,
                        "cwd": invocation.directory,
                        "args": invocation.arguments,
                        "env": environment,
                    }),
                )
                .map_err(|error| {
                    let said = describe(&error);
                    wire = Some(error);
                    Failed::from(said)
                })?;

            let deadline = Instant::now() + TERMINAL_PATIENCE;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                // the two ways there is no answer are not the same thing, and a
                // client reading the wrong one goes looking for the wrong
                // problem: one is a client that is still there
                let arrived = commands.recv_timeout(left).map_err(|why| {
                    Failed::from(match why {
                        RecvTimeoutError::Timeout => format!(
                            "the client was asked to run the program in a terminal \
                             and did not answer within {}s, so bpd cannot tell \
                             whether it was ever started",
                            TERMINAL_PATIENCE.as_secs()
                        ),
                        RecvTimeoutError::Disconnected => {
                            "the client hung up while it was being asked to run the \
                             program in a terminal, so bpd cannot tell whether it \
                             was ever started"
                                .to_string()
                        }
                    })
                })?;
                if arrived.request_seq != Some(asked) {
                    deferred.push(arrived);
                    continue;
                }
                if arrived.success == Some(true) {
                    return Ok(());
                }
                // the client's own words for why, because they are the only
                // account of what happened in a terminal bpd cannot see
                return Err(Failed::from(format!(
                    "the client did not run the program in a terminal: {}",
                    arrived
                        .message
                        .as_deref()
                        .unwrap_or("it answered the `runInTerminal` request without saying why")
                )));
            }
        });

        self.deferred.append(&mut deferred);
        if let Some(error) = wire {
            return Err(Aborted::Wire(error));
        }
        started.map_err(|error| failed(&error))
    }

    /// a session has just arrived, so everything held for one is applied to it
    ///
    /// the second half of the configuration phase, and the moment the two
    /// orders a client may use come back together. `initialized` has already
    /// gone out — from `initialize`, where the protocol puts it — so what is
    /// left is the configuration that was answered without an interpreter, and
    /// the `configurationDone` that may already have arrived
    ///
    /// the arming happens **before** [`Self::begin`] and not inside it, because
    /// the two are different questions and only one of them is the client's:
    /// arming is owed the moment there is a program, and letting the program go
    /// is owed when the client has finished configuring
    fn take_up_the_program(&mut self) -> Answered {
        let outcome = self.arm_what_was_held().and_then(|()| {
            if self.configured {
                self.begin()
            } else {
                Ok(())
            }
        });
        // the `launch` or `attach` has **already been answered**, so a refusal
        // from here has no request to be the answer to. it becomes an `output`
        // event, which is the rule the waiting loop already follows — refusing
        // the launch a second time would put two responses for one request on
        // the wire, and end a session that really did start
        self.finish(outcome).map_err(Aborted::Wire)
    }

    /// bind, for real, everything answered while there was no program
    ///
    /// what was said before was true when it was said and is not any more, and
    /// DAP has the event for exactly that: `breakpoint` with reason `changed`,
    /// which is already how this adapter reports a breakpoint that bound
    /// because a module was imported. this is the same fact one step earlier —
    /// the file was not loaded because there was no interpreter to load it —
    /// so it is reported through the same path rather than a second one
    ///
    /// nothing is asked when nothing was held: a client that launched first and
    /// configured afterwards has an empty set here, and a round trip to say so
    /// would be a round trip for nothing
    fn arm_what_was_held(&mut self) -> Answered {
        if std::mem::take(&mut self.exceptions.held) {
            self.arm_exception_filters()?;
        }
        if std::mem::take(&mut self.catchpoints.1) {
            self.arm_held_catchpoints()?;
        }
        // off is the agent's own default, so a watch asked off has nothing to
        // arm and a round trip to say so would be a round trip for nothing
        if self.watch.take() == Some(true) {
            self.arm_the_recomposition_watch()?;
        }

        if self.unarmed.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.unarmed);
        let whole = self.breakpoints.all();
        let resolved = match self.ask(Request::SetBreakpoints { breakpoints: whole })? {
            Response::BreakpointsResolved { resolved } => resolved,
            other => unreachable!("a breakpoint set was answered with {other:?}"),
        };
        let corrected: Vec<Resolved> = resolved
            .into_iter()
            .filter(|entry| held.contains(&entry.id))
            .collect();
        self.rebound(&corrected)
    }

    /// arm the exception filters and rules a client asked for before there
    /// was a program
    ///
    /// no event follows it. DAP has no `breakpoint` event for an exception
    /// filter — the `breakpoint` event carries a `Breakpoint`, which is a
    /// source location — so there is nowhere to put a correction, and a client
    /// that wants to know what is armed asks again. what this does guarantee is
    /// that the filters really are armed on the program, which is the half a
    /// client cannot check for itself, and that a rule that will not decide as
    /// asked is said on the console rather than left `pending` for ever
    fn arm_exception_filters(&mut self) -> Answered {
        let armed = self.arm_exceptions()?;
        // read back off the agent, the way the request itself reads it back. a
        // client that asked for a filter the debuggee did not take is told
        // here, because its `setExceptionBreakpoints` has long been answered
        // and this is the only channel left
        for (asked, took, name) in [
            (self.exceptions.raised, armed.raised, "raised"),
            (self.exceptions.uncaught, armed.uncaught, "uncaught"),
        ] {
            if asked && !took {
                self.say(&format!(
                    "the `{name}` exception filter was set before the program \
                     started and the debuggee did not take it\n"
                ))?;
            }
        }
        // a rule that is only `pending` decides when its class is raised, and
        // is left as it was answered. one that never will is said, because the
        // answer it was given said it would be armed and nothing else
        let just_my_code = self.configuration().just_my_code;
        let names = self
            .exceptions
            .classes
            .iter()
            .map(|rule| (&rule.name, "exception class rule"))
            .chain(
                self.exceptions
                    .options
                    .iter()
                    .map(|option| (&option.name, "exception option")),
            );
        let verdicts = self
            .exceptions
            .class_verdicts(&armed.classes)
            .into_iter()
            .chain(
                self.exceptions
                    .option_verdicts(&armed.classes, just_my_code),
            );
        let failed: Vec<String> = names
            .zip(verdicts)
            .filter(|(_, verdict)| verdict["reason"] == "failed")
            .map(|((name, kind), verdict)| {
                format!(
                    "the {kind} for `{name}` was set before the program started and will \
                     not decide as asked: {}\n",
                    verdict["message"]
                        .as_str()
                        .expect("a failed verdict says why")
                )
            })
            .collect();
        for said in failed {
            self.say(&said)?;
        }
        Ok(())
    }

    /// turn on the recomposition stream a client asked for before there was a
    /// program
    ///
    /// before the program runs a line, which is the whole of why it was asked
    /// for early. no event follows, for the reason none follows the exception
    /// filters: the request was answered `pending` and DAP has nowhere to put a
    /// correction. what the client is shown is the console line a watch going
    /// on always prints — or, when the agent did not take it, a line saying so,
    /// because this is the only channel left
    fn arm_the_recomposition_watch(&mut self) -> Answered {
        match self.ask(Request::WatchRecompositions { on: true })? {
            Response::WatchingRecompositions { on: true } => self.say(WATCHING),
            Response::WatchingRecompositions { on: false } => self.say(
                "the recomposition watch was asked for before the program started \
                 and the debuggee did not take it\n",
            ),
            other => unreachable!("the recomposition watch was answered with {other:?}"),
        }
    }

    fn configuration_done(&mut self, message: &Incoming) -> Answered {
        self.configured = true;
        self.respond(message, None)?;

        // a client is entitled to finish configuring before it asks for a
        // program — the intellij platform does exactly that — and there is
        // nothing to let go of yet. what this request says is recorded above,
        // and `launch` or `attach` acts on it when it arrives
        if self.session.is_none() {
            return Ok(());
        }
        // answered above, so a refusal from here goes the same way one from a
        // `launch` does: onto the console, because there is no longer a request
        // for it to be the answer to
        let begun = self.begin();
        self.finish(begun).map_err(Aborted::Wire)
    }

    /// let the program go, now that there is one and the client has finished
    ///
    /// reached from whichever of `configurationDone` and `launch`/`attach` came
    /// second, and it runs once: the two orders a DAP client may use end in the
    /// same place rather than in two arrangements of the same steps
    fn begin(&mut self) -> Answered {
        // before the program runs a line, so the first raise and the first step
        // are already decided by it. on unless the configuration says off, which
        // is debugpy's default and what a person stepping through their own
        // program expects; the agent's own default is off, so off is not sent
        //
        // a filter that took is not said. it is what the client asked for — the
        // default, or a box ticked on its settings page — and the console it
        // would be said on is the program's: no DAP category is kept out of it
        // by every client (the intellij platform prints even `telemetry` there),
        // so a line on every session is a line above every program's output.
        // debugpy says nothing either. what is said is the filter not taking,
        // which is the client's setting not being true
        if self.configuration().just_my_code {
            match self.ask(Request::JustMyCode { on: true })? {
                Response::JustMyCode(set) if set.on => {}
                // read back off the agent rather than assumed. a client told it
                // took would be shown stops in code it was told were skipped
                Response::JustMyCode(_) => {
                    return Err(Aborted::Refuse(
                        "the debuggee did not take `justMyCode`, and a library's code \
                         would be stopped and stepped in"
                            .to_string(),
                    ));
                }
                other => unreachable!("just-my-code was answered with {other:?}"),
            }
        }

        // before the program runs a line, because the handler that acts on it
        // runs inside `os.fork()` and a program can fork in its first statement.
        // only when it was asked for: the agent's default is off, and a request
        // saying so on every session would be a round trip for nothing
        if self.configuration().debug_children {
            match self.ask(Request::DebugChildren { on: true })? {
                Response::DebuggingChildren { on: true } => {}
                // read back off the agent rather than assumed. a client told
                // this took would wait for child sessions that never arrive
                Response::DebuggingChildren { on: false } => {
                    return Err(Aborted::Refuse(
                        "the debuggee did not take `debugChildren`, and a forked \
                         child of it will not be debugged"
                            .to_string(),
                    ));
                }
                other => unreachable!("debugging children was answered with {other:?}"),
            }
        }

        // from here the client hears about stops. everything above it is
        // arrangement — arming what was configured, and turning on child
        // debugging before anything can fork — and the entry stop announced in
        // the middle of that would be a stop reported to a client that has
        // asked for its program to run straight past it
        self.begun = true;

        // a child taken up is announced where it is held. resuming it here was
        // a race the adapter used to win: the child's stop was usually not
        // recorded yet when the resume went out, so the resume let nothing go
        // and the stop was announced after it — and a request asked of the child
        // first, `debugChildren` from the parent's own configuration among them,
        // was enough time for the stop to arrive and be let go unannounced
        match self.arrival {
            // a child taken up is held where it forked. a program bpd attached
            // to is running and begun as it is, which is not the same as
            // nothing held: it ran while the client configured it, so a
            // breakpoint set then can already have been hit, and that stop can
            // have been read on the way to the answer that set it, when nothing
            // is announced. the waits from here report only what is new, so it
            // is announced now or never
            Arrival::Adopted | Arrival::TakenUp => self.announce()?,
            Arrival::Launched if self.configuration().stop_on_entry => self.announce()?,
            Arrival::Launched => self.resume(Which::All)?,
        }
        Ok(())
    }

    fn set_breakpoints(&mut self, message: &Incoming) -> Answered {
        let arguments = &message.arguments;
        let file = arguments["source"]["path"].as_str().ok_or(
            "a breakpoint's source has no `path`, and bpd binds a breakpoint by \
             identifying a file on disk",
        )?;
        let file = PathBuf::from(file);

        let mut wanted = Vec::new();
        let empty = Vec::new();
        let requested = arguments["breakpoints"].as_array().unwrap_or(&empty);
        for requested in requested {
            if !requested["hitCondition"].is_null() {
                return Err(Aborted::Refuse(HIT_CONDITION.to_string()));
            }
            let line = requested["line"]
                .as_u64()
                .and_then(|line| u32::try_from(line).ok())
                .ok_or("a breakpoint arrived with no line")?;
            // `after` names a file and a line rather than an id, because the
            // adapter's ids are re-minted on every `setBreakpoints` and one a
            // client read off an earlier response is already stale
            let after = match &requested["after"] {
                serde_json::Value::Null => None,
                after => {
                    let path = after["path"].as_str().ok_or(
                        "a breakpoint's `after` needs `path`, the file of the \
                         breakpoint it waits for. it is a file and a line rather \
                         than an id because this adapter re-mints breakpoint ids \
                         on every `setBreakpoints`",
                    )?;
                    let line = after["line"]
                        .as_u64()
                        .and_then(|line| u32::try_from(line).ok())
                        .ok_or("a breakpoint's `after` needs `line`, a number")?;
                    Some((PathBuf::from(path), line))
                }
            };
            wanted.push(Wanted {
                line,
                condition: requested["condition"].as_str().map(ToString::to_string),
                log: requested["logMessage"].as_str().map(ToString::to_string),
                after,
                access: crate::capabilities::mode(&requested["mode"])?,
                column: match &requested["column"] {
                    serde_json::Value::Null => None,
                    column => Some(
                        column
                            .as_u64()
                            .and_then(|column| u32::try_from(column).ok())
                            .ok_or("a breakpoint's `column` is a number")?,
                    ),
                },
            });
        }

        let mine = self.breakpoints.replace(&file, &wanted);

        // no program on this connection yet, which in the standard handshake is
        // the ordinary case rather than an error: the client is answering
        // `initialized`, and `launch` comes after. the set is held and every
        // one of these is answered as what it is — unbound, `pending`, with the
        // reason — and bound for real by `arm_what_was_held` the moment there
        // is an interpreter
        if self.session.is_none() {
            // recomputed from the whole set rather than added to, because this
            // `replace` may have dropped breakpoints an earlier one minted, and
            // an id nothing holds any more is an id no correction can name
            self.unarmed = self
                .breakpoints
                .all()
                .iter()
                .map(|breakpoint| breakpoint.id)
                .collect();
            let answers: Vec<serde_json::Value> = mine
                .iter()
                .map(|breakpoint| {
                    rendered_breakpoint(&Resolved::without_a_program(breakpoint), breakpoint)
                })
                .collect();
            self.respond(message, Some(serde_json::json!({ "breakpoints": answers })))?;
            return Ok(());
        }

        let whole = self.breakpoints.all();
        let resolved = match self.ask(Request::SetBreakpoints { breakpoints: whole })? {
            Response::BreakpointsResolved { resolved } => resolved,
            other => unreachable!("a breakpoint set was answered with {other:?}"),
        };

        let answers: Vec<serde_json::Value> = mine
            .iter()
            .map(|breakpoint| {
                let found = resolved.iter().find(|entry| entry.id == breakpoint.id);
                match found {
                    Some(found) => self.told(found, breakpoint),
                    // the answer names every breakpoint of the set, so one that
                    // is missing is the agent contradicting itself rather than
                    // a breakpoint that is merely unbound
                    None => unreachable!(
                        "breakpoint {} was set and the agent said nothing about it",
                        breakpoint.id
                    ),
                }
            })
            .collect();

        self.respond(message, Some(serde_json::json!({ "breakpoints": answers })))?;
        Ok(())
    }

    fn set_exception_breakpoints(&mut self, message: &Incoming) -> Answered {
        let empty = Vec::new();
        let filters = message.arguments["filters"].as_array().unwrap_or(&empty);
        let named: Vec<&str> = filters
            .iter()
            .filter_map(|filter| filter.as_str())
            .collect();

        for filter in &named {
            if !matches!(*filter, "raised" | "uncaught") {
                return Err(Aborted::Refuse(format!(
                    "`{filter}` is not one of the exception filters bpd offers, \
                     which are `raised` and `uncaught`"
                )));
            }
        }

        let options = Self::exception_options(&message.arguments["exceptionOptions"])?;
        // only this request's half. the rules `bpd/setExceptionClasses` set are
        // not this request's to replace, and a client that never sends that one
        // has none
        self.exceptions.raised = named.contains(&"raised");
        self.exceptions.uncaught = named.contains(&"uncaught");
        self.exceptions.options = options;

        // the same configuration phase `setBreakpoints` arrives in, and held
        // the same way. `verified: false` for every filter, because it is: with
        // no interpreter there is nothing watching for an exception, and the
        // rule that what is armed is what the agent says is armed does not stop
        // applying because there is no agent to ask
        if self.session.is_none() {
            self.exceptions.held = true;
            let mut waiting: Vec<serde_json::Value> = named
                .iter()
                .map(|_| serde_json::json!({ "verified": false }))
                .collect();
            waiting.extend(
                self.exceptions
                    .options
                    .iter()
                    .map(|_| exceptions::waiting()),
            );
            self.respond(message, Some(serde_json::json!({ "breakpoints": waiting })))?;
            return Ok(());
        }

        let armed = self.arm_exceptions()?;

        // read back off the agent rather than echoed from the request: what is
        // armed is what the agent says is armed
        let mut verified: Vec<serde_json::Value> = named
            .iter()
            .map(|filter| {
                let on = match *filter {
                    "raised" => armed.raised,
                    _ => armed.uncaught,
                };
                serde_json::json!({ "verified": on })
            })
            .collect();
        // one answer per filter and then one per exception option, which is the
        // order DAP's response is read in. an option is answered as the rule it
        // became, which took the session's library choice
        verified.extend(
            self.exceptions
                .option_verdicts(&armed.classes, self.configuration().just_my_code),
        );

        self.respond(
            message,
            Some(serde_json::json!({ "breakpoints": verified })),
        )?;
        Ok(())
    }

    /// the rules DAP's `exceptionOptions` asks for, one per class named
    ///
    /// the class is the **last** segment of an option's path — a client writes
    /// a category above it, `Python Exceptions` in vs code — and each name in
    /// that segment is a class. the break mode is the rule: `always` stops where
    /// one is raised, `unhandled` where one leaves the program, and `never`
    /// stops for it under neither filter. `userUnhandled` — "not handled by the
    /// program's own code" — is refused by name: bpd answers where an exception
    /// leaves the program, not where it leaves the program's code
    ///
    /// DAP has nowhere in an option for `PyCharm`'s "ignore library files", so a
    /// rule from here ignores them exactly when `justMyCode` is on. MCP carries
    /// it per class
    fn exception_options(
        options: &serde_json::Value,
    ) -> Result<Vec<exceptions::ExceptionOption>, Aborted> {
        let Some(options) = options.as_array() else {
            return Ok(Vec::new());
        };
        let mut classes = Vec::new();
        for option in options {
            let (raised, uncaught) = match option["breakMode"].as_str() {
                Some("always") => (true, false),
                Some("unhandled") => (false, true),
                Some("never") => (false, false),
                Some("userUnhandled") => {
                    return Err(Aborted::Refuse(
                        "`userUnhandled` asks for a stop where an exception leaves the \
                         program's own code, and bpd stops where one leaves the program \
                         — `unhandled`. it will not offer the one as the other"
                            .to_string(),
                    ));
                }
                other => {
                    return Err(Aborted::Refuse(format!(
                        "an exception option's `breakMode` is `never`, `always`, \
                         `unhandled` or `userUnhandled`, and this one is {other:?}"
                    )));
                }
            };
            let Some(last) = option["path"].as_array().and_then(|path| path.last()) else {
                return Err(Aborted::Refuse(
                    "an exception option with no `path` names no class, and bpd has no \
                     rule for every exception but the two filters"
                        .to_string(),
                ));
            };
            if last["negate"].as_bool() == Some(true) {
                return Err(Aborted::Refuse(
                    "a negated exception path — every class but these — is not a rule \
                     bpd has. name the classes the rule is for"
                        .to_string(),
                ));
            }
            for name in last["names"].as_array().map_or(&[][..], Vec::as_slice) {
                let Some(name) = name.as_str() else {
                    return Err(Aborted::Refuse(format!(
                        "an exception path names classes as strings, and one was {name}"
                    )));
                };
                classes.push(exceptions::ExceptionOption {
                    name: name.to_string(),
                    raised,
                    uncaught,
                });
            }
        }
        Ok(classes)
    }

    /// replace the rules `exceptionClasses` set, and nothing else
    ///
    /// the half of the exception setting no IDE's DAP layer sends, which is the
    /// whole of why it is a request of its own: see [`crate::exceptions`]. each
    /// rule is answered in the order it was asked, as a DAP `Breakpoint` with
    /// its `name` beside it
    fn set_exception_classes(&mut self, message: &Incoming) -> Answered {
        let classes: Vec<bpd_core::ExceptionClass> =
            serde_json::from_value(message.arguments["classes"].clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "`bpd/setExceptionClasses` takes `classes`, a list of rules each with \
                     `name`, `raised`, `uncaught` and `libraries`: {error}"
                ))
            })?;
        self.exceptions.classes.clone_from(&classes);

        let answers: Vec<serde_json::Value> = if self.session.is_none() {
            self.exceptions.held = true;
            classes.iter().map(|_| exceptions::waiting()).collect()
        } else {
            let armed = self.arm_exceptions()?;
            self.exceptions.class_verdicts(&armed.classes)
        };
        let answers: Vec<serde_json::Value> = classes
            .iter()
            .zip(answers)
            .map(|(asked, mut answer)| {
                answer["name"] = asked.name.clone().into();
                answer
            })
            .collect();
        self.respond(message, Some(serde_json::json!({ "classes": answers })))
    }

    /// replace the whole catchpoint set, and answer how each one was armed
    ///
    /// before there is a program each is answered `pending`, because nothing
    /// can check a name against an interpreter that does not exist — and held,
    /// to be sent when there is one
    fn set_catchpoints(&mut self, message: &Incoming) -> Answered {
        let catchpoints: Vec<bpd_core::Catchpoint> =
            serde_json::from_value(message.arguments["catchpoints"].clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "`bpd/setCatchpoints` takes `catchpoints`, a list each with `id` and \
                     `event` — an audit event's name, or `family.*` — and optionally \
                     `custom`, `condition`, `hits`, `log` and `suspend`: {error}"
                ))
            })?;
        let resolved = if self.session.is_none() {
            self.catchpoints = (catchpoints.clone(), true);
            catchpoints
                .iter()
                .map(bpd_core::CatchResolved::without_a_program)
                .collect()
        } else {
            self.catchpoints = (catchpoints.clone(), false);
            self.ask_for_catchpoints(catchpoints)?
        };
        let answers: Vec<serde_json::Value> = resolved.iter().map(rendered_catchpoint).collect();
        self.respond(message, Some(serde_json::json!({ "catchpoints": answers })))
    }

    /// send the catchpoint set to the session, and read back how it took it
    fn ask_for_catchpoints(
        &mut self,
        catchpoints: Vec<bpd_core::Catchpoint>,
    ) -> Result<Vec<bpd_core::CatchResolved>, Aborted> {
        match self.ask(Request::SetCatchpoints { catchpoints })? {
            Response::CatchpointsSet { resolved } => Ok(resolved),
            other => unreachable!("a catchpoint set was answered with {other:?}"),
        }
    }

    /// arm the catchpoints a client set before there was a program
    ///
    /// DAP has no event for a correction to anything that is not a source
    /// breakpoint, so one that the program refused is said on the console —
    /// the `pending` it was answered with is no longer true, and this is the
    /// only channel left that reaches the person
    fn arm_held_catchpoints(&mut self) -> Answered {
        let resolved = self.ask_for_catchpoints(self.catchpoints.0.clone())?;
        for catchpoint in resolved {
            if let bpd_core::Arming::Refused { reason } = &catchpoint.arming {
                self.say(&format!(
                    "catchpoint {} was set before the program started and is not armed: \
                     {reason}\n",
                    catchpoint.id
                ))?;
            }
        }
        Ok(())
    }

    /// whether a stop the catchpoints `ids` made holds the whole program
    fn catch_holds_everything(&self, ids: &[u32]) -> bool {
        self.catchpoints
            .0
            .iter()
            .any(|catchpoint| ids.contains(&catchpoint.id) && catchpoint.suspend == Suspend::All)
    }

    /// replace every location's suspend policy
    ///
    /// the whole set rather than a delta, as every other set here is. each
    /// policy is answered in the order asked with the breakpoint it applies to
    /// now — or `waiting`, when there is none at that location yet. the
    /// breakpoints are sent to the agent again with what they now hold, which
    /// changes nothing else about them: a breakpoint keeps its hit count
    fn set_suspend_policies(&mut self, message: &Incoming) -> Answered {
        let policies: Vec<crate::SuspendPolicy> =
            serde_json::from_value(message.arguments["policies"].clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "`bpd/setSuspendPolicies` takes `policies`, a list each with `path`, \
                     `line` and `suspend` — `all`, `thread` or `none`: {error}"
                ))
            })?;
        self.breakpoints.policies = policies
            .iter()
            .map(|policy| ((policy.path.clone(), policy.line), policy.suspend))
            .collect();

        // the set the agent holds is the same set, holding something else. its
        // bindings are the ones already reported — what a set resolves to
        // changes with the set and with what is loaded, and a load reports
        // itself — so the answer is not reported again
        if self.session.is_some() && !self.breakpoints.by_file.is_empty() {
            let whole = self.breakpoints.all();
            match self.ask(Request::SetBreakpoints { breakpoints: whole })? {
                Response::BreakpointsResolved { .. } => {}
                other => unreachable!("a breakpoint set was answered with {other:?}"),
            }
        }

        let answers: Vec<serde_json::Value> = policies
            .iter()
            .map(|policy| {
                let mut answer = serde_json::json!({
                    "path": policy.path,
                    "line": policy.line,
                    "suspend": policy.suspend,
                });
                match self.breakpoints.at(&policy.path, policy.line) {
                    Some(id) => answer["breakpoint"] = id.into(),
                    None => answer["waiting"] = true.into(),
                }
                answer
            })
            .collect();
        self.respond(message, Some(serde_json::json!({ "policies": answers })))
    }

    /// replace which breakpoints are on an attribute's uses, by location
    ///
    /// the whole set, answered in the order asked as the policies are. unlike a
    /// policy it changes what a breakpoint **is**, and so what it bound to: each
    /// one that changed is reported again, after the answer
    fn set_attribute_breakpoints(&mut self, message: &Incoming) -> Answered {
        let attributes: Vec<crate::AttributeBreakpoint> =
            serde_json::from_value(message.arguments["breakpoints"].clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "`bpd/setAttributeBreakpoints` takes `breakpoints`, a list each with \
                     `path`, `line`, `access` — `read`, `write` or `read_write` — and the \
                     `column` its `setBreakpoints` names, if it names one: {error}"
                ))
            })?;
        let before = self.breakpoints.all();
        self.breakpoints.attributes.clone_from(&attributes);
        let whole = self.breakpoints.all();
        let changed: Vec<u32> = before
            .iter()
            .zip(&whole)
            .filter(|(before, now)| before.access != now.access)
            .map(|(_, now)| now.id)
            .collect();

        let mut rebound = Vec::new();
        if self.session.is_some() && !changed.is_empty() {
            match self.ask(Request::SetBreakpoints { breakpoints: whole })? {
                Response::BreakpointsResolved { resolved } => rebound.extend(
                    resolved
                        .into_iter()
                        .filter(|entry| changed.contains(&entry.id)),
                ),
                other => unreachable!("a breakpoint set was answered with {other:?}"),
            }
        }

        let answers: Vec<serde_json::Value> = attributes
            .iter()
            .map(|attribute| {
                let mut answer = serde_json::to_value(attribute)
                    .expect("a location and an access are json and serialise");
                match self.breakpoints.on_the_uses(attribute) {
                    Some(id) => answer["breakpoint"] = id.into(),
                    None => answer["waiting"] = true.into(),
                }
                answer
            })
            .collect();
        self.respond(message, Some(serde_json::json!({ "breakpoints": answers })))?;
        self.rebound(&rebound)
    }

    /// send the agent both halves of the exception setting, as one table
    fn arm_exceptions(&mut self) -> Result<bpd_core::ExceptionBreakpoints, Aborted> {
        let classes = self.exceptions.merged(self.configuration().just_my_code);
        match self.ask(Request::SetExceptionBreakpoints {
            raised: self.exceptions.raised,
            uncaught: self.exceptions.uncaught,
            classes,
        })? {
            Response::ExceptionBreakpoints(armed) => Ok(armed),
            other => unreachable!("exception breakpoints were answered with {other:?}"),
        }
    }

    /// every thread of the program, or none when the program is over
    ///
    /// a client asks this unprompted — intellij does right after
    /// `configurationDone`, before it has heard anything of the program — so
    /// the question of a short program crosses its end on the wire. a program
    /// that is over has no threads, and DAP can say exactly that. refusing it
    /// instead put an error in front of a person whose program had run to its
    /// end and done nothing wrong
    ///
    /// how it ended is not lost by it: `exited` and `terminated` say that, and
    /// they come from the wait whatever this answers
    fn threads(&mut self, message: &Incoming) -> Answered {
        // before the session is asked, because a program that ended before it
        // could be stopped never had one
        if self.exited {
            return self.respond(message, Some(serde_json::json!({ "threads": [] })));
        }
        let settle = self.configuration().settle();
        let census = match self.dispatched(Request::Threads { settle })? {
            Ok(Response::Threads(census)) => census,
            Ok(other) => unreachable!("a thread census was answered with {other:?}"),
            Err(error) if self.program_is_over(&error) => {
                return self.respond(message, Some(serde_json::json!({ "threads": [] })));
            }
            Err(error) => return Err(failed(&error)),
        };

        let listed: Vec<serde_json::Value> = census
            .threads
            .iter()
            .map(|state| {
                let where_it_was = match &state.at {
                    Some(at) => at.to_string(),
                    None => "no python frame of the program's".to_string(),
                };
                // DAP's `Thread` is an id and a name and nothing else, so the
                // name is where a thread's state can go at all
                let name = match (state.held, state.progress) {
                    (Some(stop), _) => {
                        format!("{} — held at stop {stop}, in {where_it_was}", state.thread)
                    }
                    (None, Progress::Parked) => format!(
                        "{} — held while the world is stopped, in {where_it_was}",
                        state.thread
                    ),
                    (None, _) => format!(
                        "{} — running, {:?} over {}ms, in {where_it_was}",
                        state.thread,
                        state.progress,
                        census.settle.as_millis()
                    ),
                };
                serde_json::json!({ "id": self.threads.of(state.thread), "name": name })
            })
            .collect();

        self.respond(message, Some(serde_json::json!({ "threads": listed })))?;
        Ok(())
    }

    fn stack_trace(&mut self, message: &Incoming) -> Answered {
        let stop = self.stop_of(message)?;
        let start = usize::try_from(message.arguments["startFrame"].as_u64().unwrap_or(0))
            .map_err(|_| Aborted::Refuse("`startFrame` is not a frame number".to_string()))?;
        let levels = message.arguments["levels"].as_u64().unwrap_or(0);

        // the walk is bounded from the top, because that is what the capability
        // takes. a client paging from the middle is answered from a walk that
        // reached that far, which is why delayed loading is not advertised
        let top = if levels == 0 {
            None
        } else {
            u32::try_from(start as u64 + levels).ok()
        };

        let stack = match self.ask(Request::Stack { stop, top })? {
            Response::Stack(stack) => stack,
            other => unreachable!("a stack walk was answered with {other:?}"),
        };

        let frames: Vec<serde_json::Value> = stack
            .frames
            .iter()
            .skip(start)
            .map(|frame| {
                serde_json::json!({
                    // which handle it gets is decided here, from the frame's own
                    // kind, so nothing downstream has to guess whether a
                    // `frameId` names a frame the interpreter really has
                    "id": self.handles.add(match frame.kind {
                        bpd_core::FrameKind::Python { .. } => Handle::Frame(frame.id),
                        bpd_core::FrameKind::Template { .. } => Handle::TemplateFrame(frame.id),
                    }),
                    "name": frame.name(),
                    "line": frame.line,
                    "column": 1,
                    "source": located_source_of(&frame.file, frame.line, frame.mapping.as_ref()),
                    // **always sent.** DAP reads an absent `canRestart` as a
                    // frame that can be restarted, so leaving it off offered
                    // `restartFrame` on every frame — and IntelliJ greys the
                    // action out only on an explicit `false`. a template frame
                    // is synthesised and has no instruction pointer to move
                    "canRestart": matches!(
                        frame.kind,
                        bpd_core::FrameKind::Python { restartable: true, .. }
                    ),
                })
            })
            .collect();

        // said on the console rather than among the frames. DAP's `stackFrames`
        // is a call chain and nothing else — a client draws it as one — so a
        // scheduling frame put in there would be an editor showing a call that
        // never happened. the console is where bpd's own words go
        if stack.in_a_task && stack.scheduled_by.is_empty() {
            self.event(
                "output",
                &serde_json::json!({
                    "category": "console",
                    "output": format!("{}\n", bpd_core::TASK_NOT_SEEN),
                }),
            )?;
        }
        for (at, scheduled) in stack.scheduled_by.iter().enumerate() {
            let lead = if at == 0 {
                "this stack is inside an asyncio task, scheduled at"
            } else {
                "                                     called from"
            };
            self.event(
                "output",
                &serde_json::json!({
                    "category": "console",
                    "output": format!(
                        "{lead} {}:{} in {}\n",
                        scheduled.file, scheduled.line, scheduled.function
                    ),
                }),
            )?;
        }
        // the frames a bounded record drops are the outermost, so a client
        // shown a cut one reads the last line above as where the task was
        // scheduled from. it is not, and only bpd knows that
        if stack.scheduling_cut {
            self.event(
                "output",
                &serde_json::json!({
                    "category": "console",
                    "output": "and from above that, which this record does not reach — it keeps \
                               the innermost frames only, so the outermost line above is not where \
                               the task was scheduled from\n",
                }),
            )?;
        }

        self.respond(
            message,
            Some(serde_json::json!({
                "stackFrames": frames,
                "totalFrames": stack.depth,
            })),
        )?;
        Ok(())
    }

    /// run a whole investigation and answer with the transcript of it
    ///
    /// a custom request, because DAP has none of its own: a debug script is a
    /// capability of the core, and the parity rule does not let it be an agent's
    /// alone. for a person this is *run to the third call with a negative amount
    /// and show me the stack* — a real thing to want, and no editor puts a
    /// button on it yet
    ///
    /// the steps and the budget are `bpd_core`'s own types, read straight off
    /// the request. an adapter that had its own shape for them would be a second
    /// definition of a script, and the two would drift
    fn run_script(&mut self, message: &Incoming) -> Answered {
        let stop = self.stop_of(message)?;
        let script: bpd_core::Script = serde_json::from_value(serde_json::json!({
            "steps": message.arguments["steps"],
            "budget": message.arguments["budget"],
        }))
        .map_err(|error| {
            Aborted::Refuse(format!(
                "this is not a debug script: {error}. it takes `steps`, a tree \
                 of them, and a `budget` of `steps`, `wall_ms` and `bytes` — a \
                 script without a budget is a session that can hang"
            ))
        })?;

        let ran = match self.ask(Request::RunScript { stop, script })? {
            Response::Transcript(ran) => ran,
            other => unreachable!("a debug script was answered with {other:?}"),
        };
        // the transcript is the answer, whole. an editor given only where a
        // script ended cannot tell why, for the same reason an agent cannot
        let body = serde_json::to_value(&ran)
            .expect("a transcript is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// describe a stop in one call, the way an agent's front end does
    ///
    /// the parity rule is what puts it here: the capability is the core's, and
    /// "what is the whole state at this stop" is a thing a person wants as much
    /// as an agent. an editor that would rather walk the tree still can, and is
    /// told the same values — the query is composed of the same requests
    fn state(&mut self, message: &Incoming) -> Answered {
        let stop = self.stop_of(message)?;
        let query: bpd_core::StateQuery =
            serde_json::from_value(message.arguments["query"].clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "this is not a state query: {error}. it takes `frames`, \
                 `scopes`, `expressions`, `source` and a `detail` whose `budget` \
                 bounds the whole of it"
                ))
            })?;

        let snapshot = match self.ask(Request::Query { stop, query })? {
            Response::State(snapshot) => snapshot,
            other => unreachable!("a state query was answered with {other:?}"),
        };
        let body = serde_json::to_value(&snapshot)
            .expect("a snapshot is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// what is provable about a frame's names, and for how long
    ///
    /// the names come from the client because the client is the one reading
    /// source: it knows which names the region it is analysing mentions, and
    /// every other local in the frame is a read nobody asked for
    fn facts(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["frameId"]
            .as_i64()
            .ok_or("a `bpd/facts` request arrived with no `frameId`")?;
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame) | Handle::TemplateFrame(frame)) => *frame,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, not a frame"
                )));
            }
            None => return Err(stale(reference)),
        };

        let names: Vec<String> = message.arguments["names"]
            .as_array()
            .ok_or(
                "a `bpd/facts` request needs `names`, the names to prove things about. it is a \
                 list rather than a whole scope because the client is the one reading the source \
                 that mentions them",
            )?
            .iter()
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect();

        // absent is the default rather than an error: `limit` bounds an answer
        // and a client that does not care what it costs is not making a mistake
        let limit: bpd_core::Limit = match message.arguments.get("limit") {
            Some(limit) => serde_json::from_value(limit.clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "this is not a fact limit: {error}. it takes `text`, how much of a value one \
                     fact may carry, and `depth`, how many segments of a dotted path to follow"
                ))
            })?,
            None => bpd_core::Limit::default(),
        };

        let facts = match self.ask(Request::Facts {
            frame,
            names,
            limit,
        })? {
            Response::Facts(facts) => facts,
            other => unreachable!("a fact request was answered with {other:?}"),
        };
        let body = serde_json::to_value(&facts)
            .expect("facts are built from types whose serde is derived");
        self.respond(message, Some(body))
    }

    /// what changed between two states this session read
    ///
    /// it names no thread and touches no program: both states were read when
    /// they were read, and the difference between them is data over data
    fn diff(&mut self, message: &Incoming) -> Answered {
        let parse = |field: &str| -> Result<bpd_core::SnapshotId, Aborted> {
            message.arguments[field]
                .as_str()
                .ok_or_else(|| {
                    Aborted::Refuse(format!(
                        "a `bpd/diff` needs `{field}`, a snapshot id as \
                         `bpd/state` gave it out"
                    ))
                })?
                .parse()
                .map_err(Aborted::Refuse)
        };
        let before = parse("before")?;
        let after = parse("after")?;

        let difference = match self.ask(Request::Diff { before, after })? {
            Response::Difference(difference) => difference,
            other => unreachable!("a difference was answered with {other:?}"),
        };
        let body = serde_json::to_value(&difference)
            .expect("a difference is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// start or stop recording where the program goes
    ///
    /// deliberately **not** DAP's `stepBack`. that request means "put the
    /// program back where it was", and a trail says only where it went — a
    /// client that drew this as `stepBack` would be offering to undo something
    /// bpd cannot undo. `supportsStepBack` stays unadvertised for that reason
    fn record(&mut self, message: &Incoming) -> Answered {
        let on = match &message.arguments["on"] {
            serde_json::Value::Bool(on) => *on,
            other => {
                return Err(Aborted::Refuse(format!(
                    "a `bpd/record` needs `on`, a boolean, and this was {other}. \
                     turning recording on costs about four times a bare run, so \
                     it is not something to start on a guess"
                )));
            }
        };

        // how much of each step to keep. absent is the cheap one, because the
        // depths differ by hundreds of times a bare run and a client that said
        // nothing has not asked to pay for the expensive one
        let depth = match message.arguments.get("depth") {
            None => bpd_core::Depth::default(),
            Some(named) => serde_json::from_value(named.clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "this is not a recording depth: {error}. it takes `where`, \
                     which keeps the location, `values`, which also keeps what \
                     the frame held, and `frame` and `locals`, which keep \
                     neither and exist so the cost of the other two can be \
                     told apart"
                ))
            })?,
        };

        let answer = match self.ask(Request::Record { on, depth })? {
            Response::Recording { on, held, dropped } => {
                serde_json::json!({ "recording": on, "held": held, "dropped": dropped })
            }
            other => unreachable!("a recording was answered with {other:?}"),
        };
        // on the console because it is a mode with a price, and a person who
        // left it on would otherwise have nothing to remind them
        if on {
            self.event(
                "output",
                &serde_json::json!({
                    "category": "important",
                    "output": format!(
                        "bpd is recording at depth `{depth}`. every line is watched \
                         while this is on, and what that costs depends on the depth \
                         — see the trail documentation, which carries the measured \
                         figures\n"
                    ),
                }),
            )?;
        }
        self.respond(message, Some(answer))?;
        Ok(())
    }

    /// the window of where the program has been
    fn trail(&mut self, message: &Incoming) -> Answered {
        let went = match self.ask(Request::Trail)? {
            Response::Trail(went) => went,
            other => unreachable!("a trail was answered with {other:?}"),
        };
        // the window's edge, said where a person is looking. a trail whose start
        // is not where the recording began reads as the whole run otherwise
        if went.dropped > 0 {
            self.event(
                "output",
                &serde_json::json!({
                    "category": "important",
                    "output": format!(
                        "the trail holds the last {} steps and {} fell out of the \
                         window before them, so its oldest entry is not where the \
                         recording began\n",
                        went.went.len(),
                        went.dropped
                    ),
                }),
            )?;
        }
        let body = serde_json::to_value(&went)
            .expect("a trail is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// why the program's ui recomposed — the trace ring of basedpython-ui
    ///
    /// a custom request because DAP has nothing for a ui framework's own record
    /// of itself, and an editor is where a person asks why something on screen
    /// changed. the answer is the ring whole, every location of it mapped to
    /// `.by` lines the way a stack frame is, in the body
    fn recompositions(&mut self, message: &Incoming) -> Answered {
        let ring = match self.ask(Request::Recompositions)? {
            Response::Recompositions(ring) => ring,
            other => unreachable!("the trace ring was answered with {other:?}"),
        };
        // the ring's edge, said where a person is looking, for the reason the
        // trail's is: an answer whose oldest record is not where the trace
        // began reads as the whole history otherwise
        if ring.records.cut() {
            self.event(
                "output",
                &serde_json::json!({
                    "category": "important",
                    "output": format!(
                        "the trace holds the last {} records and {} are not here — \
                         they fell off the runtime's own ring or off this answer's \
                         bound — so its oldest entry is not where the trace began\n",
                        ring.records.kept.len(),
                        ring.records.dropped
                    ),
                }),
            )?;
        }
        let body = serde_json::to_value(&ring)
            .expect("the trace ring is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// forward every trace record the ui runtime writes, or stop
    ///
    /// a boolean, refused when it is not one: turning the stream on makes the
    /// agent read a record off every audit event the runtime raises, and a busy
    /// ui raises one per scope run, so it is not something to start on a guess
    fn watch_recompositions(&mut self, message: &Incoming) -> Answered {
        let on = match &message.arguments["on"] {
            serde_json::Value::Bool(on) => *on,
            other => {
                return Err(Aborted::Refuse(format!(
                    "a `bpd/watchRecompositions` needs `on`, a boolean, and this \
                     was {other}. with it on the agent forwards every record the \
                     ui runtime writes — one per scope run — so it is not \
                     something to start on a guess"
                )));
            }
        };
        // part of the configuration phase when it comes before the program, and
        // held the way the exception filters are: turned on with the rest of
        // what was held the moment there is a program, before it runs a line.
        // `watching` is false because it is — nothing is forwarding anything
        // yet — and `pending` says that it will be
        if self.session.is_none() {
            self.watch = Some(on);
            self.respond(
                message,
                Some(serde_json::json!({ "watching": false, "pending": on })),
            )?;
            return Ok(());
        }

        let watching = match self.ask(Request::WatchRecompositions { on })? {
            Response::WatchingRecompositions { on } => on,
            other => unreachable!("the recomposition watch was answered with {other:?}"),
        };
        if watching {
            self.say(WATCHING)?;
        }
        self.respond(message, Some(serde_json::json!({ "watching": watching })))?;
        Ok(())
    }

    /// what is holding an object, and how
    ///
    /// a custom request because DAP has none and will not grow one: its model of
    /// state is a tree walked **downwards** from a frame, and this is the
    /// question asked upwards from an object. `variablesReference` cannot
    /// express it — there is no handle for "the things that point at this"
    fn retainers(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["frameId"]
            .as_i64()
            .ok_or("a `bpd/retainers` needs `frameId`, the frame to evaluate in")?;
        let expression = message.arguments["expression"].as_str().ok_or(
            "a `bpd/retainers` needs `expression`, naming the object to ask \
             about. an object has no id of its own that outlives being asked \
             about, so an expression is the only way to point at one",
        )?;

        // a python frame only. a template frame resolves its syntax to a **new**
        // value — `{{ user.name }}` builds a string — so a walk would find what
        // the resolution just made, which is the agent's refusal to give
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame)) => *frame,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, not a python frame"
                )));
            }
            None => return Err(stale(reference)),
        };

        let found = match self.ask(Request::Retainers {
            frame,
            expression: expression.to_string(),
        })? {
            Response::Retainers(found) => found,
            other => unreachable!("a retainer walk was answered with {other:?}"),
        };

        // on the console as well as in the body, because the coverage is the
        // half a person acts on and a debug console is where they are looking.
        // a list of holders read without it answers a narrower question than the
        // one that was asked
        self.event(
            "output",
            &serde_json::json!({
                "category": "console",
                "output": format!(
                    "what holds {}: {} found. {}\n",
                    found.of,
                    found.found.len(),
                    found.coverage.not_python
                ),
            }),
        )?;

        let body = serde_json::to_value(&found)
            .expect("a retainer answer is built from types whose serde is derived");
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// replace the code the process is running for one file with what is on disk
    ///
    /// a custom request, because DAP has none of its own: its `restart` throws
    /// the process away and starts another, and the whole point of this is that
    /// the process stays. the answer is `bpd_core::Replaced` whole — an editor
    /// given only "yes" cannot show what is now different about the process, and
    /// one given only "no" cannot show which of the user's edits to undo
    fn replace_code(&mut self, message: &Incoming) -> Answered {
        let files = files_to_replace(&message.arguments)?;

        // optional, defaulting off. it says whether `_by_sourcemap.py` was
        // rewritten beside the code being replaced, which is what decides which
        // table the new code is compiled onto its `.by` through — a fact about
        // what the caller just did to the tree, and not one to guess at
        let remap = match message.arguments.get("remap") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(asked)) => *asked,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "`remap` is a boolean and this was {other}"
                )));
            }
        };

        // optional, defaulting to none. what `by retranspile` printed for each
        // `.by` of a program run in place that was edited, as it printed it:
        // the transpile is the caller's to have made, as a re-stage is, and bpd
        // checks it against disk before anything is compiled from it
        let retranspiled = match message.arguments.get("retranspiled") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(answers) => serde_json::from_value(answers.clone()).map_err(|error| {
                Aborted::Refuse(format!(
                    "`retranspiled` is a list of what `by retranspile` printed for \
                     each file, as it printed it, and this was not: {error}"
                ))
            })?,
        };

        // an optional argument, defaulting off, because the default is the
        // guarantee: a replacement under a live frame leaves the process
        // running two versions of one function, and a client that had not asked
        // for that must not be given it by an adapter's convenience
        let even_under_a_live_frame = match message.arguments.get("evenUnderALiveFrame") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(asked)) => *asked,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "`evenUnderALiveFrame` is a boolean and this was {other}. it \
                     trades the guarantee that the process never runs two \
                     versions of one function for a report of every frame that \
                     will, and guessing which was meant is not a trade bpd can \
                     make for a client"
                )));
            }
        };

        let replaced = match self.ask(Request::ReplaceCode {
            files,
            remap,
            retranspiled,
            even_under_a_live_frame,
        })? {
            Response::Replaced(replaced) => replaced,
            other => unreachable!("a code replacement was answered with {other:?}"),
        };

        // nothing on the `output` stream. a reload is something the user pressed
        // a button for, and its answer goes back to the button: an editor shows a
        // refusal where the user is looking, and a debug console filling with a
        // line per press is noise in the program's own output. so each file's
        // refusals ride in the body as `said`, one sentence each, so a client
        // shows bpd's words rather than writing its own from the variants
        let mut body = serde_json::to_value(&replaced)
            .expect("a replacement is built from types whose serde is derived");
        for (one, answered) in replaced.files.iter().zip(
            body["files"]
                .as_array_mut()
                .expect("`Replacements::files` serialises as a list")
                .iter_mut(),
        ) {
            if let bpd_core::Replacement::Refused { because } = &one.outcome {
                answered["said"] = because.iter().map(ToString::to_string).collect();
            }
        }
        self.respond(message, Some(body))?;
        Ok(())
    }

    fn scopes(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["frameId"]
            .as_i64()
            .ok_or("a `scopes` request arrived with no `frameId`")?;
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame)) => *frame,
            // a django template frame's scopes are the layers of its template
            // context, one DAP scope each. it is the same tree walk a client
            // already does, over the thing a template frame actually has
            Some(Handle::TemplateFrame(frame)) => return self.template_scopes(message, *frame),
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, not a frame"
                )));
            }
            None => return Err(stale(reference)),
        };

        // the frame's own names as one list, and the module's apart from them.
        // PyCharm's python debugger shows a frame's locals flat — measured on
        // 263.7607 with a closure in the frame — and DAP gave it three groups,
        // `local`, `cell` and `free`, one of them usually empty. what python
        // resolves a name by is still the scope it is in: a value opened from
        // the list is re-read from that scope, and a write goes to it
        let scopes = vec![
            serde_json::json!({
                "name": "locals",
                "presentationHint": "locals",
                "variablesReference": self.handles.add(Handle::Locals { frame }),
                "expensive": false,
            }),
            serde_json::json!({
                "name": Scope::Global.to_string(),
                "presentationHint": "globals",
                "variablesReference": self.handles.add(Handle::Scope {
                    frame,
                    scope: Scope::Global,
                }),
                // a module namespace begins with `__builtins__`, and a client
                // that opened it without being asked would spend the whole
                // byte budget on it
                "expensive": true,
            }),
        ];

        self.respond(message, Some(serde_json::json!({ "scopes": scopes })))?;
        Ok(())
    }

    /// the layers of a template frame's django context, as DAP scopes
    ///
    /// the context is read here rather than counted from somewhere else,
    /// because how many layers there are is a fact about the render and there is
    /// nowhere else it is written down. the values are read again when a client
    /// opens one, exactly as a python scope's are
    fn template_scopes(&mut self, message: &Incoming, frame: FrameId) -> Answered {
        let detail = self.configuration().variables;
        let context = match self.ask(Request::TemplateContext { frame, detail })? {
            Response::TemplateContext(context) => context,
            other => unreachable!("a template context was answered with {other:?}"),
        };

        let shadowed = context.shadowed();
        let scopes: Vec<serde_json::Value> = context
            .layers
            .iter()
            .map(|layer| {
                let hidden: Vec<&str> = shadowed
                    .iter()
                    .filter(|name| {
                        name.layers.contains(&layer.index)
                            && name.layers.last() != Some(&layer.index)
                    })
                    .map(|name| name.name.as_str())
                    .collect();
                let named = if hidden.is_empty() {
                    format!("template layer {}", layer.index)
                } else {
                    // a name an inner layer shadows is not the value the
                    // template renders, and DAP has nowhere else to say so
                    format!(
                        "template layer {} — shadowed here: {}",
                        layer.index,
                        hidden.join(", ")
                    )
                };
                serde_json::json!({
                    "name": named,
                    "presentationHint": "locals",
                    "variablesReference": self.handles.add(Handle::TemplateLayer {
                        frame,
                        index: layer.index,
                    }),
                    "expensive": false,
                })
            })
            .collect();

        self.respond(message, Some(serde_json::json!({ "scopes": scopes })))?;
        Ok(())
    }

    fn variables(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["variablesReference"]
            .as_i64()
            .ok_or("a `variables` request arrived with no `variablesReference`")?;

        for paging in ["start", "count", "filter"] {
            if !message.arguments[paging].is_null() {
                return Err(Aborted::Refuse(format!(
                    "this client sent `{paging}`. bpd does not advertise variable \
                     paging: a value is read with a stated bound on how many \
                     children come back, and the answer says when the bound bit"
                )));
            }
        }

        let handle = self
            .handles
            .get(reference)
            .ok_or_else(|| stale(reference))?
            .clone();

        let variables = match handle {
            Handle::Scope { frame, scope } => {
                let mut listed = self.read_scope(frame, scope, &[])?;
                for variable in &mut listed {
                    if let Some(fields) = variable.as_object_mut() {
                        fields.remove("unbound");
                    }
                }
                if scope == Scope::Global {
                    let shadowing = self.frame_names(frame)?;
                    for variable in &mut listed {
                        if let Some(name) = variable["name"].as_str()
                            && !shadowing.iter().any(|bound| bound == name)
                        {
                            named_for_evaluation(variable);
                        }
                    }
                }
                listed
            }
            Handle::Locals { frame } => self.read_locals(frame)?,
            Handle::Nested { frame, scope, path } => self.read_scope(frame, scope, &path)?,
            Handle::Stored { stop, value } => {
                let mut listed = Vec::new();
                for child in crate::handles::children(&value) {
                    let reference = if expandable(child.value) {
                        self.handles.add(Handle::Stored {
                            stop,
                            value: child.value.clone(),
                        })
                    } else {
                        0
                    };
                    listed.push(variable(&child.name, child.value, reference));
                }
                listed
            }
            Handle::TemplateLayer { frame, index } => self.read_template_layer(frame, index)?,
            Handle::Frame(frame) | Handle::TemplateFrame(frame) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {frame}, which is a frame. ask for its \
                     scopes and then for the variables of one of them"
                )));
            }
            Handle::Goto { frame, line } => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names line {line} of {frame}, which is a place \
                     to move to rather than a value. it is what a `goto` \
                     carries"
                )));
            }
            Handle::StepTarget { frame, offset } => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names the call at offset {offset} of {frame}, which \
                     is what a `stepIn` carries as its `targetId`"
                )));
            }
        };

        self.respond(message, Some(serde_json::json!({ "variables": variables })))?;
        Ok(())
    }

    /// read one scope, opened as far as `path` goes, and list what is at `path`
    ///
    /// the depth asked for is the length of the path, so the client's own
    /// expansion is what decides how deep the read goes. a scope read at depth
    /// zero reports each name's type and size and opens nothing, which is what
    /// a collapsed tree shows
    /// what one layer of a template frame's django context holds
    ///
    /// the context is read again rather than remembered, for the reason a
    /// python scope is: the program is still running, and a value read at the
    /// stop and shown a minute later is a value that may already be something
    /// else
    ///
    /// a value inside a layer opens no further. django's context is not a scope
    /// bpd can walk a path back into — `Request::TemplateContext` reads the
    /// layers, and there is no request that re-reads one name of one of them —
    /// so what a client gets is the layer as it was read, to the depth the
    /// configured bounds allowed, and the answer says where that ran out
    fn read_template_layer(
        &mut self,
        frame: FrameId,
        index: u32,
    ) -> Result<Vec<serde_json::Value>, Aborted> {
        let detail = self.configuration().variables;
        let context = match self.ask(Request::TemplateContext { frame, detail })? {
            Response::TemplateContext(context) => context,
            other => unreachable!("a template context was answered with {other:?}"),
        };

        let layer = context
            .layers
            .iter()
            .find(|layer| layer.index == index)
            .ok_or_else(|| {
                Aborted::Refuse(format!(
                    "the template context of {frame} no longer has a layer \
                     {index}. it was read again to open it and the render has \
                     moved on since"
                ))
            })?;

        let mut listed = Vec::new();
        for entry in &layer.entries {
            let reference = if expandable(&entry.value) {
                self.stored(frame.stop, &entry.value)
            } else {
                0
            };
            listed.push(variable(&entry.name, &entry.value, reference));
        }
        for omitted in &layer.omitted {
            listed.push(serde_json::json!({
                "name": "(left out)",
                "value": omitted.to_string(),
                "variablesReference": 0,
            }));
        }
        Ok(listed)
    }

    /// the local, cell and free names of a frame as one list
    ///
    /// each name listed from the scope it is in, so opening one re-reads it
    /// there. a name the frame has and holds nothing under yet — a local not
    /// assigned at this line — is not a variable to show, and `PyCharm` shows
    /// none; they are named together on one line at the end rather than left
    /// out, because a name that is not there and a name that holds nothing are
    /// different facts
    fn read_locals(&mut self, frame: FrameId) -> Result<Vec<serde_json::Value>, Aborted> {
        let mut listed = Vec::new();
        let mut unbound = Vec::new();
        for scope in [Scope::Local, Scope::Cell, Scope::Free] {
            let (read, names) = self.read_scope_listing(frame, scope)?;
            listed.extend(read);
            unbound.extend(names);
        }
        // a frame's own names are evaluated against its `f_locals`, which is
        // where these three were read from, so the name reads what was shown
        for variable in &mut listed {
            named_for_evaluation(variable);
        }
        if !unbound.is_empty() {
            listed.push(serde_json::json!({
                "name": "(not bound yet)",
                "value": format!(
                    "{} — names of this frame that hold nothing at this line",
                    unbound.join(", ")
                ),
                "variablesReference": 0,
            }));
        }
        Ok(listed)
    }

    /// the names a frame's local, cell and free scopes hold something under
    ///
    /// what shadows a module name in the frame: an expression evaluated there
    /// reads `f_locals` first. read for the names alone, as [`Self::scope_holding`]
    /// reads them
    fn frame_names(&mut self, frame: FrameId) -> Result<Vec<String>, Aborted> {
        let mut names = Vec::new();
        for scope in [Scope::Local, Scope::Cell, Scope::Free] {
            let read = match self.ask(Request::Variables {
                frame,
                scope,
                detail: Detail {
                    depth: 0,
                    text: 0,
                    budget: u32::MAX,
                    attributes: false,
                    repr: false,
                    ..self.configuration().variables
                },
                selection: Selection {
                    names: None,
                    objects: None,
                },
            })? {
                Response::Variables(read) => read,
                other => unreachable!("a scope read was answered with {other:?}"),
            };
            names.extend(read.entries.into_iter().map(|entry| entry.name));
        }
        Ok(names)
    }

    /// which of a frame's local, cell and free scopes has this name
    ///
    /// read for the names alone: nothing opened, no text, no instance
    /// dictionary and no `repr`, whatever the configuration reads values with.
    /// finding where a name is runs none of the program's code, and a budget
    /// that cut the list short would hide the name being looked for
    fn scope_holding(&mut self, frame: FrameId, name: &str) -> Result<Scope, Aborted> {
        for scope in [Scope::Local, Scope::Cell, Scope::Free] {
            let read = match self.ask(Request::Variables {
                frame,
                scope,
                detail: Detail {
                    depth: 0,
                    text: 0,
                    budget: u32::MAX,
                    attributes: false,
                    repr: false,
                    ..self.configuration().variables
                },
                selection: Selection {
                    names: Some(vec![name.to_string()]),
                    objects: None,
                },
            })? {
                Response::Variables(read) => read,
                other => unreachable!("a scope read was answered with {other:?}"),
            };
            if read.entries.iter().any(|entry| entry.name == name)
                || read.unbound.iter().any(|unbound| unbound == name)
            {
                return Ok(scope);
            }
        }
        Err(Aborted::Refuse(format!(
            "{frame} has no local, cell or free name `{name}` to write"
        )))
    }

    /// one scope's names as variables, and the names it holds nothing under
    fn read_scope_listing(
        &mut self,
        frame: FrameId,
        scope: Scope,
    ) -> Result<(Vec<serde_json::Value>, Vec<String>), Aborted> {
        let mut listed = self.read_scope(frame, scope, &[])?;
        let unbound: Vec<String> = listed
            .iter()
            .filter(|variable| variable["unbound"] == true)
            .filter_map(|variable| variable["name"].as_str().map(ToString::to_string))
            .collect();
        listed.retain(|variable| variable["unbound"] != true);
        Ok((listed, unbound))
    }

    fn read_scope(
        &mut self,
        frame: FrameId,
        scope: Scope,
        path: &[Step],
    ) -> Result<Vec<serde_json::Value>, Aborted> {
        let read = self.read_at(frame, scope, path)?;
        if let Some((name, rest)) = path.split_first() {
            let node = opened(&read, frame, scope, name, rest)?;
            let mut listed = Vec::new();
            for child in crate::handles::children(node) {
                let mut deeper = path.to_vec();
                deeper.push(child.step);
                let reference = if expandable(child.value) {
                    self.handles.add(Handle::Nested {
                        frame,
                        scope,
                        path: deeper,
                    })
                } else {
                    0
                };
                listed.push(variable(&child.name, child.value, reference));
            }
            // what the opened value's own read left out, said where its
            // children are, the way a scope's is. its line no longer can: the
            // listing it is on does not open it
            listed.extend(crate::render::left_out(node).map(left_out));
            return Ok(listed);
        }
        Ok(self.listed_scope(frame, scope, &read))
    }

    /// what a scope read finds at `path`, read again to open it
    fn read_at(
        &mut self,
        frame: FrameId,
        scope: Scope,
        path: &[Step],
    ) -> Result<bpd_core::Variables, Aborted> {
        // read to the depth the configuration asks for **below** the level being
        // listed, and at least one: a variable's line shows what it holds, and
        // what a container holds is one level below it. reading to exactly the
        // level listed — which this used to — left every container's line as
        // the depth notice and nothing of the program's
        let below = self.configuration().variables.depth.max(1);
        let detail = Detail {
            depth: u32::try_from(path.len())
                .ok()
                .and_then(|listed| listed.checked_add(below))
                .ok_or_else(|| {
                    Aborted::from("a value cannot be expanded four billion levels down")
                })?,
            ..self.configuration().variables
        };

        match self.ask(Request::Variables {
            frame,
            scope,
            detail,
            selection: selecting(path)?,
        })? {
            Response::Variables(read) => Ok(read),
            other => unreachable!("a scope read was answered with {other:?}"),
        }
    }

    /// a scope's own names, as `variables` lists them
    fn listed_scope(
        &mut self,
        frame: FrameId,
        scope: Scope,
        read: &bpd_core::Variables,
    ) -> Vec<serde_json::Value> {
        let mut listed = Vec::new();
        for entry in &read.entries {
            let reference = if expandable(&entry.value) {
                self.handles.add(Handle::Nested {
                    frame,
                    scope,
                    path: vec![Step::Attribute(entry.name.clone())],
                })
            } else {
                0
            };
            listed.push(variable(&entry.name, &entry.value, reference));
        }

        // a name the scope has and the frame does not hold yet, and a name whose
        // value the frame does not expose. neither is a value and neither is
        // absent, so neither is left out
        for name in &read.unbound {
            listed.push(serde_json::json!({
                "name": name,
                "value": "unbound — the scope has this name and the frame holds nothing under it at this line",
                "variablesReference": 0,
                // read by `read_locals`, which names these together instead
                "unbound": true,
            }));
        }
        for name in &read.unreadable {
            listed.push(serde_json::json!({
                "name": name,
                "value": "unreadable — the value lives in a cell only the function object holds, which is how a class body sees a variable of the function around it",
                "variablesReference": 0,
            }));
        }
        listed.extend(read.omitted.iter().map(left_out));
        listed
    }

    fn set_variable(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["variablesReference"]
            .as_i64()
            .ok_or("a `setVariable` request arrived with no `variablesReference`")?;
        let name = message.arguments["name"]
            .as_str()
            .ok_or("a `setVariable` request arrived with no `name`")?
            .to_string();
        let value = message.arguments["value"]
            .as_str()
            .ok_or("a `setVariable` request arrived with no `value`")?
            .to_string();

        let (frame, scope) = match self.handles.get(reference) {
            Some(Handle::Scope { frame, scope }) => (*frame, *scope),
            Some(Handle::Locals { frame }) => (*frame, self.scope_holding(*frame, &name)?),
            Some(_) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names something inside a value, and bpd writes a \
                     **name of a frame's scope**. writing an attribute or an item \
                     means running the program's own `__setattr__` or \
                     `__setitem__`, which is the program rather than the debugger"
                )));
            }
            None => return Err(stale(reference)),
        };

        let detail = self.configuration().variables;
        let written = match self.ask(Request::SetVariable {
            frame,
            scope,
            name,
            value,
            detail,
        })? {
            Response::Evaluated(written) => written,
            other => unreachable!("a variable write was answered with {other:?}"),
        };

        let value = match written {
            Evaluated::Value { value } => value,
            Evaluated::Raised { error } => {
                return Err(Aborted::Refuse(format!(
                    "the value to write did not evaluate: {error}"
                )));
            }
        };

        let reference = self.stored(frame.stop, &value);
        self.respond(
            message,
            Some(serde_json::json!({
                "value": summary(&value),
                "type": value.kind,
                "variablesReference": reference,
            })),
        )?;
        Ok(())
    }

    fn evaluate(&mut self, message: &Incoming) -> Answered {
        let expression = message.arguments["expression"]
            .as_str()
            .ok_or("an `evaluate` request arrived with no expression")?
            .to_string();
        let reference = message.arguments["frameId"].as_i64().ok_or(
            "an `evaluate` request arrived with no `frameId`. bpd evaluates an \
             expression **in a frame**, because that is what decides what a name \
             means — there is no frameless context to evaluate one in",
        )?;
        // either kind of frame: a template frame is where template syntax is
        // evaluated, and refusing one here would leave the capability with no
        // DAP route at all
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame) | Handle::TemplateFrame(frame)) => *frame,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, not a frame"
                )));
            }
            None => return Err(stale(reference)),
        };

        let detail = self.configuration().variables;
        // statements only from the console. DAP names where an evaluation comes
        // from, and a hover or a watch that ran an assignment would change the
        // program for having been looked at
        let statements = message.arguments["context"].as_str() == Some("repl");
        let evaluated = match self.ask(Request::Evaluate {
            frame,
            expression,
            detail,
            statements,
        })? {
            Response::Evaluated(evaluated) => evaluated,
            other => unreachable!("an evaluation was answered with {other:?}"),
        };

        let value = match evaluated {
            Evaluated::Value { value } => value,
            // an expression that raised has an answer and the answer is the
            // exception. reporting `None` for it would be inventing a value the
            // program never produced
            Evaluated::Raised { error } => return Err(Aborted::Refuse(error.to_string())),
        };

        let reference = self.stored(frame.stop, &value);
        self.respond(
            message,
            Some(serde_json::json!({
                "result": summary(&value),
                "type": value.kind,
                "variablesReference": reference,
            })),
        )?;
        Ok(())
    }

    fn continue_(&mut self, message: &Incoming) -> Answered {
        let single = message.arguments["singleThread"] == serde_json::Value::Bool(true);
        let which = if single {
            let stop = self.stop_of(message)?;
            let thread = self
                .announced
                .iter()
                .find(|held| held.stop == stop)
                .map(|held| held.thread)
                .ok_or_else(|| Aborted::Refuse(format!("stop {stop} is not held")))?;
            Which::Named {
                threads: vec![thread],
            }
        } else {
            Which::All
        };

        self.resume(which)?;
        self.respond(
            message,
            Some(serde_json::json!({ "allThreadsContinued": !single })),
        )?;
        Ok(())
    }

    /// the session's half of a `terminate`: the program has already been asked
    /// to end, by the thread that reads the client — see `read_client`
    ///
    /// a thread held at a stop runs none of the program, the signal handler
    /// among it, so everything held is let go, now and for as long as the
    /// program takes. a program not let go at all yet
    /// has run no line of its own and installed no handler, so it is ended.
    /// and with no program, there is nothing for the session to wait on, and
    /// it is over
    fn terminate(&mut self, message: &Incoming) -> Answered {
        if self.session.is_none() || self.exited {
            self.respond(message, None)?;
            return self.event("terminated", &serde_json::json!({}));
        }
        if !self.begun {
            if let Err(reason) = end_debuggee(&self.interrupt) {
                return Err(Aborted::Refuse(reason));
            }
            self.exited = true;
            self.respond(message, None)?;
            return self.event("terminated", &serde_json::json!({}));
        }
        self.ending = true;
        if self.holding() {
            self.resume(Which::All)?;
        }
        self.respond(message, None)
    }

    /// the session's half of a `disconnect` that does not end the program —
    /// see `read_client`
    ///
    /// the client is done with it, so nothing may stop it again: the
    /// breakpoints and the exception filters are cleared and whatever is held
    /// is let go. the session is over for the client, and [`Self::wait_out`]
    /// waits for the program to end — bpd is its parent, and leaving it would
    /// be leaving it with nobody to reap it or say how it ended
    fn release(&mut self, message: &Incoming) -> Answered {
        // a program bpd attached to is given back, whole, and goes on running:
        // there is nothing to wait for, because nothing is ending
        if self.arrival == Arrival::Adopted && self.session.is_some() && !self.exited {
            let detached = self.ask(Request::Detach).map(|answer| match answer {
                Response::Detached => (),
                other => unreachable!("a detach was answered with {other:?}"),
            });
            // the program is not this connection's any more, and nothing is
            // left to wait out
            self.session = None;
            self.finish(detached).map_err(Aborted::Wire)?;
            self.respond(message, None)?;
            return self.event("terminated", &serde_json::json!({}));
        }
        if let Some(session) = self.session.as_mut() {
            session.left();
        }
        let cleared = if self.session.is_some() && !self.exited {
            self.ask(Request::SetBreakpoints {
                breakpoints: Vec::new(),
            })
            .and_then(|_| {
                self.ask(Request::SetExceptionBreakpoints {
                    raised: false,
                    uncaught: false,
                    classes: Vec::new(),
                })
            })
            .map(|_| ())
        } else {
            Ok(())
        };
        // the client is answered whatever clearing came to, and told: a stop it
        // did not prevent is let go by the wait all the same
        self.finish(cleared).map_err(Aborted::Wire)?;
        self.respond(message, None)?;
        self.event("terminated", &serde_json::json!({}))
    }

    /// a `disconnect` that lets the program go has been answered, and what is
    /// left is the program
    ///
    /// what answering it came to is reported after the wait: a client that could
    /// not be told is no reason to leave the program
    fn released(&mut self, answered: Answered) -> Result<Ended, crate::wire::Error> {
        let answered = self.finish(answered);
        let ended = self.client_left()?;
        answered?;
        Ok(ended)
    }

    /// the thread reading the client has gone, and what is left is the program
    /// the client left behind, unless it was ended on the way out
    fn client_left(&mut self) -> Result<Ended, crate::wire::Error> {
        if !self.stopping.load(Ordering::Relaxed) {
            self.wait_out()?;
        }
        Ok(Ended::WithTheClient)
    }

    /// run a released program to its end, letting go of anything that stops
    ///
    /// nobody is told anything about the program: the client has disconnected.
    /// what is kept is how it exited, which is this process's exit under
    /// `--listen`, and losing that is the one thing that has to be said, so it
    /// is an error for whoever started this process to read
    ///
    /// waited on in slices for the reason [`WAIT_SLICE`] gives: the engine is one
    /// object behind one lock, and a second connection needs it for as long as
    /// this program runs
    fn wait_out(&mut self) -> Result<(), crate::wire::Error> {
        if self.exited {
            return Ok(());
        }
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        session.left();
        // a stop the cleared set did not prevent — the entry stop of a program
        // never let go, a thread already on its way into one, a program that
        // ended with threads held — is let go, and the program waited on again.
        // a resume with nothing held is refused, which is nothing to act on
        let let_go = |session: &mut Box<dyn Session>| {
            drop(session.dispatch(
                Addressed::unnamed(Request::Resume { which: Which::All }),
                &mut Unheard,
            ));
        };
        let_go(session);
        loop {
            match session.dispatch(
                Addressed::unnamed(Request::Wait {
                    deadline: Some(WAIT_SLICE),
                }),
                &mut Unheard,
            ) {
                Ok(Response::Ran(Running::Exited { status, .. })) => {
                    self.program_exit = Some(status);
                    return Ok(());
                }
                Ok(Response::Ran(Running::Stopped { .. } | Running::Finishing { .. })) => {
                    let_go(session);
                }
                Ok(Response::Ran(Running::StillRunning { .. })) => {}
                Ok(Response::Ran(Running::Ended { .. })) => return Ok(()),
                Ok(other) => unreachable!("a wait was answered with {other:?}"),
                Err(error) => {
                    return Err(crate::wire::Error::ProgramLost {
                        reason: describe(error.as_ref()),
                    });
                }
            }
        }
    }

    fn step(&mut self, message: &Incoming, kind: StepKind) -> Answered {
        if let Some(granularity) = message.arguments["granularity"].as_str()
            && granularity == "instruction"
        {
            return Err(Aborted::Refuse(
                "bpd steps by line. an instruction step would mean reporting a \
                 location between two lines of source, and there is no line \
                 number that describes one"
                    .to_string(),
            ));
        }

        let stop = self.stop_of(message)?;
        // smart step into: the target names a call of the held line, minted by
        // `stepInTargets` at this stop
        let target = match message.arguments["targetId"].as_i64() {
            None => None,
            Some(reference) => match self.handles.get(reference) {
                Some(Handle::StepTarget { frame, offset }) if frame.stop == stop => Some(*offset),
                Some(Handle::StepTarget { .. }) => {
                    return Err(Aborted::Refuse(format!(
                        "target {reference} names a call of another thread's line"
                    )));
                }
                Some(other) => {
                    return Err(Aborted::Refuse(format!(
                        "{reference} names {other:?}, not a call to step into"
                    )));
                }
                None => return Err(stale(reference)),
            },
        };
        match self.ask(Request::Step { stop, kind, target })? {
            Response::Resumed { .. } => {}
            other => unreachable!("a step was answered with {other:?}"),
        }
        self.respond(message, None)?;
        Ok(())
    }

    /// the calls the held line of a frame can be stepped into — smart step into
    ///
    /// each is named by what it calls, as the source spells it, and minted as
    /// a handle a `stepIn` names with `targetId`. a call into a builtin is a
    /// target like any other, and stepping into it lands where a step over
    /// would, because there is no python frame to land in
    fn step_in_targets(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["frameId"]
            .as_i64()
            .ok_or("a `stepInTargets` request arrived with no `frameId`")?;
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame)) => *frame,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, and only a python frame makes calls \
                     a step can go into"
                )));
            }
            None => return Err(stale(reference)),
        };
        let targets = match self.ask(Request::StepInTargets { frame })? {
            Response::StepInTargets(targets) => targets,
            other => unreachable!("step in targets were answered with {other:?}"),
        };
        let listed: Vec<serde_json::Value> = targets
            .iter()
            .map(|target| {
                let id = self.handles.add(Handle::StepTarget {
                    frame,
                    offset: target.offset,
                });
                let mut listed = serde_json::json!({
                    "id": id,
                    "label": target.label,
                    "line": target.line,
                });
                if let Some((column, end)) = target.columns {
                    listed["column"] = column.into();
                    listed["endColumn"] = end.into();
                }
                listed
            })
            .collect();
        self.respond(message, Some(serde_json::json!({ "targets": listed })))?;
        Ok(())
    }

    /// what a data breakpoint could watch: a child of a container the client
    /// was handed, or an expression resolved in a frame
    ///
    /// a refusal is an answer here rather than an error: DAP's own shape for
    /// "nothing can be watched" is a `dataId` of null and the reason as the
    /// `description`, which is what a client shows the user
    fn data_breakpoint_info(&mut self, message: &Incoming) -> Answered {
        let arguments = &message.arguments;
        if arguments["asAddress"] == true || !arguments["bytes"].is_null() {
            return Err(Aborted::Refuse(
                "this client asked about an address. a data breakpoint in bpd \
                 watches a key of a dict — a global, an attribute or a dict \
                 entry — through cpython's dict watchers, and never memory: an \
                 address in a cpython process names an object's header, and a \
                 write to the object is not a write there"
                    .to_string(),
            ));
        }
        if !arguments["mode"].is_null() {
            return Err(Aborted::Refuse(
                "this client sent a `mode`, and bpd advertises no data breakpoint \
                 modes: the one access a data breakpoint can have is a write"
                    .to_string(),
            ));
        }
        let name = arguments["name"]
            .as_str()
            .ok_or("a `dataBreakpointInfo` request arrived with no `name`")?;
        let (frame, target) = match arguments["variablesReference"].as_i64() {
            Some(reference) => self.child_named(reference, name)?,
            None => (
                self.frame_of_an_expression(arguments)?,
                Target::Expression {
                    expression: name.to_string(),
                },
            ),
        };
        let asked = target.to_string();
        let body = match self.ask(Request::DataBreakpointInfo { frame, target })? {
            Response::DataBreakpointInfo(Watchable::Place { place }) => serde_json::json!({
                "dataId": place.id,
                "description": place.to_string(),
                DATA_NAME_FIELD: asked,
                "accessTypes": ["write"],
                // a place is one dict of one process, and a session that
                // restored it into another would be watching nothing
                "canPersist": false,
            }),
            Response::DataBreakpointInfo(Watchable::Refused { reason }) => serde_json::json!({
                "dataId": serde_json::Value::Null,
                "description": reason.to_string(),
            }),
            other => unreachable!("a data breakpoint question was answered with {other:?}"),
        };
        self.respond(message, Some(body))?;
        Ok(())
    }

    /// the frame a `dataBreakpointInfo` names an expression in
    fn frame_of_an_expression(&self, arguments: &serde_json::Value) -> Result<FrameId, Aborted> {
        let reference = arguments["frameId"].as_i64().ok_or(
            "a `dataBreakpointInfo` with no `variablesReference` names an \
             expression, and it arrived with no `frameId`. bpd resolves an \
             expression **in a frame**: which dict a name is stored in is the \
             frame's answer, and there is no frameless global scope to ask \
             instead",
        )?;
        match self.handles.get(reference) {
            Some(Handle::Frame(frame)) => Ok(*frame),
            Some(Handle::TemplateFrame(_)) => Err(Aborted::Refuse(format!(
                "{reference} is a django template frame, where an expression is \
                 template syntax and names no place a python write is stored. \
                 ask from the python frame that renders it"
            ))),
            Some(other) => Err(Aborted::Refuse(format!(
                "{reference} names {other:?}, not a frame"
            ))),
            None => Err(stale(reference)),
        }
    }

    /// the target a child of a variables container names
    ///
    /// a scope's own name is that name, and anything deeper is the path the
    /// container was opened down: the agent walks the same steps again in the
    /// program as it is now, and says so when one no longer lands
    fn child_named(&mut self, reference: i64, name: &str) -> Result<(FrameId, Target), Aborted> {
        let (frame, scope, path) = match self.handles.get(reference).cloned() {
            Some(Handle::Scope { frame, scope }) => (frame, scope, Vec::new()),
            Some(Handle::Locals { frame }) => (frame, self.scope_holding(frame, name)?, Vec::new()),
            Some(Handle::Nested { frame, scope, path }) => {
                let read = self.read_at(frame, scope, &path)?;
                let (root, rest) = path
                    .split_first()
                    .expect("a nested reference is minted with the name it opens");
                let node = opened(&read, frame, scope, root, rest)?;
                let step = crate::handles::children(node)
                    .into_iter()
                    .find(|child| child.name == name)
                    .map(|child| child.step)
                    .ok_or_else(|| {
                        Aborted::Refuse(format!(
                            "{reference} no longer holds a `{name}`. the value was \
                             read again to find it and the program has changed \
                             since — every thread but the held one keeps running"
                        ))
                    })?;
                let mut path = path;
                path.push(step);
                (frame, scope, path)
            }
            Some(Handle::Stored { .. }) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} is inside a value an evaluation produced, which is \
                     kept nowhere a write could be seen from: finding it again \
                     would mean running the expression again. ask about the \
                     expression itself, with `frameId`, and bpd resolves it to \
                     where it is stored"
                )));
            }
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, which is not a python scope or \
                     a value in one, so nothing in it is a place a data \
                     breakpoint can watch"
                )));
            }
            None => return Err(stale(reference)),
        };
        let Some((root, rest)) = path.split_first() else {
            return Ok((
                frame,
                Target::Variable {
                    scope,
                    name: name.to_string(),
                    path: Vec::new(),
                },
            ));
        };
        let Step::Attribute(root) = root else {
            unreachable!("the first step into a scope is one of its names, and was {root}")
        };
        let path = rest.iter().map(hop_of).collect::<Result<_, _>>()?;
        Ok((
            frame,
            Target::Variable {
                scope,
                name: root.clone(),
                path,
            },
        ))
    }

    /// the data breakpoints to set, replacing the last set
    fn set_data_breakpoints(&mut self, message: &Incoming) -> Answered {
        let requested = message.arguments["breakpoints"]
            .as_array()
            .ok_or("a `setDataBreakpoints` request arrived with no `breakpoints`")?;
        let mut wanted: Vec<DataBreakpoint> = Vec::with_capacity(requested.len());
        for requested in requested {
            if !requested["hitCondition"].is_null() {
                return Err(Aborted::Refuse(HIT_CONDITION.to_string()));
            }
            let place = requested["dataId"]
                .as_str()
                .ok_or("a data breakpoint arrived with no `dataId`")?;
            let access = match requested["accessType"].as_str() {
                None | Some("write") => WatchAccess::Write,
                Some("read") => WatchAccess::Read,
                Some("readWrite") => WatchAccess::ReadWrite,
                Some(other) => {
                    return Err(Aborted::Refuse(format!(
                        "`{other}` is not an access type DAP defines, which are \
                         `read`, `write` and `readWrite`"
                    )));
                }
            };
            let condition = requested["condition"].as_str().map(ToString::to_string);
            // the id of the one asked for before, when it is asked for again
            // unchanged: a client sends the whole list on every change, and the
            // breakpoint it did not touch is the same breakpoint, hits and all
            let kept = self
                .data
                .iter()
                .find(|old| {
                    old.place == place
                        && old.access == access
                        && old.condition == condition
                        && !wanted.iter().any(|new| new.id == old.id)
                })
                .map(|old| old.id);
            let id = kept.unwrap_or_else(|| self.breakpoints.mint());
            let mut breakpoint = DataBreakpoint::on(id, place).accessing(access);
            breakpoint.condition = condition;
            wanted.push(breakpoint);
        }

        let resolved = if self.session.is_none() {
            wanted
                .iter()
                .map(DataBreakpoint::without_a_program)
                .collect()
        } else {
            match self.ask(Request::SetDataBreakpoints {
                breakpoints: wanted.clone(),
            })? {
                Response::DataBreakpointsResolved { resolved } => resolved,
                other => unreachable!("a data breakpoint set was answered with {other:?}"),
            }
        };
        let answers: Vec<serde_json::Value> = wanted
            .iter()
            .map(|breakpoint| {
                let found = resolved
                    .iter()
                    .find(|entry| entry.id == breakpoint.id)
                    .unwrap_or_else(|| {
                        unreachable!(
                            "data breakpoint {} was set and the agent said nothing about it",
                            breakpoint.id
                        )
                    });
                rendered_watch(found)
            })
            .collect();
        self.data = wanted;
        self.respond(message, Some(serde_json::json!({ "breakpoints": answers })))?;
        Ok(())
    }

    /// the places a `goto` could move a held thread to
    ///
    /// a target is minted for the location the client asked about, and only when
    /// that location is in the file a held thread is **executing**. the file
    /// check is the whole value of this request: `goto` carries a target rather
    /// than a line precisely because a line number means nothing on its own, and
    /// cpython would take the same number against whatever file the frame
    /// happens to be running
    ///
    /// offering a target is not a claim that the move will happen. whether a
    /// line can be reached from where the frame is is answered when the move is
    /// made, by cpython or by bpd where cpython would take a move it should not —
    /// and the label says so rather than implying the list has been checked
    fn goto_targets(&mut self, message: &Incoming) -> Answered {
        let file = message.arguments["source"]["path"].as_str().ok_or(
            "a `gotoTargets` request has no `source.path`, and a line means \
             nothing without the file it is in",
        )?;
        let file = PathBuf::from(file);
        let line = message.arguments["line"]
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
            .ok_or("a `gotoTargets` request arrived with no line")?;

        let mut targets = Vec::new();
        for stop in self.announced.clone() {
            let Some(frame) = self.executing_frame(stop.stop)? else {
                continue;
            };
            if !same_file(&file, &frame.file) {
                continue;
            }
            let id = self.handles.add(Handle::Goto {
                frame: frame.id,
                line,
            });
            targets.push(serde_json::json!({
                "id": id,
                "label": format!(
                    "line {line} of `{}`, which stop {} is executing — whether \
                     the frame can be moved there is answered when the move is \
                     made",
                    frame.name(),
                    stop.stop,
                ),
                "line": line,
            }));
        }

        self.respond(message, Some(serde_json::json!({ "targets": targets })))?;
        Ok(())
    }

    /// move a held thread's executing frame to a target minted for it
    fn goto(&mut self, message: &Incoming) -> Answered {
        let target = message.arguments["targetId"]
            .as_i64()
            .ok_or("a `goto` request arrived with no `targetId`")?;
        let stop = self.stop_of(message)?;

        let (frame, line) = match self.handles.get(target) {
            Some(Handle::Goto { frame, line }) => (*frame, *line),
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{target} names {other:?}, not a place to move to. a target \
                     comes from `gotoTargets`"
                )));
            }
            None => return Err(stale(target)),
        };
        // a target is minted against one frame of one stop. using it on another
        // thread would move a frame the client did not look at
        if frame.stop != stop {
            return Err(Aborted::Refuse(format!(
                "{target} was minted for stop {}, and this `goto` names the \
                 thread stop {stop} is holding. a target is a place in one \
                 frame — ask `gotoTargets` again for this thread",
                frame.stop
            )));
        }

        let jumped = match self.ask(Request::SetNextStatement { frame, line })? {
            Response::Jumped(jumped) => jumped,
            other => unreachable!("a jump was answered with {other:?}"),
        };
        self.respond(message, None)?;
        self.moved(stop, &jumped, "goto")
    }

    /// which of bpd's own events this client reads
    ///
    /// bpd narrates what it noticed on the console — the locals a jump bound to
    /// `None`, the breakpoints a destination line will not fire as it begins —
    /// because for most clients that is the only channel those facts have. The
    /// same facts also go out as data on `bpd/moved`, and a client that reads
    /// them there and *also* shows the narration shows everything twice.
    ///
    /// so a client says what it reads and bpd stops saying it in prose. it is a
    /// request rather than a client capability in `initialize` because a client
    /// does not always own that message — an editor whose debug support builds
    /// `initialize` itself has nowhere to put a field, and can still send this.
    ///
    /// unknown names are kept rather than refused: they name events a later bpd
    /// may send, and refusing would make a client that is ahead unusable
    /// against a bpd that is behind
    fn understands(&mut self, message: &Incoming) -> Answered {
        let events = message.arguments["events"]
            .as_array()
            .ok_or("a `bpd/understands` request needs an `events` array")?;
        self.client.understands = events
            .iter()
            .filter_map(|event| event.as_str().map(str::to_owned))
            .collect();
        self.respond(message, None)
    }

    /// run a frame again, from a call its caller makes a second time
    ///
    /// DAP's own wording has this discard the frames above the one named. there
    /// is no mechanism for that — the refusal for a frame that is not the
    /// executing one says so — and what this does instead fits the protocol
    /// exactly: the response goes out, the thread runs, and a `stopped` event
    /// with reason `restart` says the frame is running again
    ///
    /// the two facts DAP has nowhere for go to the console, and neither is
    /// decoration. **the whole caller line runs again**, so a client that
    /// believed only the call had would be wrong about anything else on it; and
    /// the forced return really returns, so the names its line binds hold a value
    /// the program never computed until the restarted call finishes
    fn restart_frame(&mut self, message: &Incoming) -> Answered {
        let reference = message.arguments["frameId"]
            .as_i64()
            .ok_or("a `restartFrame` request arrived with no `frameId`")?;
        // either kind: a template frame is refused by the session, which names
        // the python frame underneath and why a synthesised frame has no
        // instruction pointer to move
        let frame = match self.handles.get(reference) {
            Some(Handle::Frame(frame) | Handle::TemplateFrame(frame)) => *frame,
            Some(other) => {
                return Err(Aborted::Refuse(format!(
                    "{reference} names {other:?}, not a frame"
                )));
            }
            None => return Err(stale(reference)),
        };

        // DAP's `restartFrame` has no field for this, and its `arguments` is an
        // object a client may put its own properties on — so the mode is
        // reachable here rather than being a gap that wants a `JUSTIFIED` entry.
        // absent, which is what every stock client sends, is the default
        let again = match message.arguments.get("again") {
            None => bpd_core::Again::Either,
            Some(named) => serde_json::from_value(named.clone()).map_err(|_| {
                Aborted::Refuse(format!(
                    "`again` was {named}, and it is one of `either`, `in_place` \
                     or `through_the_caller`"
                ))
            })?,
        };

        let stop = frame.stop;
        let restarted = match self.ask(Request::RestartFrame { frame, again })? {
            Response::Restarted(restarted) => restarted,
            other => unreachable!("a restart was answered with {other:?}"),
        };
        // **before responding**, because the two outcomes are not the same
        // answer. an `Unrestartable` comes back as `Refusal::NotRestartable` and
        // is an error response already; a `Restarted::Refused` — cpython would
        // not take any exit — used to fall through to the success response
        // below, so the one case where nothing at all happened was the one a
        // client was most likely to render as "it worked"
        if let bpd_core::Restarted::Refused { tried, error } = &restarted {
            return Err(Aborted::Refuse(format!(
                "cpython would not move the frame to an exit on any of the lines \
                 {tried:?}: {error}. none of the program's code ran, and the \
                 thread is still held where it was. {}",
                bpd_core::WHAT_READING_THE_BYTECODE_COSTS
            )));
        }
        self.respond(message, None)?;
        self.restarted(stop, &restarted)
    }

    /// tell the client what restarting a frame did
    fn restarted(&mut self, stop: u64, restarted: &bpd_core::Restarted) -> Answered {
        // built once and then either **said** or **carried**, never composed
        // twice. the sentence that no cleanup ran used to exist only on the
        // console path, so a client that opted into the event — the clients most
        // likely to act on it — was the one told least
        let notes = restarting_notes(restarted);

        if self.client.understands.contains(RESTARTING_EVENT) {
            self.event(
                RESTARTING_EVENT,
                &serde_json::json!({
                    "stop": stop,
                    "restarting": restarted,
                    "notes": notes,
                }),
            )?;
        } else {
            for note in notes {
                self.say(&format!("stop {stop}: {note}\n"))?;
            }
        }

        // a reset moved the frame with the thread still held, which is a `goto`
        // in every way a client cares about — and [`Self::moved`] says why the
        // event is not optional there: the response carries no position, so a
        // client that gets nothing else goes on showing the stack it read
        // before the move, pointing at the line the frame has just left. that
        // is the whole of "reset frame does nothing" as a person sees it
        //
        // the tags that let the thread go send nothing from here. where that
        // thread got to arrives as a stop of its own, and an event from here
        // would have the client re-read the stack while the program was running
        // past it
        if let bpd_core::Restarted::Reset(reset) = restarted {
            return self.reset_landed(stop, reset);
        }
        Ok(())
    }

    /// tell the client the frame is back at its first line
    ///
    /// the same shape as the `stopped` [`Self::moved`] sends, and for the same
    /// reason: it is the one announcement of a position that changed while the
    /// thread stayed exactly where it was. the stop is the one already on
    /// screen — this re-announces it rather than reporting a new one, which is
    /// what DAP's `restart` reason is for
    fn reset_landed(&mut self, stop: u64, reset: &bpd_core::Reset) -> Answered {
        let Some(held) = self.announced.iter().find(|held| held.stop == stop) else {
            // the stop ended under the restart, which means the thread ran on.
            // there is no position left to report and `announce` has already
            // said the stop is gone — the same case [`Self::moved`] handles
            return Ok(());
        };
        let thread = self.threads.of(held.thread);
        let description = format!(
            "`{}` is running again at {}:{}, in the frame it already had \
             rather than one a fresh call built. its caller was never touched, \
             so nothing else on the caller's line ran a second time",
            reset.frame.function, reset.frame.file, reset.frame.line
        );
        self.event(
            "stopped",
            &serde_json::json!({
                "reason": "restart",
                "description": description,
                "text": description,
                "threadId": thread,
                // the thread was never resumed, so nothing about the other
                // threads changed and this says what the first announcement of
                // this stop said
                "allThreadsStopped": self.worlds.get(&stop).copied().unwrap_or(false),
                "preserveFocusHint": false,
            }),
        )
    }

    /// the frame a stop's thread is **executing**, which is the only one that
    /// can move
    ///
    /// the topmost python frame rather than the topmost frame: a django template
    /// frame is synthesised above the `Node.render_annotated` frame that renders
    /// it, and the interpreter has no frame for it at all
    fn executing_frame(&mut self, stop: u64) -> Result<Option<bpd_core::Frame>, Aborted> {
        // two, because a template frame sits above the python frame that is
        // really running and a client may be looking at either
        let stack = match self.ask(Request::Stack { stop, top: Some(2) })? {
            Response::Stack(stack) => stack,
            other => unreachable!("a stack walk was answered with {other:?}"),
        };
        Ok(stack
            .frames
            .into_iter()
            .find(|frame| matches!(frame.kind, bpd_core::FrameKind::Python { .. })))
    }

    /// tell the client where a frame is now, and what the move did to it
    ///
    /// DAP answers a `goto` and a `restartFrame` with an empty response and then
    /// a `stopped` event, because the thread was never resumed and the client
    /// has to re-read the stack to see where it is
    ///
    /// the two facts that have nowhere to go in that event go to the console.
    /// neither is decoration: a breakpoint on the destination line does not fire
    /// as the program goes on, and a local that held nothing holds `None` now — a client
    /// that was not told would watch its own breakpoint be passed over
    fn moved(&mut self, stop: u64, jumped: &bpd_core::Jumped, reason: &str) -> Answered {
        let Some(thread) = self
            .announced
            .iter()
            .find(|held| held.stop == stop)
            .map(|held| self.threads.of(held.thread))
        else {
            // the stop ended while the jump was in flight, which means the
            // thread ran on. there is nothing left to report a position for, and
            // `announce` has already told the client the stop is gone
            return Ok(());
        };

        let description = match &jumped.outcome {
            bpd_core::Jump::Moved {
                from,
                bound_to_none,
                unannounced,
                discarding,
            } => {
                let narrate = !self.client.understands.contains(MOVED_EVENT);
                if narrate && !unannounced.is_empty() {
                    self.say(&format!(
                        "stop {stop}: breakpoint(s) {unannounced:?} are on line \
                         {} and will not fire as the program goes on from there — \
                         no line event is delivered for the instruction a jump \
                         lands on. they are still set, and fire when the program \
                         next comes to that line, which can be before the \
                         statement is over when it is split over lines or is a \
                         `with`\n",
                        jumped.at.line
                    ))?;
                }
                if narrate && !bound_to_none.is_empty() {
                    self.say(&format!(
                        "stop {stop}: {bound_to_none:?} held nothing before the \
                         move and hold `None` now — cpython binds every unbound \
                         local of a frame as part of a jump\n"
                    ))?;
                }
                if narrate && let Some(told) = bpd_core::discarding_told(discarding) {
                    self.say(&format!("stop {stop}: {told}\n"))?;
                }
                format!(
                    "moved from line {from} to {}. the lines between were not \
                     executed, and neither was the cleanup of any block the move \
                     left",
                    jumped.at
                )
            }
            bpd_core::Jump::Refused { wanted, error } => {
                if !self.client.understands.contains(MOVED_EVENT) {
                    self.say(&format!(
                        "stop {stop}: cpython refused the move to line {wanted} — \
                         {error}\n"
                    ))?;
                }
                format!("still at {}: {error}", jumped.at)
            }
        };

        // the same facts as data, for a client that can act on them
        //
        // the console lines above stay, and that is an addition rather than
        // duplication left in by accident: they are what a client which has
        // never heard of this event still shows a person, and every front end
        // other than one taught this is such a client. both are written from the
        // same values in the same function, so neither can drift from the other
        //
        // a custom **event** rather than a request a client would have to send:
        // these are things bpd noticed while doing what it was asked, and a fact
        // that has to be asked for is a fact a client which does not ask never
        // learns. `jumped` is serialised whole rather than picked apart, so a
        // reader gets `bound_to_none` and `unannounced` under `moved`, or
        // `wanted` and cpython's own `error` under `refused`, without this
        // having to know which. the name is namespaced for the reason
        // `bpd/facts` is
        self.event(
            MOVED_EVENT,
            &serde_json::json!({
                "stop": stop,
                "threadId": thread,
                "jumped": jumped,
            }),
        )?;

        self.event(
            "stopped",
            &serde_json::json!({
                "reason": reason,
                "description": description,
                "text": description,
                "threadId": thread,
                // what this stop was announced with. the thread was never
                // resumed, so nothing about the other threads changed — and a
                // second event saying otherwise would contradict the first
                "allThreadsStopped": self.worlds.get(&stop).copied().unwrap_or(false),
                "preserveFocusHint": false,
            }),
        )
    }

    fn exception_info(&mut self, message: &Incoming) -> Answered {
        let stop = self.stop_of(message)?;
        let reason = self
            .reasons
            .get(&stop)
            .ok_or_else(|| Aborted::Refuse(format!("nothing is recorded about stop {stop}")))?
            .clone();

        let (error, mode, description) = match &reason {
            StopReason::Raised { error, .. } => (error, "always", "raised here".to_string()),
            StopReason::Uncaught { error, .. } => (
                error,
                "unhandled",
                "leaving the program's outermost frame".to_string(),
            ),
            StopReason::EvaluationFailed {
                breakpoint,
                part,
                expression,
                error,
                ..
            } => (
                error,
                "always",
                format!("the {part} `{expression}` of breakpoint {breakpoint} raised"),
            ),
            StopReason::CatchFailed {
                catchpoint,
                part,
                expression,
                event,
                error,
                ..
            } => (
                error,
                "always",
                format!(
                    "the {part} `{expression}` of catchpoint {catchpoint} raised, deciding `{event}`"
                ),
            ),
            other => {
                return Err(Aborted::Refuse(format!(
                    "that thread did not stop for an exception — it stopped for \
                     {other:?}"
                )));
            }
        };

        let mut traceback = String::new();
        for frame in &error.traceback {
            use std::fmt::Write as _;
            writeln!(
                traceback,
                "  File \"{}\", line {}, in {}",
                frame.file, frame.line, frame.function
            )
            .expect("writing to a string cannot fail");
        }

        self.respond(
            message,
            Some(serde_json::json!({
                "exceptionId": error.kind,
                "description": format!("{error} — {description}"),
                "breakMode": mode,
                "details": {
                    "message": error.message,
                    "typeName": error.kind,
                    "stackTrace": traceback,
                },
            })),
        )?;
        Ok(())
    }

    // ---- what the program did ------------------------------------------

    fn report(&mut self, running: Running) -> Answered {
        // the client ended the session, and the thread that reads it ends the
        // program and says `terminated` while this one may be looking at it. the
        // end this look found is that one: it is not how the program exited, and
        // the client is not told a second time. whether a look was under way is
        // chance, and what is reported cannot turn on it
        if self.stopping.load(Ordering::Relaxed)
            && matches!(running, Running::Exited { .. } | Running::Ended { .. })
        {
            self.exited = true;
            return Ok(());
        }

        let rebound = match &running {
            Running::Stopped { rebound, .. }
            | Running::Exited { rebound, .. }
            | Running::Ended { rebound }
            | Running::Finishing { rebound, .. }
            | Running::StillRunning { rebound, .. } => rebound.clone(),
        };
        self.rebound(&rebound)?;

        match running {
            // only a wait that carried a deadline can be answered with this,
            // and this adapter never sends one — see `coverage::reach_of`
            // the slice passed and the program is running. it is not a stop and
            // nothing is said about it: the client's `continue` was answered
            // before the wait began, so there is nothing outstanding for a
            // timeout to be the answer to. the loop goes round and waits again
            //
            // what is held is looked at all the same: this connection may not
            // be the session's only front end, and a stop another one ended, or
            // one it read off the connection, is in what the session holds and
            // in no answer to this wait
            Running::StillRunning { .. } | Running::Stopped { .. } => self.announce(),
            Running::Exited { status, output, .. } => {
                self.exited = true;
                self.program_exit = Some(status);
                // said **before** the exit rather than after it, because it is
                // about everything that follows: a client reads `exited` as the
                // end of the program's output, and a line arriving after one it
                // was not warned about is a line it will attribute to a run that
                // had already finished
                if output == Forwarded::StillHeldOpen {
                    // what bpd waited for and did not get, rather than the
                    // reason it did not get it. end-of-file needs every write
                    // end of the pipe closed, and a child that outlived the
                    // program is what usually holds one — but bpd did not watch
                    // the descriptor and naming a cause it did not see would be
                    // the invention this whole line exists to avoid
                    self.say(
                        "the program has exited and its output is still being written: \
                         bpd waited for the stream it wrote to and it did not end, \
                         which is what a child outliving the program looks like. \
                         anything after this line was written by whatever still holds \
                         that stream, and not by the program that just ended\n",
                    )?;
                }
                self.event(
                    "exited",
                    &serde_json::json!({ "exitCode": exit_code(status) }),
                )?;
                self.event("terminated", &serde_json::json!({}))
            }
            // `terminated` and **no `exited`**, which is the protocol saying
            // exactly what is true. DAP's `exited` event carries an `exitCode`
            // and there is none: bpd did not start this process, is not its
            // parent, and never learns what it exited with. sending the event
            // with a zero in it would be the adapter inventing the one field it
            // is for
            Running::Ended { .. } => {
                self.exited = true;
                self.say(
                    "the program is over. bpd did not start that process and is not its \
                     parent, so what it exited with is not bpd's to read — there is no \
                     exit code to report\n",
                )?;
                self.event("terminated", &serde_json::json!({}))
            }
            Running::Finishing { threads, .. } => {
                self.say(&format!(
                    "the program has run to its end with {} thread(s) still held: {threads:?}. \
                     the interpreter finalizes by joining its non-daemon threads and a held \
                     one cannot be joined, so the process is sitting there until they are \
                     resumed\n",
                    threads.len()
                ))?;
                self.announce()
            }
        }
    }

    /// tell the client about every stop it has not been told about
    ///
    /// a stop holds one thread and the others keep running, so a second thread
    /// can stop while a first is held — and it arrives on the connection rather
    /// than as the answer to anything
    ///
    /// and about every stop that ended without this client asking. another front
    /// end can be driving the same session, and a client that was not told
    /// would go on showing a thread as stopped that is running
    fn announce(&mut self) -> Answered {
        self.announce_after(&[])
    }

    /// [`Self::announce`], after a request of this client's own ended `asked`
    ///
    /// DAP says a `continued` is not sent for what a client's own request
    /// implied, and these are those
    ///
    /// nothing before the client has finished configuring. the program is
    /// looked at while it does, and what it is held at then is where it
    /// started: a client told of that would show a stop nobody asked for in a
    /// program it is about to let run. [`Self::begin`] announces what is due
    fn announce_after(&mut self, asked: &[u64]) -> Answered {
        if !self.begun {
            return Ok(());
        }
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        let elsewhere = session.elsewhere();
        let held = session.held();

        // a stop that is no longer held is one whose thread has run on. every
        // reference minted at it names a frame that has moved, so the numbers
        // stop resolving here rather than being answered about a different
        // program
        let let_go: Vec<Stop> = self
            .announced
            .iter()
            .filter(|known| !held.iter().any(|stop| stop.stop == known.stop))
            .cloned()
            .collect();
        let ended: Vec<u64> = let_go.iter().map(|stop| stop.stop).collect();
        self.handles.forget(&ended);
        for stop in &ended {
            self.reasons.remove(stop);
            self.worlds.remove(stop);
        }

        let fresh: Vec<Stop> = held
            .iter()
            .filter(|stop| !self.announced.iter().any(|known| known.stop == stop.stop))
            .cloned()
            .collect();
        self.announced = held;

        for stop in let_go {
            if asked.contains(&stop.stop) {
                continue;
            }
            let thread = self.threads.of(stop.thread);
            self.event(
                "continued",
                &serde_json::json!({
                    "threadId": thread,
                    // a thread nothing holds is running, so with nothing held
                    // every one of them is
                    "allThreadsContinued": self.announced.is_empty(),
                }),
            )?;
        }

        for stop in fresh {
            self.reasons.insert(stop.stop, stop.reason.clone());

            // a breakpoint's own policy decides for the stops it makes, and the
            // session's `stopTheWorld` for every other stop
            let all = match &stop.reason {
                StopReason::Breakpoint { breakpoints, .. }
                | StopReason::AttributeAccess { breakpoints, .. } => {
                    self.breakpoints.holds_everything(breakpoints)
                }
                StopReason::Caught { catchpoints, .. } => {
                    self.catch_holds_everything(catchpoints) || self.configuration().stop_the_world
                }
                _ => self.configuration().stop_the_world,
            };
            let whole_program = if all {
                let settle = self.configuration().settle();
                // asked without announcing anything on the way back: this is
                // the announcement, and one inside it would tell another front
                // end the client knows of a stop it has not been sent yet
                let answered = self.put(Request::StopTheWorld {
                    stop: stop.stop,
                    settle,
                })?;
                match answered {
                    Ok(Response::WorldStopped(stopped)) => {
                        self.say_what_runs_on(stop.stop, &stopped.native)?;
                        stopped.native.is_empty()
                    }
                    Ok(other) => unreachable!("stopping the world was answered with {other:?}"),
                    // another front end can have let the thread go since the
                    // stop was read. the stop was made, and the client is told
                    // of it and at the next look of its end
                    Err(error) => {
                        self.say(&format!(
                            "stop {}: the rest of the program was not held: {}\n",
                            stop.stop,
                            describe(error.as_ref())
                        ))?;
                        false
                    }
                }
            } else {
                false
            };

            self.worlds.insert(stop.stop, whole_program);

            for holding in &stop.holding {
                self.say(&format!(
                    "stop {}: this thread holds {holding}\n",
                    stop.stop
                ))?;
            }
            // before the `stopped` event, so a client that reacts to it by
            // reading the stack has already been told the restart it was
            // promised is not coming. DAP has no field on `stopped` for this,
            // and the console is where the restart itself was narrated
            if let Some(taken_off) = &stop.taken_off {
                self.say(&format!("stop {}: {taken_off}\n", stop.stop))?;
            }

            let thread = self.threads.of(stop.thread);
            self.event(
                "stopped",
                &stopped_body(&stop.reason, thread, whole_program),
            )?;
        }

        // after the stops, so that one made and then moved by the other front
        // end is announced before it is said to have moved
        for done in elsewhere {
            self.done_elsewhere(done)?;
        }
        if let Some(session) = self.session.as_mut() {
            session.announced(&self.announced);
        }
        Ok(())
    }

    /// tell the client what another front end did to a stop it was told about
    ///
    /// the same events this adapter sends when its own client asks, because the
    /// client is wrong in the same way until it hears: it was told where a
    /// frame is and what a stop holds, and neither is so any more. a stop that
    /// has ended since says nothing, having been reported as ended
    fn done_elsewhere(&mut self, done: Elsewhere) -> Answered {
        match done {
            Elsewhere::Jumped { stop, jumped } => self.moved(stop, &jumped, "goto"),
            Elsewhere::Restarted { stop, restarted } => self.restarted(stop, &restarted),
            Elsewhere::WorldStopped { stop, stopped } => {
                self.say_what_runs_on(stop, &stopped.native)?;
                let whole_program = stopped.native.is_empty();
                let Some(held) = self.announced.iter().find(|held| held.stop == stop) else {
                    return Ok(());
                };
                let thread = self.threads.of(held.thread);
                let body = stopped_body(&held.reason, thread, whole_program);
                self.worlds.insert(stop, whole_program);
                self.event("stopped", &body)
            }
            // a variables view is what the client read before the write, and
            // `invalidated` is DAP's way of saying so. a client that did not
            // say it reads one has no other, and reads the values again when
            // it next asks
            Elsewhere::Wrote { stop } => self.invalidated(stop, &["variables"]),
            // the refused request can have been any of those about the thread,
            // and the frames of one whose `stackTrace` was refused are not shown
            // at all
            Elsewhere::Free { stop } => self.invalidated(stop, &["stacks", "variables"]),
        }
    }

    /// have the client read `areas` of the thread `stop` holds again
    fn invalidated(&mut self, stop: u64, areas: &[&str]) -> Answered {
        let held = self.announced.iter().find(|held| held.stop == stop);
        let Some(held) = held.filter(|_| self.client.invalidated) else {
            return Ok(());
        };
        let thread = self.threads.of(held.thread);
        self.event(
            "invalidated",
            &serde_json::json!({ "areas": areas, "threadId": thread }),
        )
    }

    /// name the threads a whole-program stop could not hold, if there are any
    fn say_what_runs_on(&self, stop: u64, native: &[u64]) -> Answered {
        if native.is_empty() {
            return Ok(());
        }
        self.say(&format!(
            "stop {stop}: {} thread(s) could not be held and are still running — \
             they are parked in a C call, where there is no monitoring event \
             to hold one at: {native:?}\n",
            native.len(),
        ))
    }

    /// a breakpoint as the client is told it, and its policy carried to the
    /// line it is told the breakpoint moved to
    fn told(&mut self, resolved: &Resolved, requested: &SourceBreakpoint) -> serde_json::Value {
        let body = rendered_breakpoint(resolved, requested);
        if let Some(line) = body["line"]
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
            && line != requested.line
        {
            self.breakpoints
                .moved(&requested.file, requested.line, line);
        }
        body
    }

    /// say what loading a file changed about the breakpoint set
    fn rebound(&mut self, rebound: &[Resolved]) -> Answered {
        for resolved in rebound {
            // a data breakpoint whose dict was freed, said when it happened.
            // the ids are one counter, so an id is one kind or the other
            if self.data.iter().any(|watched| watched.id == resolved.id) {
                self.event(
                    "breakpoint",
                    &serde_json::json!({ "reason": "changed", "breakpoint": rendered_watch(resolved) }),
                )?;
                continue;
            }
            let requested = self.breakpoints.requested(resolved.id);
            let Some(requested) = requested else {
                continue;
            };
            let body = self.told(resolved, &requested);
            self.event(
                "breakpoint",
                &serde_json::json!({ "reason": "changed", "breakpoint": body }),
            )?;
        }
        Ok(())
    }

    // ---- the plumbing ---------------------------------------------------

    /// ask the session for something, and tell the client what came of it
    ///
    /// a request answered on one thread can arrive with another thread's stop
    /// behind it. saying nothing about that one would leave a client believing a
    /// thread is running that is not
    fn ask(&mut self, request: Request) -> Result<Response, Aborted> {
        self.dispatched(request)?.map_err(|error| failed(&error))
    }

    /// whether what the session failed with is the program being over
    fn program_is_over(&self, error: &Failed) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.program_is_over(error))
    }

    /// [`Self::ask`], keeping a failure as the session gave it
    ///
    /// for a request whose answer depends on what the failure was
    fn dispatched(&mut self, request: Request) -> Result<Result<Response, Failed>, Aborted> {
        let about = request.stop();
        let answered = match self.put(request)? {
            Ok(answered) => answered,
            Err(error) => return Ok(Err(error)),
        };
        // what this request ended is what its own answer says it let go, and
        // never what is no longer held: another front end can end a stop
        // between any two looks at what is, and the client is owed that one
        let let_go: Vec<u64> = match &answered {
            Response::Resumed { threads } => self
                .announced
                .iter()
                .filter(|stop| threads.contains(&stop.thread))
                .map(|stop| stop.stop)
                .collect(),
            Response::Restarted(
                bpd_core::Restarted::Arranged(_)
                | bpd_core::Restarted::Unwinding(_)
                | bpd_core::Restarted::Retrying(_),
            ) => about.into_iter().collect(),
            _ => Vec::new(),
        };
        // `begun` rather than `configured`: the requests that arm the held
        // configuration are asked *between* the two, with the entry stop
        // already held, and announcing it there would tell a client that asked
        // for its program to run that it is stopped at the first statement.
        // [`Self::announce_after`] holds to that for every look
        self.announce_after(&let_go)?;
        Ok(Ok(answered))
    }

    /// ask the session for something, and say nothing of what else came of it
    ///
    /// the request is addressed before it is sent, and the rule for what to
    /// address it to is [`bpd_core::Addressed::of`] — in the core, because both
    /// front ends have to apply it. a request that is about a stop goes to the
    /// session that stop was reported from, and one that is about the program
    /// names none, which is the only session this connection serves
    fn put(&mut self, request: Request) -> Result<Result<Response, Failed>, Aborted> {
        let mut events = Events::new(
            &self.output,
            self.client.understands.contains(RECOMPOSITION_EVENT),
        );
        let held = self
            .session
            .as_ref()
            .map(|session| session.held())
            .unwrap_or_default();
        let answered = self
            .session
            .as_mut()
            .ok_or(
                "nothing has been launched yet, so there is no program to ask. \
                 the configuration phase is the exception and does not come \
                 through here: breakpoints, exception filters and the \
                 recomposition watch set before a program exists are held and \
                 armed when one starts",
            )?
            .dispatch(Addressed::of(request, &held), &mut events);
        let joined = events.finish().map_err(Aborted::Wire)?;
        self.tell_the_client_to_start(&joined)?;
        Ok(answered)
    }

    /// whether a debugged child could be delivered on this connection at all
    ///
    /// asked **before** anything forks, because that is the only moment at which
    /// refusing costs nothing. a child that has already opened a session is a
    /// held process, and a client that cannot be told to take it up would leave
    /// it held for ever — so both halves are checked here and neither is
    /// discovered later
    fn can_debug_children(&self) -> Result<(), Aborted> {
        if !self.client.start_debugging {
            return Err(Aborted::Refuse(
                "`debugChildren` needs the client to support the `startDebugging` \
                 reverse request, and this one did not say it does in \
                 `initialize`. a debugged child **stops** — a fork at the line \
                 that forked, and one that was `exec`'d at its own startup — and \
                 DAP's only way to hand a second program to a client is to ask \
                 it to start a second session, so bpd would have a held process \
                 nothing could reach. take `debugChildren` out and the child is \
                 reported and left running undebugged, which is what bpd does \
                 without it"
                    .to_string(),
            ));
        }
        match self.transport {
            Transport::Listening { .. } => Ok(()),
            Transport::Stdio => Err(Aborted::Refuse(
                "`debugChildren` needs this adapter to be reachable by a second \
                 connection, and it is speaking on the pipes it was spawned \
                 with. the second session `startDebugging` asks for would be \
                 another `bpd dap` process, with an engine of its own that this \
                 debuggee is not in. run `bpd dap --listen <PORT>` and connect \
                 to it instead — the same listener serves the child's session"
                    .to_string(),
            )),
            // bpd dialled its client because the client could not reach a port
            // bpd binds, and a second connection would be no different
            Transport::Dialled => Err(Aborted::Refuse(
                "`debugChildren` needs this adapter to be reachable by a second \
                 connection, and it reached its client by connecting out with \
                 `--connect`: it listens on nothing, so the second session \
                 `startDebugging` asks for has nowhere to connect to. a client \
                 that can reach the machine bpd runs on can use \
                 `bpd dap --listen <PORT>` instead, whose listener serves the \
                 child's session"
                    .to_string(),
            )),
        }
    }

    /// ask the client to start a session for each debuggee that joined
    ///
    /// the standard `startDebugging` reverse request, and **not** debugpy's
    /// `debugpyAttach` event: that predates the spec having an answer, and this
    /// is the answer the spec has
    ///
    /// the configuration it carries is what the client hands back on its
    /// `attach`. it names the session and how to reach this adapter, because the
    /// second session has to arrive at **this** process — a client that started
    /// a fresh adapter would start a fresh engine, which does not hold the child
    fn tell_the_client_to_start(&mut self, joined: &[SessionId]) -> Answered {
        for session in joined {
            let Transport::Listening {
                host,
                port,
                header,
                token,
            } = &self.transport
            else {
                // `debugChildren` is refused unless a second session can arrive,
                // so a debuggee that joined without one is a session the engine
                // produced that nothing asked for
                unreachable!(
                    "{session} joined this debuggee and nothing can reach this \
                     adapter, so nothing asked for it"
                );
            };
            // written out of the configuration this connection was launched
            // with, so the child's session carries the same settings its
            // parent's does — the same `stopTheWorld`, the same value bounds,
            // and the same `debugChildren`, which is what makes a fork of a
            // fork debugged as well. the exception rules and suspend policies
            // are the ones held now rather than the launch's: a request since
            // may have replaced them, and a policy follows a breakpoint bpd
            // moved, which no request said
            let mut configuration = self.configuration().clone();
            configuration.exception_classes = Some(self.exceptions.classes.clone());
            configuration.catchpoints = Some(self.catchpoints.0.clone());
            configuration.suspend_policies = Some(
                self.breakpoints
                    .policies
                    .iter()
                    .map(|((path, line), suspend)| crate::SuspendPolicy {
                        path: path.clone(),
                        line: *line,
                        suspend: *suspend,
                    })
                    .collect(),
            );
            configuration.attribute_breakpoints = Some(self.breakpoints.attributes.clone());
            let mut configuration = serde_json::to_value(&configuration)
                .expect("a launch configuration is json and serialises");
            let extra = serde_json::json!({
                "name": format!("bpd: forked child ({session})"),
                "type": "bpd",
                "request": "attach",
                // the handle rather than the number: the same spelling every
                // front end shows a session by and the MCP adapter takes, so a
                // client that hands this session to an agent hands it the
                // name that agent's calls would carry
                SESSION_FIELD: session.handle(),
                // how to reach this adapter. one listener and one token for
                // every session of a debuggee: the connection being asked for
                // is asked for by an adapter this client is already
                // authenticated to, and a token per child would be a second
                // lifetime to get wrong for no boundary it does not already have
                "bpdConnect": {
                    "host": host,
                    "port": port,
                    "header": header,
                    "token": token,
                },
            });
            for (key, value) in extra
                .as_object()
                .expect("the object above is an object")
                .clone()
            {
                configuration[key] = value;
            }
            self.output
                .lock()
                .expect(WRITING)
                .request(
                    "startDebugging",
                    &serde_json::json!({ "request": "attach", "configuration": configuration }),
                )
                .map_err(Aborted::Wire)?;
            self.say(&format!(
                "{session} joined, a child of this program held until it is \
                 resumed, and this adapter asked the client to start a debug \
                 session for it\n"
            ))?;
        }
        Ok(())
    }

    fn stored(&mut self, stop: u64, value: &Value) -> i64 {
        if expandable(value) {
            self.handles.add(Handle::Stored {
                stop,
                value: value.clone(),
            })
        } else {
            0
        }
    }

    /// the stop of the thread a request names
    fn stop_of(&self, message: &Incoming) -> Result<u64, Aborted> {
        let thread = message.arguments["threadId"]
            .as_i64()
            .ok_or("that request names no thread, and every one of these is about one")?;
        let python = self.threads.python(thread).ok_or_else(|| {
            Aborted::Refuse(format!("thread {thread} is not one bpd has reported"))
        })?;
        self.announced
            .iter()
            .find(|stop| stop.thread == python)
            .map(|stop| stop.stop)
            .ok_or_else(|| {
                Aborted::Refuse(format!(
                    "thread {thread} is not held. a stop holds one thread and \
                     leaves the rest running, so a thread bpd never stopped is \
                     one it cannot be asked about"
                ))
            })
    }

    fn configuration(&self) -> &Configuration {
        self.configuration
            .as_ref()
            .expect("nothing reads the configuration before a launch has stored one")
    }

    fn respond(&self, message: &Incoming, body: Option<serde_json::Value>) -> Answered {
        self.output
            .lock()
            .expect(WRITING)
            .respond(message, body)
            .map_err(Aborted::Wire)
    }

    fn refuse(&self, message: &Incoming, reason: &str) -> Result<(), crate::wire::Error> {
        self.output.lock().expect(WRITING).refuse(message, reason)
    }

    /// answer everything the client sent that this session will not get to
    ///
    /// the session is over — the client disconnected, the client vanished, or
    /// the program ended — and what is in the queue is what it sent before that
    /// and has not heard back about. each one is refused, with why, rather than
    /// left to be completed by the connection closing: a client cannot tell
    /// those two apart, and the second one is what "the connection to the debug
    /// adapter closed unexpectedly" is made of
    ///
    /// a write that fails is dropped and not raised. the only thing left to
    /// tell about a connection that has gone is the connection that has gone,
    /// and turning it into an error would report a failure to nobody while
    /// changing what `serve` returns
    fn refuse_what_is_left(&mut self, commands: &Receiver<Incoming>) {
        // what was set aside for a reverse request first, then what is still in
        // the channel: the same order they would have been answered in
        let left: Vec<Incoming> = std::mem::take(&mut self.deferred)
            .into_iter()
            .chain(commands.try_iter())
            .collect();
        for message in left {
            // a response is the client answering **this adapter**, and there is
            // nothing to refuse about one. the only reverse request that is
            // waited for is taken off this channel by the launch that sent it,
            // so anything here is an answer to a `startDebugging` — which needs
            // no reply and never did
            if message.kind != "request" {
                continue;
            }
            drop(self.refuse(
                &message,
                "the debug session ended before bpd got to this. it was \
                 received and not acted on, which is a different thing from \
                 bpd never having heard it — a `disconnect` is answered by the \
                 thread that reads the client rather than by the one holding \
                 the program, so it overtakes whatever is already queued, and \
                 a refused `launch` leaves a session that never began",
            ));
        }
    }

    fn event(&self, event: &str, body: &serde_json::Value) -> Answered {
        self.output
            .lock()
            .expect(WRITING)
            .event(event, body)
            .map_err(Aborted::Wire)
    }

    fn say(&self, text: &str) -> Answered {
        self.event(
            "output",
            &serde_json::json!({ "category": "console", "output": text }),
        )
    }

    /// let one held thread go, or all of them
    ///
    /// what belonged to the stops that ended is forgotten by [`Self::announce`],
    /// which every ask goes through — a stop can also end without anything here
    /// resuming it, and one rule covers both
    fn resume(&mut self, which: Which) -> Answered {
        match self.ask(Request::Resume { which })? {
            Response::Resumed { .. } => {}
            other => unreachable!("a resume was answered with {other:?}"),
        }
        Ok(())
    }

    /// deal with something that went wrong while nothing was waiting for an
    /// answer
    ///
    /// there is no request to refuse, so a refusal becomes an `output` event —
    /// and a connection that failed ends the session, because there is nothing
    /// left to say it on
    fn finish(&self, outcome: Answered) -> Result<(), crate::wire::Error> {
        match outcome {
            Ok(()) => Ok(()),
            Err(Aborted::Wire(error)) => Err(error),
            Err(Aborted::Refuse(reason)) => match self.say(&format!("bpd: {reason}\n")) {
                Ok(()) => Ok(()),
                Err(Aborted::Wire(error)) => Err(error),
                Err(Aborted::Refuse(reason)) => {
                    unreachable!("saying something cannot be refused, and was: {reason}")
                }
            },
        }
    }
}

/// what the client said it could do, in `initialize`
///
/// **client** capabilities rather than the adapter's, which is why they are
/// recorded rather than advertised, and both are the same shape of thing: each
/// is a thing bpd can only offer if the client can be asked for something. so
/// each is checked at `launch`, before anything has started — the alternative
/// to refusing there is discovering it when a child is already held, or when a
/// session is already waiting for an agent nobody was asked to start
#[derive(Debug, Default, Clone)]
struct ClientCan {
    /// `supportsStartDebuggingRequest` — a session for a debugged child
    start_debugging: bool,
    /// `supportsRunInTerminalRequest` — a command line, in a terminal it owns
    run_in_terminal: bool,
    /// `supportsInvalidatedEvent` — being told that values it has read are
    /// stale, which is what a write by another front end makes them
    invalidated: bool,
    /// the custom events this client says it reads, from `bpd/understands`
    ///
    /// empty until a client says otherwise, which is every client that has
    /// never heard of the request — so the default is the narration, and being
    /// quiet is the thing that has to be asked for
    understands: BTreeSet<String>,
}

/// the event carrying what a jump really did
///
/// named once, because the narration it replaces is switched off by a client
/// naming it back in `bpd/understands` — two spellings of it would mean a client
/// that asked for quiet and did not get it
///
const MOVED_EVENT: &str = "bpd/moved";

/// the event carrying what restarting a frame really did
///
/// separate from [`MOVED_EVENT`] because it is the opposite claim. a jump says
/// where a frame **is**; this says a frame has **gone** and a call is about to
/// be made again, and a client that rendered one as the other would draw a
/// stack that no longer exists
///
/// **this** name is what switches the restart's narration off, and it has to be
/// the same name both ways round: gating the console text on one and the event
/// on the other left a client that had named `bpd/moved` and not this one with
/// neither
const RESTARTING_EVENT: &str = "bpd/restarting";

/// the event carrying a trace record the ui runtime wrote
///
/// the third custom event, and the first that can arrive at any moment: a
/// record is written while the program runs, and nothing is asking. gated the
/// way [`RESTARTING_EVENT`] is — a client that named it here reads the record as
/// data and is not narrated at, and one that never heard of it is shown a
/// sentence per scope run on the console. the name switches the narration off,
/// so it is one name both ways round
const RECOMPOSITION_EVENT: &str = "bpd/recomposition";

/// what the console says when the recomposition stream goes on
///
/// on the console, because a stream with a price is a thing a person who left it
/// on needs reminding of — and because the console is where the records land
/// for a client that never named the event
const WATCHING: &str = "bpd is forwarding every trace record the ui runtime writes: as a \
     `bpd/recomposition` event to a client that named it in `bpd/understands`, and as a \
     console line per scope run otherwise\n";

/// everything about a restart that neither the response nor a `stopped` event
/// has a field for
///
/// the facts come from [`bpd_core::Restarting::told`], which MCP renders from
/// too — a claim about the program's state worded two ways is a claim somebody
/// trusts two ways. what is added here is DAP's own: a refusal has no `stopped`
/// event to follow it, so the console has to say the thread is still held
fn restarting_notes(restarted: &bpd_core::Restarted) -> Vec<String> {
    match restarted {
        bpd_core::Restarted::Arranged(restarting) => restarting.told(),
        bpd_core::Restarted::Unwinding(unwinding) => unwinding.told(),
        bpd_core::Restarted::Retrying(retrying) => retrying.told(),
        bpd_core::Restarted::Reset(reset) => {
            let mut said = reset.told();
            // DAP's own half. the `stopped` event behind this is the stop
            // already on screen announced a second time, because the frame it
            // is showing has moved — it is not a new stop and the program has
            // not run on between the two
            said.push(
                "the `stopped` event that follows is this same stop again, sent \
                 because the frame moved under it: the thread was never let go, \
                 so no second stop is coming"
                    .to_string(),
            );
            said
        }
        bpd_core::Restarted::Refused { tried, error } => vec![
            format!(
                "the restart was refused and none of the program's code ran — \
                 cpython would not move the frame to an exit on any of the \
                 lines \
                 {tried:?}: {error}. the thread is still held where it was"
            ),
            bpd_core::WHAT_READING_THE_BYTECODE_COSTS.to_string(),
        ],
    }
}

/// what a handler returns: nothing, or the reason it got no further
type Answered = Result<(), Aborted>;

/// why a handler stopped
///
/// the two are not the same thing and are not treated as one. a refusal is an
/// answer the client receives; a connection that failed is the end of the
/// session, and pretending it was a refusal would mean trying to write the
/// refusal down the connection that has just gone
#[derive(Debug)]
enum Aborted {
    /// the request is refused, and this is what the client is told
    Refuse(String),
    /// the client's connection failed
    Wire(crate::wire::Error),
}

impl From<crate::wire::Error> for Aborted {
    fn from(error: crate::wire::Error) -> Self {
        Self::Wire(error)
    }
}

impl From<String> for Aborted {
    fn from(reason: String) -> Self {
        Self::Refuse(reason)
    }
}

impl From<&str> for Aborted {
    fn from(reason: &str) -> Self {
        Self::Refuse(reason.to_string())
    }
}

/// a session failure, as the reason a request is refused
fn failed(error: &Failed) -> Aborted {
    Aborted::Refuse(describe(error.as_ref()))
}

fn stale(reference: i64) -> Aborted {
    Aborted::Refuse(format!(
        "{reference} is not a reference bpd is holding. a reference belongs \
             to one stop, and the thread it named has run on since — ask for \
             the stack again"
    ))
}

/// whether a path the client named and a frame's `co_filename` are one file
///
/// resolved before they are compared, because a client sends the path its editor
/// opened and the interpreter reports the path it imported — the same file
/// reached two ways. when a path cannot be resolved the spellings are compared
/// instead, which is a narrower claim and the only one left: a `co_filename`
/// like `<string>` names no file on disk, and a file that has been deleted since
/// it was imported names nothing either
///
/// a comparison that says no costs a target that would have worked. a
/// comparison that says yes wrongly costs a frame moved against another file's
/// line numbers, which cpython would accept, so this errs the first way
fn same_file(client: &Path, frame: &str) -> bool {
    let frame = Path::new(frame);
    match (client.canonicalize(), frame.canonicalize()) {
        (Ok(client), Ok(frame)) => client == frame,
        _ => client == frame,
    }
}

/// a forked child, and what its frames are when a restart was in them
fn forked(reason: &StopReason) -> (&'static str, String, Vec<u32>) {
    let StopReason::Forked {
        parent,
        file,
        line,
        restarting,
    } = reason
    else {
        unreachable!("only a forked child is described here, and this is {reason:?}")
    };
    let its_frames = restarting.as_ref().map_or_else(String::new, |function| {
        format!(
            ". its parent was part way through restarting `{function}`, and so is this: \
             let it go and it lands there. until then the frames below are where the \
             restart sent them, not where the program was"
        )
    });
    (
        "entry",
        format!(
            "this process was forked from {parent} and is held at {file}:{line}, the \
             line that forked. it has run nothing of its own{its_frames}"
        ),
        Vec::new(),
    )
}

/// what a stop turns into on the wire: a reason, a description, and the
/// breakpoints that decided it
fn stopped_for(reason: &StopReason) -> (&'static str, String, Vec<u32>) {
    match reason {
        StopReason::Entry => (
            "entry",
            "held before the program's first statement".to_string(),
            Vec::new(),
        ),
        StopReason::Breakpoint {
            breakpoints,
            file,
            line,
        } => (
            "breakpoint",
            format!(
                "breakpoint {breakpoints:?} at {}",
                bpd_core::place(file, *line)
            ),
            breakpoints.clone(),
        ),
        StopReason::Stepped { kind, file, line } => (
            "step",
            format!("{kind} landed at {}", bpd_core::place(file, *line)),
            Vec::new(),
        ),
        StopReason::Paused { file, line } => (
            "pause",
            format!(
                "held at {} — the first thread to reach a line",
                bpd_core::place(file, *line)
            ),
            Vec::new(),
        ),
        StopReason::Raised { .. } | StopReason::Uncaught { .. } => excepted(reason),
        // DAP has no reason of its own for it, and `entry` is what it is:
        // nothing of this process has run. that it is a **different process**
        // from the one the client launched is what the description is for — a
        // client showing only the reason would show a second entry stop with
        // nothing saying where it came from
        StopReason::Forked { .. } => forked(reason),
        // `entry` for the reason a fork is: nothing of this process has run.
        // there is no location on it at all, and inventing one out of the
        // startup machinery it is held in would be a line nobody can act on
        StopReason::Started { parent } => (
            "entry",
            format!(
                "this process was started by {parent} and is held at \
                 interpreter startup, before its program has been compiled. it \
                 has run nothing of its own"
            ),
            Vec::new(),
        ),
        // the three a restart can land on, together because they are one
        // question — see [`restarting`]
        StopReason::Restarted { .. }
        | StopReason::FrameReset(_)
        | StopReason::RestartAbandoned { .. } => restarting(reason),
        StopReason::EvaluationFailed {
            breakpoint,
            part,
            expression,
            file,
            line,
            error,
        } => (
            "exception",
            format!(
                "the {part} `{expression}` of breakpoint {breakpoint} raised {error} \
                 at {file}:{line}. the program is held rather than resumed: an \
                 expression that raised has not said `false`"
            ),
            Vec::new(),
        ),
        StopReason::Caught { .. } | StopReason::CatchFailed { .. } => caught(reason),
        // DAP's own reason. the stop is made after the write, in the frame
        // that made it, so where the thread is held is the instruction after
        // the store and each write says the line it was made on
        StopReason::DataBreakpoint {
            breakpoints,
            writes,
            file,
            line,
        } => (
            "data breakpoint",
            format!(
                "{} — held at {}, after the write",
                writes.iter().map(said_of).collect::<Vec<_>>().join("; "),
                bpd_core::place(file, *line)
            ),
            breakpoints.clone(),
        ),
        // a source breakpoint of the client's, so the reason is a breakpoint's.
        // the thread is held part way through the line, before the access, and
        // the description is where that and the attribute are said
        StopReason::AttributeAccess {
            breakpoints,
            accessed,
            file,
            line,
        } => (
            "breakpoint",
            format!(
                "{} — held at {}",
                used(accessed),
                bpd_core::place(file, *line)
            ),
            breakpoints.clone(),
        ),
        // `StopReason` is `#[non_exhaustive]`: a reason this adapter has not
        // been taught is reported as itself rather than as one it knows
        other => ("pause", format!("{other:?}"), Vec::new()),
    }
}

/// a `stopped` event's body, for a stop of `reason` on the client's `thread`
fn stopped_body(reason: &StopReason, thread: i64, whole_program: bool) -> serde_json::Value {
    let (said, description, breakpoints) = stopped_for(reason);
    let mut body = serde_json::json!({
        "reason": said,
        "description": description,
        "text": description,
        "threadId": thread,
        "allThreadsStopped": whole_program,
        "hitBreakpointIds": breakpoints,
        "preserveFocusHint": false,
    });
    if let Some(catchpoints) = catchpoints_of(reason) {
        body[CATCHPOINTS_FIELD] = serde_json::json!(catchpoints);
    }
    if let StopReason::Raised {
        rule: Some(rule), ..
    }
    | StopReason::Uncaught {
        rule: Some(rule), ..
    } = reason
    {
        body[EXCEPTION_CLASS_FIELD] = serde_json::json!(rule);
    }
    if let StopReason::DataBreakpoint { writes, .. } = reason {
        body[WRITES_FIELD] = writes.iter().map(rendered_write).collect();
    }
    body
}

/// the field of a `stopped` event with each write a data breakpoint's stop was
/// made for
///
/// the `description` says the same in a sentence, for a client that shows only
/// that. one that draws the old value beside the new, or goes to the line of
/// the write, needs them apart, and DAP has no field for either. MCP carries
/// the writes whole in the stop's reason
const WRITES_FIELD: &str = "bpdWrites";

/// the field of a `dataBreakpointInfo` answer with what was asked about, the
/// way python writes it: `config.timeout`
///
/// the `description` says which dict the place is in, which is exact and is not
/// what a person called it. a client that asked by `variablesReference` cannot
/// write this itself, because the steps it opened do not say which are
/// attributes and which are entries
const DATA_NAME_FIELD: &str = "bpdName";

/// the field of a `stopped` event naming the catchpoints that made it
///
/// `hitBreakpointIds` is DAP's field for this and cannot carry them: a
/// catchpoint's ids are numbered apart from the breakpoints', so an id there
/// would name whichever breakpoint has the same number. MCP carries the same
/// ids in the stop's reason
const CATCHPOINTS_FIELD: &str = "bpdCatchpoints";

/// the field of a `stopped` event naming the class rule that made an exception
/// stop, by the name it was set with
///
/// absent for a stop a filter made. a client that holds settings per rule —
/// conditions, a log message, a suspend policy of its own — applies that rule's
/// to the stop rather than the filter's, and DAP has no field for it: the
/// rules come in through `bpd/setExceptionClasses` and the launch's
/// `exceptionClasses`, keyed by class, and `exceptionOptions` too. MCP carries
/// it as `rule` in the stop's reason
const EXCEPTION_CLASS_FIELD: &str = "bpdExceptionClass";

/// the catchpoints a stop was made by, when a catchpoint made it
///
/// every one that matched the event for a catch, and the one whose expression
/// raised for a stop that says so
fn catchpoints_of(reason: &StopReason) -> Option<Vec<u32>> {
    match reason {
        StopReason::Caught { catchpoints, .. } => Some(catchpoints.clone()),
        StopReason::CatchFailed { catchpoint, .. } => Some(vec![*catchpoint]),
        _ => None,
    }
}

/// what a client is told about an exception stop: where it was raised, or
/// where it is leaving the program
///
/// the rule that made it is not in the description: it is a field of its own
/// on the event, `bpdExceptionClass`, for a client to act on
fn excepted(reason: &StopReason) -> (&'static str, String, Vec<u32>) {
    let description = match reason {
        StopReason::Raised {
            error, file, line, ..
        } => format!("{error} raised at {}", bpd_core::place(file, *line)),
        StopReason::Uncaught {
            error, file, line, ..
        } => format!(
            "{error} is leaving the program at {}",
            bpd_core::place(file, *line)
        ),
        other => unreachable!("`excepted` is only handed an exception stop, and got {other:?}"),
    };
    ("exception", description, Vec::new())
}

/// what a client is told about a stop a catchpoint made
///
/// `catchpoint` rather than `breakpoint`, which a client reads as a place in
/// source with `hitBreakpointIds` naming it — a catchpoint has neither, and its
/// ids are numbered apart from the breakpoints', so naming them there would
/// name whichever breakpoint has the same number. `exception` for the one whose
/// expression raised, for the reason a breakpoint's is: `exceptionInfo` is how
/// a client reads what it raised
fn caught(reason: &StopReason) -> (&'static str, String, Vec<u32>) {
    match reason {
        StopReason::Caught {
            catchpoints,
            event,
            arguments,
            file,
            line,
        } => {
            let arguments: Vec<String> = arguments.iter().map(summary).collect();
            (
                "catchpoint",
                format!(
                    "catchpoint {catchpoints:?} caught `{event}({})` at {}, before it \
                     happened",
                    arguments.join(", "),
                    bpd_core::caught_at(file.as_deref(), *line)
                ),
                Vec::new(),
            )
        }
        StopReason::CatchFailed {
            catchpoint,
            part,
            expression,
            event,
            file,
            line,
            error,
        } => (
            "exception",
            format!(
                "the {part} `{expression}` of catchpoint {catchpoint} raised {error} \
                 deciding `{event}` at {}. the program is held rather than resumed: \
                 an expression that raised has not said `false`",
                bpd_core::caught_at(file.as_deref(), *line)
            ),
            Vec::new(),
        ),
        other => unreachable!("`caught` is only handed a catch stop, and got {other:?}"),
    }
}

/// a catchpoint's answer, as `bpd/setCatchpoints` gives it
///
/// the resolution as the core has it, with a `verified` and a `message` beside
/// it in the words a DAP breakpoint would use: `pending` for one that waits for
/// a program, `failed` for one that is refused for good
fn rendered_catchpoint(resolved: &bpd_core::CatchResolved) -> serde_json::Value {
    let mut answer = serde_json::to_value(resolved).expect("a resolution always encodes");
    answer["verified"] = matches!(
        resolved.arming,
        bpd_core::Arming::Armed { .. } | bpd_core::Arming::Unchecked { .. }
    )
    .into();
    answer["message"] = resolved.arming.to_string().into();
    if let bpd_core::Arming::Refused { reason } = &resolved.arming {
        answer["reason"] = (if reason.will_arm_later() {
            "pending"
        } else {
            "failed"
        })
        .into();
    }
    answer
}

/// what a client is told about a stop a restart landed on
///
/// three reasons rather than one, because a restart has three endings and a
/// client that rendered them alike would say something false about two of them:
/// the call was made again, the frame it already had is running again, or the
/// frame went and never came back
///
/// split out of [`stopped_for`] to keep that table readable rather than because
/// these are a different kind of thing. it takes the whole [`StopReason`] and
/// not the fields of one, so the arms stay where the variants are matched
fn restarting(reason: &StopReason) -> (&'static str, String, Vec<u32>) {
    match reason {
        // DAP's own reason for a `restartFrame` landing, which is what this
        // really is: the frame is running again, from the top, with the locals
        // the call bound
        StopReason::Restarted {
            function,
            file,
            line,
        } => (
            "restart",
            format!(
                "`{function}` is running again at {file}:{line}, in a frame the \
                 caller's call built. nothing of it has run and every local it \
                 has is one this call bound"
            ),
            Vec::new(),
        ),
        // `restart` for the reason above it is: DAP has one word for "a
        // `restartFrame` landed" and this is one landing. what the description
        // has to carry is which frame it landed in — this is the frame the
        // program already had, sent back to its first line once the frames
        // above it returned, so anything holding it still holds it
        //
        // without an arm of its own this fell through to the `other` catch-all
        // of [`stopped_for`] and reached a person as `pause` with a rust
        // `Debug` dump for a description
        StopReason::FrameReset(reset) => (
            "restart",
            format!(
                "`{}` is running again at {}:{}, in the frame it already had \
                 rather than one a fresh call built — the frames above it were \
                 forced out to get here, and they are gone rather than \
                 suspended{}",
                reset.frame.function,
                reset.frame.file,
                reset.frame.line,
                reset
                    .changed()
                    .iter()
                    .fold(String::new(), |said, changed| said + ". " + changed)
            ),
            Vec::new(),
        ),
        // deliberately **not** `restart`: a client that rendered it as one
        // would say a frame is running again when it returned and did not come
        // back. there is no DAP reason for "the debugger could not finish", and
        // the description is the only place the fact can go
        StopReason::RestartAbandoned {
            function,
            wanted,
            file,
            line,
            why,
        } => (
            "pause",
            format!(
                "the restart of `{function}` could not be finished: {why}. the \
                 thread is held at {}{}",
                bpd_core::place(file, *line),
                // a frame run again where it stands was never going to its caller
                if matches!(
                    why,
                    bpd_core::Abandoned::AnotherToolRaised { .. }
                        | bpd_core::Abandoned::AnotherToolMovedAFrame { .. }
                ) {
                    String::new()
                } else {
                    format!(
                        ", and line {wanted} of the caller is where the restart was \
                         going"
                    )
                }
            ),
            Vec::new(),
        ),
        other => unreachable!("{other:?} is not a stop a restart landed on"),
    }
}

/// how a resolved breakpoint is reported back
fn rendered_breakpoint(resolved: &Resolved, requested: &SourceBreakpoint) -> serde_json::Value {
    let mut body = rendered_binding(resolved, requested);
    // a waiting breakpoint is `verified` — it really did bind — so without this
    // an editor shows a solid red dot on a line the interpreter is not watching,
    // and the user waits at it. DAP's `message` is the field for exactly this
    if let Some(after) = resolved.waiting_for {
        let saying = format!(
            "this is bound and not armed yet: it is watched only once breakpoint \
             {after} has been hit"
        );
        body["message"] = match body["message"].as_str() {
            Some(already) => format!("{already}. {saying}").into(),
            None => saying.into(),
        };
    }
    body
}

/// the same, before the arming is added to it
fn rendered_binding(resolved: &Resolved, requested: &SourceBreakpoint) -> serde_json::Value {
    match &resolved.binding {
        Binding::Bound { line, sites, .. } => {
            let mut body = serde_json::json!({
                "id": resolved.id,
                "verified": true,
                "line": line,
                "source": source_of(&requested.file.display().to_string()),
            });
            if *line != requested.line {
                body["message"] = format!(
                    "line {} is not executable, so this moved to line {line}, which is",
                    requested.line
                )
                .into();
            } else if sites.len() > 1 {
                // one source line can belong to several code objects — a `def`
                // line is in the class body and is the method's first line — and
                // every one of them is armed
                body["message"] = format!("armed in {} code objects", sites.len()).into();
            }
            body
        }
        Binding::BoundInTemplate { line, nodes, .. } => {
            let mut body = serde_json::json!({
                "id": resolved.id,
                "verified": true,
                "line": line,
                "source": source_of(&requested.file.display().to_string()),
            });
            if *line != requested.line {
                body["message"] = format!(
                    "line {} renders no django node, so this moved to line \
                     {line}, which does",
                    requested.line
                )
                .into();
            } else if nodes.len() > 1 {
                body["message"] = format!("armed on {} django nodes", nodes.len()).into();
            }
            body
        }
        Binding::Unbound { reason } => serde_json::json!({
            "id": resolved.id,
            "verified": false,
            "line": requested.line,
            "source": source_of(&requested.file.display().to_string()),
            "message": reason.to_string(),
            // a file that is not imported yet binds when it is, and everything
            // else will not bind at all. the distinction is the core's, and it
            // is **asked** rather than reproduced here: matching the variant this
            // adapter happened to know about once made every unbound `.by`
            // breakpoint `failed`, beside a message of its own saying it would
            // bind on import
            "reason": if reason.will_bind_later() { "pending" } else { "failed" },
        }),
        Binding::WatchingAttribute {
            names,
            class,
            line,
            access,
            ..
        } => serde_json::json!({
            "id": resolved.id,
            "verified": true,
            "line": line,
            "source": source_of(&requested.file.display().to_string()),
            "message": watching_attribute(names, class, *access),
        }),
        Binding::Watching { .. } => unreachable!(
            "breakpoint {} is a source breakpoint, and only a data breakpoint is \
             answered as watching a place",
            resolved.id
        ),
    }
}

/// what a breakpoint on an attribute's use stops for
fn watching_attribute(names: &[String], class: &str, access: WatchAccess) -> String {
    let names: Vec<String> = names
        .iter()
        .map(|name| format!("`{class}.{name}`"))
        .collect();
    format!(
        "stops before a {access} of {}, and not on this line",
        names.join(" or ")
    )
}

/// a data breakpoint as the client is told it
fn rendered_watch(resolved: &Resolved) -> serde_json::Value {
    match &resolved.binding {
        Binding::Watching { place, .. } => serde_json::json!({
            "id": resolved.id,
            "verified": true,
            "message": format!("watching {place} for a write"),
        }),
        Binding::Unbound { reason } => serde_json::json!({
            "id": resolved.id,
            "verified": false,
            "message": reason.to_string(),
            "reason": if reason.will_bind_later() { "pending" } else { "failed" },
        }),
        other => unreachable!(
            "data breakpoint {} is answered as watching a place or as unbound, and \
             was answered {other:?}",
            resolved.id
        ),
    }
}

/// one use of an attribute, as the sentence a `stopped` event carries
fn used(accessed: &Accessed) -> String {
    let mut said = accessed.to_string();
    if let Some(value) = accessed.found.value() {
        said = format!("{said}: {}", summary(value));
    }
    if let Some(value) = &accessed.storing {
        said = format!("{said}. the value being assigned is {}", summary(value));
    }
    said
}

/// one write, as the sentence a `stopped` event carries
fn said_of(write: &Written) -> String {
    let held = |held: &Kept| match held {
        Kept::Absent => "nothing".to_string(),
        Kept::Value { value } => summary(value),
    };
    format!(
        "{} {} by `{}` at {}: {} before, {} after",
        write.place,
        write.change,
        write.function,
        bpd_core::place(&write.file, write.line),
        held(&write.before),
        held(&write.after),
    )
}

/// one write, as [`WRITES_FIELD`] carries it
///
/// `dataId` is the place's, which a client set the breakpoint with. `before` is
/// null for a key the write added and `after` for one it removed
fn rendered_write(write: &Written) -> serde_json::Value {
    let held = |held: &Kept| match held {
        Kept::Absent => serde_json::Value::Null,
        Kept::Value { value } => serde_json::json!({
            "value": summary(value),
            "type": value.kind,
        }),
    };
    serde_json::json!({
        "dataId": write.place.id,
        "change": write.change,
        "before": held(&write.before),
        "after": held(&write.after),
        "source": located_source_of(&write.file, write.line, None),
        "line": write.line,
        "function": write.function,
    })
}

/// one step of a variables path, as a data breakpoint's target carries it
///
/// a dict's value goes by its key, never by its position — see
/// [`bpd_core::Hop`]
fn hop_of(step: &Step) -> Result<Hop, Aborted> {
    let position = |index: usize| {
        u32::try_from(index).map_err(|_| {
            Aborted::from("a position past four billion is not one a data breakpoint can name")
        })
    };
    Ok(match step {
        Step::Attribute(name) => Hop::Attribute(name.clone()),
        Step::Item(index) => Hop::Item(position(*index)?),
        Step::Key(index) => Hop::Key(position(*index)?),
        Step::Entry(key) => Hop::Value(key.clone()),
        Step::Value(index) => {
            return Err(Aborted::Refuse(format!(
                "the path goes through `[{index}]`, the value of a mapping's entry \
                 whose key is not a `str` shown in full, and that entry has only \
                 its position to go by. a dict's order moves when an entry is \
                 taken out and put back, so what is at {index} now need not be \
                 what was shown there. name it with an expression instead"
            )));
        }
    })
}

/// the value a path into a scope names, in a read of that scope
///
/// the path was recorded against an earlier read, and the read is a new one:
/// a name the scope no longer holds, or a step that no longer lands, is said
/// rather than answered about whatever is there now
fn opened<'v>(
    read: &'v bpd_core::Variables,
    frame: FrameId,
    scope: Scope,
    name: &Step,
    rest: &[Step],
) -> Result<&'v Value, Aborted> {
    let Step::Attribute(name) = name else {
        unreachable!("the first step into a scope is one of its names, and was {name}")
    };
    let entry = read
        .entries
        .iter()
        .find(|entry| entry.name == *name)
        .ok_or_else(|| {
            Aborted::Refuse(format!(
                "the {scope} scope of {frame} no longer holds `{name}`. the \
                 value was read again to open it and the program has \
                 changed since — every thread but the held one keeps \
                 running"
            ))
        })?;
    crate::handles::walk(&entry.value, rest).map_err(|lost| Aborted::Refuse(lost.to_string()))
}

/// what a scope read covers to list what is at `path` in it
///
/// only the name being opened, and objects only down to the level being
/// listed: what a line shows of an object is its type or its `__repr__`, never
/// what it holds. measured before this, opening `p` at a module level stop read
/// the whole namespace again, `__builtins__` and all, and the byte budget left
/// `p.a` reading `[… 2 more]`
fn selecting(path: &[Step]) -> Result<Selection, Aborted> {
    Ok(Selection {
        names: path.first().map(|first| {
            let Step::Attribute(name) = first else {
                unreachable!("the first step into a scope is one of its names, and was {first}")
            };
            vec![name.clone()]
        }),
        objects: Some(
            u32::try_from(path.len()).map_err(|_| {
                Aborted::from("a value cannot be expanded four billion levels down")
            })?,
        ),
    })
}

/// the line that says what a read left out, among the variables it listed
fn left_out(omitted: &bpd_core::Omitted) -> serde_json::Value {
    serde_json::json!({
        "name": "(left out)",
        "value": omitted.to_string(),
        "variablesReference": 0,
    })
}

/// give a top-level variable its name as its `evaluateName`, when that name
/// is one python reads back as the same key
///
/// only for a name the caller knows the frame resolves to this variable, and
/// only an ascii identifier that is not a keyword. a module's namespace can
/// hold any string as a key, and python normalises an identifier with NFKC as
/// it reads one, so a name outside ascii could be read as another key. a value
/// inside one is given none: bpd reads it out of the object's storage, and an
/// expression like `items[0]` or `shape.name` asks the object, which can answer
/// with something else
fn named_for_evaluation(variable: &mut serde_json::Value) {
    let Some(name) = variable["name"].as_str() else {
        return;
    };
    if is_a_plain_name(name) {
        variable["evaluateName"] = serde_json::Value::String(name.to_string());
    }
}

/// an ascii python identifier that is not a keyword
fn is_a_plain_name(name: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
        "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
        "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return",
        "try", "while", "with", "yield",
    ];
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && characters.all(|rest| rest == '_' || rest.is_ascii_alphanumeric())
        && !KEYWORDS.contains(&name)
}

/// one DAP variable
fn variable(name: &str, value: &Value, reference: i64) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "value": summary(value),
        "type": value.kind,
        "variablesReference": reference,
    })
}

/// a DAP source for a `co_filename`
///
/// a path is only claimed when the name is one. `<string>`, `<stdin>` and
/// `<frozen importlib._bootstrap>` are real names for code that did not come
/// from the filesystem, and handing one to a client as a path makes it look for
/// a file that is not there
fn source_of(file: &str) -> serde_json::Value {
    let path = Path::new(file);
    if path.is_absolute() {
        let name = path.file_name().map_or_else(
            || file.to_string(),
            |name| name.to_string_lossy().to_string(),
        );
        serde_json::json!({ "name": name, "path": file })
    } else {
        serde_json::json!({ "name": file })
    }
}

/// a DAP source for a frame's file, saying so when a source map placed it
///
/// `origin` is DAP's own field for exactly this — its example is "inlined
/// content from source map" — and it is where a frame reported as `.by` says
/// where the interpreter really is. that location is not shown by default in
/// any client and it is one line of the same object away, which is what a user
/// who does not believe the debugger needs
///
/// there is no match on the mapping here. one sentence says it, it is written
/// in the core, and both front ends read the same one — two adapters wording it
/// themselves is two descriptions of one fact
fn mapped_source_of(file: &str, mapping: Option<&bpd_core::Mapping>) -> serde_json::Value {
    let mut source = source_of(file);
    if let Some(mapping) = mapping {
        source["origin"] = serde_json::Value::String(mapping.to_string());
    }
    source
}

/// a DAP source for a frame at `line` of `file`
///
/// a frame at no line — line `0`, see [`bpd_core::NO_LINE`] — keeps the file's
/// **name** and gives up its **path**. DAP's rule is that a frame's `line` is 0
/// only when it has no source to be a line of, and a client handed a path opens
/// the file and puts the frame at its top: measured in the IDE as
/// `_LazyFrom.__getattr__ main.by:0`. the name still says which file the code
/// is in, and `origin` says why there is no line
fn located_source_of(
    file: &str,
    line: u32,
    mapping: Option<&bpd_core::Mapping>,
) -> serde_json::Value {
    let mut source = mapped_source_of(file, mapping);
    if line == 0 {
        if let Some(fields) = source.as_object_mut() {
            fields.remove("path");
        }
        source["origin"] = serde_json::Value::String(bpd_core::NO_LINE.to_string());
        source["presentationHint"] = serde_json::Value::String("deemphasize".to_string());
    }
    source
}

/// the files a `bpd/replaceCode` named, in the order it named them
///
/// `files` or `file`, and one of them is required. the list is what this grew
/// into — a basedpython build staged again can change several modules together
/// and they go at once or not at all — while the single one is what every
/// client already speaking this sends
///
/// an empty list is refused rather than answered: it asks for nothing to
/// change, and a replacement that changed nothing because it was asked to is
/// indistinguishable in the answer from one that changed nothing because
/// nothing needed it
fn files_to_replace(arguments: &serde_json::Value) -> Result<Vec<PathBuf>, Aborted> {
    let files: Vec<PathBuf> = match (arguments.get("files"), arguments.get("file")) {
        (Some(serde_json::Value::Array(named)), _) => {
            let mut files = Vec::with_capacity(named.len());
            for one in named {
                let Some(path) = one.as_str() else {
                    return Err(Aborted::Refuse(format!(
                        "`files` is a list of paths on the debuggee's own filesystem, \
                             and one of them was {one}"
                    )));
                };
                files.push(PathBuf::from(path));
            }
            files
        }
        (_, Some(serde_json::Value::String(file))) => {
            vec![PathBuf::from(file)]
        }
        _ => {
            return Err(Aborted::Refuse(
                "a `bpd/replaceCode` needs `files`, the paths of the files whose code \
                     to replace on the debuggee's own filesystem — or `file` for one"
                    .to_string(),
            ));
        }
    };
    if files.is_empty() {
        return Err(Aborted::Refuse(
            "a `bpd/replaceCode` named no files. an empty list asks for nothing to change, \
             which is not something a replacement can answer"
                .to_string(),
        ));
    }
    Ok(files)
}

/// the program's own stdout and stderr, as the client sees them
///
/// a `stderr` line is categorised as one so a client shows it as the program
/// failing rather than as something it printed. neither is bpd's own voice, and
/// nothing is added to either
struct Console {
    output: Output,
}

impl ProgramOutput for Console {
    fn wrote(&self, stream: Stream, text: &str) {
        let category = match stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        };
        // there is nothing to do about a client that has gone: this is a
        // forwarding thread, and the session it would report to is the one that
        // is not there
        let written = self.output.lock().expect(WRITING).event(
            "output",
            &serde_json::json!({ "category": category, "output": text }),
        );
        drop(written);
    }
}

/// what the program said while it ran
///
/// a logpoint's record and a pause's acknowledgement are not answers to
/// anything, so they become `output` events. a write that fails is kept and
/// raised when the dispatch that produced it returns, because a `Reporting`
/// method has nowhere to return one
struct Events<'a> {
    output: &'a Output,
    failed: Option<crate::wire::Error>,
    /// the sessions that joined the debuggee while this was the sink
    ///
    /// not written from here. a `startDebugging` is a request rather than an
    /// event, and one written in the middle of answering something else would
    /// interleave with the answer the adapter is part way through — so it is
    /// collected and sent by the caller, which is the one place that knows the
    /// answer is finished
    joined: Vec<SessionId>,
    /// whether the client named [`RECOMPOSITION_EVENT`] in `bpd/understands`
    ///
    /// copied in when the sink is made, because what a client understands is
    /// the adapter's to know and a record arrives while the adapter is inside a
    /// dispatch it cannot reach back out of
    records_as_data: bool,
}

impl<'a> Events<'a> {
    const fn new(output: &'a Output, records_as_data: bool) -> Self {
        Self {
            output,
            failed: None,
            joined: Vec::new(),
            records_as_data,
        }
    }

    fn finish(self) -> Result<Vec<SessionId>, crate::wire::Error> {
        match self.failed {
            Some(error) => Err(error),
            None => Ok(self.joined),
        }
    }

    fn emit(&mut self, body: &serde_json::Value) {
        self.send("output", body);
    }

    /// one event of any name, kept if it could not be written
    fn send(&mut self, event: &str, body: &serde_json::Value) {
        if self.failed.is_some() {
            return;
        }
        let written = self.output.lock().expect(WRITING).event(event, body);
        if let Err(error) = written {
            self.failed = Some(error);
        }
    }
}

impl Reporting for Events<'_> {
    /// a logpoint's message, and a catchpoint's, on `stdout`
    ///
    /// with no `source` and no `line` for a catchpoint's on a thread with no
    /// python frame, rather than ones that name somewhere it was not
    fn logged(&mut self, record: LogRecord) {
        let mut output = serde_json::json!({
            "category": "stdout",
            "output": format!("{}\n", record.message),
        });
        if let (Some(file), Some(line)) = (&record.file, record.line) {
            output["source"] = source_of(file);
            output["line"] = line.into();
        }
        self.emit(&output);
    }

    /// a catchpoint named an event bpd did not stop for
    ///
    /// on `important`, as a blind spot is: it is the one message that says a
    /// catchpoint's silence is not the event's absence
    fn missed(&mut self, missed: bpd_core::Missed) {
        self.emit(&serde_json::json!({
            "category": "important",
            "output": format!("{missed}\n"),
        }));
    }

    fn pausing(&mut self, running: Vec<u64>) {
        let text = if running.is_empty() {
            "a pause is armed and nothing is going to arrive: every thread is parked in a C \
             call, where there is no monitoring event to hold one at\n"
                .to_string()
        } else {
            format!(
                "a pause is armed. {} thread(s) were running python when it went on: \
                 {running:?}\n",
                running.len()
            )
        };
        self.emit(&serde_json::json!({ "category": "console", "output": text }));
    }

    /// the program started a child, on the `console` category
    ///
    /// `console` rather than `stdout`, because the program did not write this —
    /// bpd did. a client showing it among the program's own output would be
    /// putting words in the debuggee's mouth
    ///
    /// there is no `source` and no `line` on it, and that is deliberate: the
    /// audit hook runs on whatever thread made the child and reports what the
    /// program asked the operating system for, not where in the program it was
    /// asked. a location invented from the frame that happened to be running
    /// would be a location nobody can act on
    ///
    /// a child being taken up is said in one sentence — [`bpd_core::Spawn::brief`]
    /// — because the session that joins says the rest, and a client that
    /// takes children up sees this on every start of every child: measured in
    /// the IDE as two paragraphs on each reload of a django server
    fn spawned(&mut self, child: bpd_core::Spawn) {
        self.emit(&serde_json::json!({
            "category": "console",
            "output": format!("{}\n", child.brief()),
        }));
    }

    /// this interpreter hides a whole way of starting a child
    ///
    /// on `important` rather than `console`. DAP has a category for exactly
    /// this — something the user should see even with the console collapsed —
    /// and a client that filed it beside ordinary notices would let the one
    /// message that stops silence being evidence scroll past
    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        self.emit(&serde_json::json!({
            "category": "important",
            "output": format!("{blindspot}\n"),
        }));
    }

    /// a debugged fork opened a session of its own
    ///
    /// kept rather than written, and the caller turns each into a
    /// `startDebugging` reverse request — see the field
    fn attached(&mut self, session: SessionId) {
        self.joined.push(session);
    }

    /// the ui runtime wrote a trace record, and the client is watching
    ///
    /// as data to a client that named the event, and as a sentence on the
    /// console to one that did not — never both, because a client that reads
    /// the data and is also narrated at shows everything twice. only a **run**
    /// is narrated: a write and a frame are the ring's own bookkeeping, and a
    /// console line per state write would drown the one a person wanted
    ///
    /// what the agent's queue dropped before this record rides the event as
    /// `dropped_before`, and is said on the `important` category to a client
    /// shown sentences — whatever kind of record follows the gap, because the
    /// gap is the fact and a client never told of it reads the stream as whole
    fn recomposed(&mut self, recomposed: bpd_core::Recomposed) {
        if self.records_as_data {
            self.send(
                RECOMPOSITION_EVENT,
                &serde_json::to_value(&recomposed)
                    .expect("a forwarded record is built from types whose serde is derived"),
            );
            return;
        }
        if recomposed.dropped_before > 0 {
            self.emit(&serde_json::json!({
                "category": "important",
                "output": format!(
                    "{} trace record(s) the ui runtime wrote could not be handed \
                     on before the one that follows and are gone — the stream \
                     has a gap here\n",
                    recomposed.dropped_before
                ),
            }));
        }
        if matches!(recomposed.record, bpd_core::TraceRecord::Run { .. }) {
            self.emit(&serde_json::json!({
                "category": "console",
                "output": format!("{}\n", recomposed.record),
            }));
        }
    }

    /// a watched place was written and no thread was held for it
    ///
    /// on `important`, for the reason a blind spot is: a data breakpoint says
    /// what it saw by stopping, so this is the one message that keeps its
    /// silence from reading as a place nobody wrote
    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        self.emit(&serde_json::json!({
            "category": "important",
            "output": format!("{unheld}\n"),
        }));
    }
}

/// why a `hitCondition` is refused, on a breakpoint of either kind
const HIT_CONDITION: &str = "this client sent a `hitCondition`. DAP carries one as a string whose \
     meaning is a per-client convention — `>5`, `=5`, `%5` and a bare `5` \
     are read differently by different debuggers — so bpd does not \
     advertise the capability and will not guess which was meant";

/// what one DAP `setBreakpoints` asked for, for one line
struct Wanted {
    line: u32,
    condition: Option<String>,
    log: Option<String>,
    /// the file and line of the breakpoint this one waits for
    ///
    /// **not an id.** the adapter mints breakpoint ids and re-mints them on
    /// every `setBreakpoints` for that file, so an id a client read off an
    /// earlier response has already gone stale. a file and a line are what the
    /// client actually knows, and they are resolved to whatever id the
    /// predecessor holds *now*, when the request is built
    after: Option<(PathBuf, u32)>,
    /// which uses of the attribute the line declares it stops on, rather than on
    /// the line — DAP's `mode`
    access: Option<WatchAccess>,
    /// the column it was set at, which only tells two on one line apart
    column: Option<u32>,
}

/// the breakpoints each file last asked for
///
/// DAP replaces one file's breakpoints at a time and
/// [`Request::SetBreakpoints`] replaces the whole set, so this is where the
/// union lives. it holds what the *client* said and nothing about the program:
/// where a breakpoint bound, and whether it bound at all, is the core's answer
#[derive(Debug, Default)]
struct FileBreakpoints {
    by_file: BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    next: u32,
    /// the suspend policy of each location a client gave one, by the file and
    /// line it sets the breakpoint at
    ///
    /// apart from the breakpoints rather than on them, because they arrive
    /// apart: an IDE's DAP layer sends `setBreakpoints` itself, again whenever a
    /// file's set changes, and has no field for a policy. a location is what
    /// both requests name and what outlives a set sent again
    policies: BTreeMap<(PathBuf, u32), Suspend>,
    /// the breakpoints that are on an attribute's uses, by the place a client
    /// sets each at, for a client whose `setBreakpoints` cannot carry a `mode`
    attributes: Vec<crate::AttributeBreakpoint>,
    /// the column each breakpoint was set at, for those that named one
    columns: BTreeMap<u32, u32>,
    /// what a breakpoint no policy names holds: the whole program when
    /// `stopTheWorld` is on, its thread when it is off
    default: Suspend,
}

impl FileBreakpoints {
    /// a breakpoint id nothing else holds
    ///
    /// one counter for both kinds: DAP's `breakpoint` event names a breakpoint
    /// by id alone, so a data breakpoint and a source one must never share one
    const fn mint(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    /// replace one file's breakpoints, and return the file's new set
    fn replace(&mut self, file: &Path, wanted: &[Wanted]) -> Vec<SourceBreakpoint> {
        for replaced in self.by_file.remove(file).unwrap_or_default() {
            self.columns.remove(&replaced.id);
        }
        let mine: Vec<SourceBreakpoint> = wanted
            .iter()
            .map(|wanted| {
                let mut breakpoint =
                    SourceBreakpoint::at(self.mint(), file.to_path_buf(), wanted.line);
                breakpoint.condition.clone_from(&wanted.condition);
                breakpoint.log.clone_from(&wanted.log);
                breakpoint.after.clone_from(&None);
                breakpoint.access = wanted.access;
                if let Some(column) = wanted.column {
                    self.columns.insert(breakpoint.id, column);
                }
                breakpoint
            })
            .collect();
        self.by_file.insert(file.to_path_buf(), mine);

        // the `after` links are resolved **after** the insert, over the whole
        // union, because a breakpoint may wait for one in a file this call did
        // not touch — and because the ids of this file's own breakpoints only
        // exist once they have been minted above
        self.link(file, wanted);
        self.by_file
            .get(file)
            .unwrap_or_else(|| unreachable!("the file was just inserted"))
            .iter()
            .map(|breakpoint| self.policed(breakpoint))
            .collect()
    }

    /// whether an entry of [`Self::attributes`] is about this breakpoint
    fn is_at(&self, breakpoint: &SourceBreakpoint, attribute: &crate::AttributeBreakpoint) -> bool {
        breakpoint.file == attribute.path
            && breakpoint.line == attribute.line
            && self.columns.get(&breakpoint.id).copied() == attribute.column
    }

    /// the breakpoint an entry of [`Self::attributes`] is about now, if there is
    /// one
    fn on_the_uses(&self, attribute: &crate::AttributeBreakpoint) -> Option<u32> {
        self.by_file
            .get(&attribute.path)?
            .iter()
            .find(|breakpoint| self.is_at(breakpoint, attribute))
            .map(|breakpoint| breakpoint.id)
    }

    /// a breakpoint as it was asked for, holding what its location's policy says
    /// and on what its place says it is on
    ///
    /// a `mode` of its own is the client's word about that one breakpoint, so it
    /// decides over its place
    fn policed(&self, breakpoint: &SourceBreakpoint) -> SourceBreakpoint {
        let suspend = self
            .policies
            .get(&(breakpoint.file.clone(), breakpoint.line))
            .copied()
            .unwrap_or(self.default);
        let mut breakpoint = breakpoint.clone().suspending(suspend);
        breakpoint.access = breakpoint.access.or_else(|| {
            self.attributes
                .iter()
                .find(|attribute| self.is_at(&breakpoint, attribute))
                .map(|attribute| attribute.access)
        });
        breakpoint
    }

    /// the breakpoint set at a location now, if there is one
    fn at(&self, file: &Path, line: u32) -> Option<u32> {
        self.by_file
            .get(file)?
            .iter()
            .find(|breakpoint| breakpoint.line == line)
            .map(|breakpoint| breakpoint.id)
    }

    /// carry a location's policy to the line its breakpoint moved to
    ///
    /// a client that is told a breakpoint moved moves its own there and sends
    /// the file's set again, now naming the new line. the policy goes with it,
    /// so the breakpoint does not hold something else in between — unless the
    /// new line has a policy of its own, which is the client's word about it
    fn moved(&mut self, file: &Path, from: u32, to: u32) {
        let Some(suspend) = self.policies.get(&(file.to_path_buf(), from)).copied() else {
            return;
        };
        self.policies
            .entry((file.to_path_buf(), to))
            .or_insert(suspend);
    }

    /// turn each `after` file and line into the id that breakpoint holds now
    ///
    /// a predecessor nothing matches is left as `None` rather than invented,
    /// and the core then reports the successor as armed immediately. that is
    /// the one place this could lie, so it does not guess: a client naming a
    /// line with no breakpoint on it gets a breakpoint that is armed, which is
    /// what it would have got had it not asked at all
    fn link(&mut self, file: &Path, wanted: &[Wanted]) {
        let ids: Vec<Option<u32>> = wanted
            .iter()
            .map(|wanted| {
                let (after_file, after_line) = wanted.after.as_ref()?;
                self.by_file
                    .get(after_file)?
                    .iter()
                    .find(|breakpoint| breakpoint.line == *after_line)
                    .map(|breakpoint| breakpoint.id)
            })
            .collect();
        if let Some(mine) = self.by_file.get_mut(file) {
            for (breakpoint, after) in mine.iter_mut().zip(ids) {
                breakpoint.after = after;
            }
        }
    }

    /// every breakpoint that should be armed now
    fn all(&self) -> Vec<SourceBreakpoint> {
        self.by_file
            .values()
            .flatten()
            .map(|breakpoint| self.policed(breakpoint))
            .collect()
    }

    /// what was asked for under an id, for a report that names it later
    fn requested(&self, id: u32) -> Option<SourceBreakpoint> {
        self.by_file
            .values()
            .flatten()
            .find(|breakpoint| breakpoint.id == id)
            .map(|breakpoint| self.policed(breakpoint))
    }

    /// whether a stop the breakpoints `ids` made holds the whole program
    ///
    /// a stop can name only ids a `setBreakpoints` has since re-minted — the
    /// hit was on its way while the client sent the file's set again, as an
    /// IDE's DAP layer does on any change — and then nothing here says what
    /// those breakpoints held. such a stop holds what `stopTheWorld` says, as
    /// every stop did before a breakpoint could say otherwise, rather than one
    /// thread because no breakpoint was found to ask
    fn holds_everything(&self, ids: &[u32]) -> bool {
        let known: Vec<SourceBreakpoint> =
            ids.iter().filter_map(|id| self.requested(*id)).collect();
        if known.is_empty() {
            return self.default == Suspend::All;
        }
        known
            .iter()
            .any(|breakpoint| breakpoint.suspend == Suspend::All)
    }
}

/// the client's thread numbers, and the interpreter's
///
/// DAP carries a thread as a signed integer and cpython's `threading.get_ident`
/// is an address-shaped `u64`, so the two are mapped rather than cast. the
/// interpreter's own number is in every thread's *name*, because that is the
/// one a `faulthandler` traceback or a log line will show
#[derive(Debug, Default)]
struct ThreadIds {
    to_dap: BTreeMap<u64, i64>,
    to_python: BTreeMap<i64, u64>,
    next: i64,
}

impl ThreadIds {
    fn of(&mut self, python: u64) -> i64 {
        if let Some(known) = self.to_dap.get(&python) {
            return *known;
        }
        self.next += 1;
        self.to_dap.insert(python, self.next);
        self.to_python.insert(self.next, python);
        self.next
    }

    fn python(&self, dap: i64) -> Option<u64> {
        self.to_python.get(&dap).copied()
    }
}

#[cfg(test)]
mod tests {
    use bpd_core::Unbound;

    use super::*;

    #[test]
    fn a_restart_that_was_abandoned_at_no_line_does_not_name_line_zero() {
        // a module the exception is leaving stands before its first line
        let (_, said, _) = restarting(&StopReason::RestartAbandoned {
            function: "<module>".to_string(),
            wanted: 0,
            file: "app.py".to_string(),
            line: 0,
            why: bpd_core::Abandoned::AnotherToolRaised {
                error: None,
                reached_a_handler: false,
            },
        });
        assert!(said.ends_with("app.py, at no line of it"), "{said}");
    }

    /// a directory a program on **this** platform could really be in
    ///
    /// `source_of` claims a path only when the name is one, and what a name is
    /// is the platform's answer: `/tmp/app/main.py` is not an absolute path on
    /// windows, and a `co_filename` there would not look like that. these tests
    /// are about the *rule*, so their files are shaped the way the platform
    /// shapes one
    const HERE: &str = if cfg!(windows) { r"C:\tmp" } else { "/tmp" };

    /// one of those files, named the way this platform names one
    fn under(name: &str) -> String {
        let mut path = PathBuf::from(HERE);
        path.extend(name.split('/'));
        path.display().to_string()
    }

    #[test]
    fn a_source_is_only_given_a_path_when_the_name_is_one() {
        let main = under("app/main.py");
        let real = source_of(&main);
        assert_eq!(real["path"], main);
        assert_eq!(real["name"], "main.py");

        // code the interpreter has under a name that is not a file: a string
        // passed to `exec`, a frozen module, the `-c` a session was entered
        // through. a client given one as a path looks for a file that is not
        // there and shows the user an editor error instead of a frame
        let pseudo = source_of("<frozen importlib._bootstrap>");
        assert!(pseudo["path"].is_null(), "gave {pseudo}");
        assert_eq!(pseudo["name"], "<frozen importlib._bootstrap>");
    }

    #[test]
    fn one_file_at_a_time_adds_up_to_the_whole_set() {
        // DAP replaces one file's breakpoints; the core replaces the whole set,
        // because a debugger that accumulates edits has two ideas of what is set
        let mut breakpoints = FileBreakpoints::default();
        breakpoints.replace(
            Path::new("/a.py"),
            &[Wanted {
                after: None,
                access: None,
                column: None,
                line: 1,
                condition: None,
                log: None,
            }],
        );
        breakpoints.replace(
            Path::new("/b.py"),
            &[Wanted {
                after: None,
                access: None,
                column: None,
                line: 2,
                condition: Some("x > 1".to_string()),
                log: None,
            }],
        );

        assert_eq!(breakpoints.all().len(), 2);
        assert_eq!(breakpoints.all()[1].condition.as_deref(), Some("x > 1"));

        // replacing one file leaves the other alone, and every id is still
        // distinct — an id names one breakpoint in every report about it
        breakpoints.replace(Path::new("/a.py"), &[]);
        let whole = breakpoints.all();
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].file, PathBuf::from("/b.py"));
    }

    #[test]
    fn a_stop_by_breakpoints_since_re_minted_holds_what_stop_the_world_says() {
        let mut breakpoints = FileBreakpoints {
            default: Suspend::All,
            ..FileBreakpoints::default()
        };
        breakpoints
            .policies
            .insert((PathBuf::from("/a.py"), 1), Suspend::Thread);
        let wanted = |line| Wanted {
            after: None,
            access: None,
            column: None,
            line,
            condition: None,
            log: None,
        };
        let stale = breakpoints.replace(Path::new("/a.py"), &[wanted(1)])[0].id;
        let thread = breakpoints.replace(Path::new("/a.py"), &[wanted(1), wanted(2)]);
        assert_ne!(stale, thread[0].id, "a set sent again re-mints every id");

        assert!(
            !breakpoints.holds_everything(&[thread[0].id]),
            "a breakpoint's own policy decides"
        );
        assert!(
            breakpoints.holds_everything(&[thread[1].id]),
            "one no policy names holds what `stopTheWorld` says"
        );
        assert!(
            breakpoints.holds_everything(&[stale]),
            "a stop by an id the set no longer has holds what `stopTheWorld` says, \
             not one thread for want of a breakpoint to ask"
        );
        assert!(
            !breakpoints.holds_everything(&[stale, thread[0].id]),
            "and a known breakpoint among them still decides"
        );
    }

    #[test]
    fn a_thread_number_is_mapped_rather_than_cast() {
        // cpython's identity is an address, which does not fit DAP's signed
        // number in general, and casting one that does not fit would name a
        // different thread
        let mut threads = ThreadIds::default();
        let huge = u64::MAX - 3;
        let first = threads.of(huge);

        assert!(first > 0);
        assert_eq!(threads.of(huge), first, "the same thread keeps its number");
        assert_eq!(threads.python(first), Some(huge));
        assert_eq!(threads.python(first + 99), None);
    }

    #[test]
    fn a_breakpoint_that_moved_says_so_and_one_that_did_not_bind_says_why() {
        use bpd_core::{Evaluation, Site};

        let requested = SourceBreakpoint::at(4, under("app.py"), 7);
        let moved = rendered_breakpoint(
            &Resolved {
                waiting_for: None,
                id: 4,
                binding: Binding::Bound {
                    line: 9,
                    sites: vec![Site {
                        qualname: "main".to_string(),
                        first_line: 1,
                        offset: 12,
                    }],
                    evaluation: Evaluation::Always,
                },
            },
            &requested,
        );
        assert_eq!(moved["verified"], true);
        assert_eq!(moved["line"], 9);
        assert!(
            moved["message"]
                .as_str()
                .expect("it moved")
                .contains("line 9"),
            "said {moved}"
        );

        let pending = rendered_breakpoint(
            &Resolved {
                waiting_for: None,
                id: 4,
                binding: Binding::Unbound {
                    reason: Unbound::NotLoaded {
                        file: PathBuf::from(under("app.py")),
                        templates_available: false,
                    },
                },
            },
            &requested,
        );
        assert_eq!(pending["verified"], false);
        assert_eq!(
            pending["reason"], "pending",
            "a module that is not imported yet binds when it is"
        );
        assert!(
            pending["message"]
                .as_str()
                .expect("an unbound breakpoint says why")
                .contains("imported later"),
            "said {pending}"
        );
    }

    #[test]
    fn a_by_breakpoint_is_rendered_in_the_by_terms_it_was_answered_in() {
        use bpd_core::source_map::Unmapped;
        use bpd_core::{Evaluation, Site};

        // `by run` compiles the build as its `.by` files, so a `.by` breakpoint
        // binds on the `.by` line of code named after the `.by` — an ordinary
        // `Bound`, and the client's own file and line are what go in DAP's one
        // `source` and one `line`
        let requested = SourceBreakpoint::at(4, under("src/app.by"), 7);
        let rendered = rendered_breakpoint(
            &Resolved {
                waiting_for: None,
                id: 4,
                binding: Binding::Bound {
                    line: 7,
                    sites: vec![Site {
                        qualname: "main".to_string(),
                        first_line: 6,
                        offset: 4,
                    }],
                    evaluation: Evaluation::Always,
                },
            },
            &requested,
        );
        assert_eq!(rendered["verified"], true);
        assert_eq!(
            rendered["line"], 7,
            "the `.by` line is what the client sees"
        );
        assert_eq!(rendered["source"]["path"], under("src/app.by"));

        // and a `.by` the build does not hold is not waiting for anything
        let refused = rendered_breakpoint(
            &Resolved {
                waiting_for: None,
                id: 4,
                binding: Binding::Unbound {
                    reason: Unbound::Unmappable {
                        reason: Unmapped::NotInTheMap {
                            file: PathBuf::from(under("src/app.by")),
                        },
                    },
                },
            },
            &requested,
        );
        assert_eq!(
            refused["reason"], "failed",
            "nothing in this program will ever be compiled as that file: {refused}"
        );
    }
}
