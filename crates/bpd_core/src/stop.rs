//! why a thread of the debuggee is held, and what the rest of it was doing
//!
//! a stop holds **one thread**. everything here is written from that: a reason
//! says what one thread did, a step moves one thread, and a mode says what the
//! others were doing while an answer was taken

use crate::exception::PythonError;
use crate::jump::Unrestartable;
use crate::session::SessionId;

/// a stop as the agent reported it, before it was named
///
/// what crosses the control connection. it is every part of a [`Stop`] the
/// **debuggee** can know, which is all of it but the session: an agent counts
/// its stops from one and cannot see another agent doing the same, so the id
/// that tells two of them apart is added by the engine as the report arrives.
/// [`Self::in_session`] is the one place that happens, which is what makes a
/// stop that nothing named impossible to hold rather than merely unlikely
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reported {
    /// which stop this is, counting from one in the agent that minted it
    pub stop: u64,
    /// the interpreter's identity for the thread that is held
    pub thread: u64,
    /// why it stopped
    pub reason: StopReason,
    /// what this thread was holding, of the things another thread can wait for
    pub holding: Vec<Holding>,
    /// the restart an earlier stop arranged that this one took off
    pub taken_off: Option<Box<TakenOff>>,
}

impl Reported {
    /// this stop, named by the session it was reported from
    #[must_use]
    pub fn in_session(self, session: SessionId) -> Stop {
        Stop {
            session,
            stop: self.stop,
            thread: self.thread,
            reason: self.reason,
            holding: self.holding,
            taken_off: self.taken_off,
        }
    }
}

/// one thread, held
///
/// a stop holds **one thread**, and every other thread in the process goes on
/// running. that is the whole model, and it is the same on a gil-enabled build
/// as on a free-threaded one, because the agent releases the GIL for the
/// duration of a stop rather than letting it freeze the process by accident
///
/// so several of these can be outstanding at once, and each is resumed by
/// naming its thread
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    /// which session this stop is of
    ///
    /// `stop` counts from one in the agent that minted it, so it names a stop
    /// only within one debugged process. this is what makes the pair unique,
    /// and it is what a request about this stop is addressed to — see
    /// [`crate::Addressed`]
    pub session: SessionId,
    /// which stop this is, counting from one
    ///
    /// the number a [`crate::FrameId`] carries, and the number a request
    /// naming a stop uses. it is minted once per stop and never reused
    pub stop: u64,
    /// the interpreter's identity for the thread that is held, as
    /// `threading.get_ident` reports it
    pub thread: u64,
    /// why it stopped
    pub reason: StopReason,
    /// what this thread was holding, of the things another thread can wait for
    ///
    /// empty means nothing bpd can know about was held — **not** that nothing
    /// was. cpython exposes no owner for a `threading.Lock`, so a lock this
    /// thread took is invisible from here. what is knowable is listed in
    /// [`Holding`], and the way to see the consequence either way is to ask
    /// what the other threads are doing
    pub holding: Vec<Holding>,
    /// the restart an earlier stop arranged that this one took off, if it took
    /// one off
    ///
    /// the client was told that restart was arranged, and without this it
    /// would go on believing a frame is about to run again when nothing will
    /// make it — see [`TakenOff`]
    pub taken_off: Option<Box<TakenOff>>,
}

/// something a held thread holds that other threads can be waiting for
///
/// this is the honest half of the non-stop model. a stop holds one thread and
/// says the rest keep running, which stops being true the moment the held
/// thread is inside something the others need. what cpython makes **knowable**
/// is listed here; everything else is visible only as another thread that is
/// not getting anywhere, which is what [`crate::Request::Threads`] is for
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "holding", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Holding {
    /// the thread is inside the import system
    ///
    /// cpython holds a lock per module for the whole of that module's
    /// execution, so any other thread importing the same module blocks until
    /// this one is resumed — and a thread deep enough in the machinery holds
    /// more than that. this one is knowable because the import machinery runs
    /// in python frames whose filenames name it
    ImportSystem {
        /// the module being imported, when the machinery's own frame says
        ///
        /// `None` when no frame of the walk held a readable name, which is a
        /// statement about what was there rather than about there being no
        /// import
        module: Option<String>,
    },
}

impl std::fmt::Display for Holding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ImportSystem {
                module: Some(module),
            } => write!(
                formatter,
                "the import system, importing `{module}` — another thread \
                 importing it blocks until this one is resumed"
            ),
            Self::ImportSystem { module: None } => formatter.write_str(
                "the import system — another thread importing the same module \
                 blocks until this one is resumed",
            ),
        }
    }
}

/// how the rest of the program was moving while an answer was taken
///
/// every read carries one. a debugger that reported a value without saying
/// whether the program was standing still while it read it is reporting a
/// number and hiding what kind of number it is
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Mode {
    /// one thread was held and every other thread went on running
    ///
    /// the held thread's **stack** is still a snapshot: it is inside a
    /// monitoring callback and cannot return, so its frames cannot go away
    /// underneath the walk. everything the frames point *at* is a **sample** —
    /// another thread can mutate a list between its length being read and its
    /// contents being read, and the answer would then describe a state the
    /// program was never in
    NonStop,

    /// every thread that could be held was held while the answer was taken
    ///
    /// `native` is what keeps this from being a whole-program claim: a thread
    /// parked in a C call has released the GIL and reaches no monitoring event,
    /// so nothing available here can stop it. an empty `native` is the only
    /// case where the answer describes one moment of the whole program
    StopTheWorld {
        /// threads that were running python code when the world was stopped and
        /// never reached a line to be held at, as of that moment
        ///
        /// fixed when the world was stopped rather than recomputed per answer,
        /// so it can name a thread that has parked since. overstating what was
        /// moving is the safe direction to be wrong in
        native: Vec<u64>,
    },
}

impl std::fmt::Display for Mode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // the held thread's own frame chain really is a snapshot, and
            // saying "this is a sample" flatly would be reporting a stack as
            // less than it is. what the rest of the program can move underneath
            // is every *value* reached through those frames
            Self::NonStop => formatter.write_str(
                "non-stop: one thread was held and the rest of the program kept \
                 running. the held thread's own frame chain is a snapshot — it \
                 is inside a monitoring callback and cannot return — and every \
                 value read through it is a sample, because another thread can \
                 change one between two reads",
            ),
            Self::StopTheWorld { native } if native.is_empty() => {
                formatter.write_str("stop-the-world: nothing else in the program was running")
            }
            Self::StopTheWorld { native } => write!(
                formatter,
                "stop-the-world, except for {} thread(s) parked in a C call \
                 that nothing here can stop: {native:?}",
                native.len()
            ),
        }
    }
}

/// why the debuggee stopped
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopReason {
    /// stopped before the first statement of the program, having run nothing
    ///
    /// no user thread exists yet, so this is a stop of the whole program
    Entry,

    /// a thread reached a line a breakpoint is bound to
    ///
    /// this says what **one thread** did, and the thread it did it on is on the
    /// [`Stop`] around it. every other thread in the process is running
    Breakpoint {
        /// every breakpoint that decided to stop here, smallest id first
        ///
        /// more than one is ordinary — a breakpoint moved off a comment can
        /// land on a line another breakpoint already sits on. a breakpoint
        /// bound to the line whose condition was false, or whose hit count was
        /// not reached, is **not** here
        breakpoints: Vec<u32>,
        /// the `co_filename` of the code object that was running
        file: String,
        /// the line it stopped on
        line: u32,
    },

    /// a thread wrote a place a data breakpoint watches
    ///
    /// the stop is made **after** the write, never inside it: cpython reports
    /// a dict's mutation from the middle of making it, and a thread held there
    /// would let every other thread change a dict whose own change was half
    /// done. so the write is recorded where it happens and the thread is held
    /// at the next instruction it runs in the frame that made it — or, if that
    /// frame was left first, in the frame it came back to. the line here is
    /// where the thread is held; the line each write was made on is in the
    /// write
    DataBreakpoint {
        /// every data breakpoint that decided to stop here, smallest id first
        breakpoints: Vec<u32>,
        /// what each of them saw written, in the order the writes were made
        ///
        /// more than one when one call wrote more than once — an `update` of
        /// two watched keys — because the thread runs no instruction of the
        /// frame between them
        writes: Vec<crate::watch::Write>,
        /// the `co_filename` of the code object the thread is held in
        file: String,
        /// the line it is held on
        line: u32,
    },

    /// the attribute a breakpoint's line declares is about to be used
    ///
    /// a breakpoint with an [`access`](crate::SourceBreakpoint::access). the
    /// thread is held **before** the read, the write or the delete runs, part
    /// way through the line that makes it
    AttributeAccess {
        /// every breakpoint that decided to stop here, smallest id first
        breakpoints: Vec<u32>,
        /// what is about to happen, and to what
        accessed: Box<crate::attribute::Accessed>,
        /// the `co_filename` of the code object about to make the access
        file: String,
        /// the line it is on
        line: u32,
    },

    /// a step the debugger asked for completed
    ///
    /// this says what **one thread** did. every other thread in the process
    /// went on running while it stepped, and a step steps one of them
    Stepped {
        /// the step that was asked for
        kind: StepKind,
        /// the `co_filename` of the code object that is running now
        file: String,
        /// the line it is about to run
        line: u32,
    },

    /// the debugger asked for a thread, and this is the one that arrived
    ///
    /// there is nothing in cpython that suspends a thread, so a pause arms
    /// `LINE` for the whole program and holds the first thread that reaches
    /// one. which thread that is belongs to the operating system — a pause
    /// names the thread it got, and the threads that were running when it was
    /// armed are on the acknowledgement
    Paused {
        /// the `co_filename` of the code object that was running
        file: String,
        /// the line it is about to run
        line: u32,
    },

    /// an exception was raised
    ///
    /// the frame it was raised in is the one that is held, so the stack is the
    /// whole of the program at the moment it went wrong. cpython raises this
    /// event again in **every frame the exception propagates into**, and those
    /// are the same exception rather than new ones — so an exception is
    /// reported once, where it was raised
    Raised {
        /// what was raised
        error: PythonError,
        /// the `co_filename` of the code object that raised it
        file: String,
        /// the line it was raised on
        line: u32,
        /// the class rule that made this a stop, by the name it was set with —
        /// the nearest class of the exception's that has one — or none when
        /// the `raised` filter did. see [`crate::ExceptionClass`]
        rule: Option<String>,
    },

    /// an exception is leaving the program, and nothing will catch it
    ///
    /// only knowable at unwind time: an exception is caught or not caught by
    /// what happens after it is raised, and a debugger that decided at the
    /// raise would be predicting. so this is reported from the **outermost**
    /// frame, as the exception leaves it — which is also why the held stack is
    /// that one frame and the frames it came through are on the `error`'s own
    /// traceback
    Uncaught {
        /// what is leaving
        error: PythonError,
        /// the `co_filename` of the outermost code object
        file: String,
        /// the line of it the exception is leaving from
        line: u32,
        /// the class rule that made this a stop, or none when the `uncaught`
        /// filter did — as [`StopReason::Raised`]'s
        rule: Option<String>,
    },

    /// this process is a forked child, and it has just become a session of its
    /// own
    ///
    /// a fork copies the debugged process, and with child debugging on the copy
    /// gives the inherited control connection up and opens one of its own
    /// before `os.fork()` has returned. so the thread that is held is the one
    /// that forked, at the line it forked on, and the child has run nothing of
    /// its own yet — which makes this the child's [`StopReason::Entry`]
    ///
    /// it carries the parent's pid because that is the only thing tying the two
    /// sessions together: the ids the engine mints are its own, and a client
    /// shown two sessions with nothing between them cannot tell which program
    /// made which
    Forked {
        /// the process this one was forked from
        parent: u32,
        /// the `co_filename` of the code object that called `os.fork()`
        file: String,
        /// the line of it the fork returned to
        line: u32,
        /// `co_qualname` of the function the thread was part way through a restart of
        ///
        /// a tool of the program's can fork as it is told of a frame returning for
        /// one. the child lands as its parent does, and until then its frames are
        /// where the restart sent them, which is not where the program was
        restarting: Option<String>,
    },

    /// this process is a child that was **`exec`'d**, and it has just become a
    /// session of its own
    ///
    /// where [`StopReason::Forked`] is a copy of a running process, this is a
    /// fresh interpreter that inherited nothing but the environment — which is
    /// where it found the endpoint and the token. it is held at interpreter
    /// startup, from `site`, before `__main__` exists and before a line of the
    /// program has been compiled
    ///
    /// so there is **no file and no line**, and that is the honest shape rather
    /// than a missing field: the only code running is the four lines of bpd's
    /// own that found the agent, and reporting those as the program's location
    /// would be the debugger pointing at itself. nothing of the program has run,
    /// which makes this the child's [`StopReason::Entry`]
    ///
    /// it carries the parent's pid for the reason [`StopReason::Forked`] does:
    /// the ids the engine mints are its own, and a client shown two sessions
    /// with nothing between them cannot tell which program made which
    Started {
        /// the process that started this one
        parent: u32,
    },

    /// a frame the debugger restarted has been entered again, and is fresh
    ///
    /// a restart forces the old frame to return and rewinds the caller to the
    /// line the call was made from, so this is the interpreter having built a
    /// **new** frame from that call: nothing of it has run, and every local it
    /// has is one this call bound
    ///
    /// held before its first statement, which is where the first `LINE` event
    /// of a frame is delivered — so unlike the entry stop, a jump can be made
    /// from here
    Restarted {
        /// `co_qualname` of what is running again
        function: String,
        /// the `co_filename` of the code object that is running
        file: String,
        /// the line it is about to run
        line: u32,
    },

    /// a frame that had other frames above it was reset, and this is it
    ///
    /// the landing of [`crate::Restarted::Unwinding`]. the frames above have
    /// returned and this frame is at its first line — the same frame object it
    /// always was, with its locals put back to what a call that had just started
    /// would hold
    ///
    /// separate from [`StopReason::Restarted`], which is the rewinding
    /// mechanism landing in a frame the interpreter **built**. reporting one as
    /// the other would tell a client it had a new frame when it has the old one
    FrameReset(crate::Reset),

    /// a frame was forced out for a restart and the restart did not finish
    ///
    /// **which** of [`Abandoned`]'s reasons it was is carried on the stop, and
    /// that list is `non_exhaustive`. an earlier version of this named cpython
    /// refusing the rewind as though it were the only one, and a client reading
    /// it as complete would have been reading a false set: the caller can also
    /// leave before the rewind is made, and the rewind can land somewhere other
    /// than the line it asked for
    ///
    /// the refusal is the half of a restart that cannot be decided in advance.
    /// everything about the caller's line is read off its bytecode before
    /// anything is attempted, but whether cpython will accept a move **to** that
    /// line from wherever the caller got to is cpython's answer and it gives it
    /// at the time
    ///
    /// so the thread is held where it happened rather than let go. the frame
    /// being restarted is **gone** — a rewind forced it to return, a retry's
    /// exception left it — and [`Abandoned`] says what became of the caller's
    /// line: not run again, run again and calling something else, or run again
    /// and raising. saying so is the whole point of this variant: a restart
    /// that quietly did half of itself is the exact wrongness this project
    /// refuses
    RestartAbandoned {
        /// `co_qualname` of the frame being restarted, which did not come back
        function: String,
        /// the line of the caller the rewind was going to
        wanted: u32,
        /// the `co_filename` of the caller
        file: String,
        /// the line of the caller it is held on
        ///
        /// after a move cpython accepted this is `wanted` — the two differ only
        /// when the move itself was refused, which is
        /// [`Abandoned::Refused`]
        line: u32,
        /// what stopped it
        why: Abandoned,
    },

    /// a breakpoint's condition or log message raised
    ///
    /// the program is held rather than resumed. an expression that raises has
    /// not said "false" — it has said nothing, and carrying on as though it had
    /// answered is the exact quiet wrongness this project refuses. the client
    /// gets the exception, at the line that was about to run
    EvaluationFailed {
        /// the breakpoint whose expression raised
        breakpoint: u32,
        /// whether it was the condition or the log message
        part: Part,
        /// the expression as the client wrote it
        expression: String,
        /// the `co_filename` of the code object that was running
        file: String,
        /// the line it was about to run
        line: u32,
        /// what the interpreter raised
        error: PythonError,
    },

    /// the program raised an audit event a catchpoint names, and has not done
    /// the thing yet
    ///
    /// held **inside** the audit hook, which cpython calls before the
    /// operation: the file is not open, the child does not exist, the module's
    /// body has not run. the location is the innermost python frame — the one
    /// that asked — which for most events is a library's: `open` from
    /// `pathlib`, `socket.connect` from `http.client`, `open` and `exec` from
    /// the import system. the stack below it is the program's way there
    Caught {
        /// every catchpoint that decided to stop here, smallest id first
        catchpoints: Vec<u32>,
        /// the event cpython raised
        event: String,
        /// its arguments, read the way a variable is read — through each
        /// object's storage, running no code of the program's — at the default
        /// [`crate::Detail`]
        arguments: Vec<crate::value::Value>,
        /// the `co_filename` of the innermost python frame, or `None` when the
        /// thread had none — a thread started on a builtin, an `atexit`
        /// callback that is one, the print of an uncaught exception
        file: Option<String>,
        /// the line of it that raised the event, `None` with `file`
        line: Option<u32>,
    },

    /// a catchpoint's condition or log message raised
    ///
    /// the program is held, for the reason [`StopReason::EvaluationFailed`]
    /// holds it: an expression that raised said nothing, and carrying on as
    /// though it had said "false" is the quiet wrongness this project refuses.
    /// a variant of its own rather than that one, because that one names a
    /// breakpoint and catchpoints are numbered apart
    CatchFailed {
        /// the catchpoint whose expression raised
        catchpoint: u32,
        /// whether it was the condition or the log message
        part: Part,
        /// the expression as the client wrote it
        expression: String,
        /// the event it was deciding about
        event: String,
        /// the `co_filename` of the innermost python frame, or `None` when the
        /// thread had none — a thread started on a builtin, an `atexit`
        /// callback that is one, the print of an uncaught exception
        file: Option<String>,
        /// the line of it that raised the event, `None` with `file`
        line: Option<u32>,
        /// what the interpreter raised
        error: PythonError,
    },
}

/// why a restart did not finish, after the frame had already been forced out
///
/// the two things a restart cannot decide in advance. everything about the
/// caller's line is read off its bytecode before anything is attempted, and
/// neither of these is knowable from bytecode: whether cpython accepts a move
/// **to** that line from wherever the caller got to, and whether the caller
/// gets there at all
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "abandoned", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Abandoned {
    /// cpython refused the move back to the call line
    Refused {
        /// its own refusal, with its reason intact
        error: PythonError,
    },

    /// the caller was left by an exception before it reached a line
    ///
    /// only an exception can do this. the request refuses a call the caller has
    /// no statement after, so a caller that **returns** always runs a line
    /// first — which is the whole reason that refusal exists
    CallerLeft,

    /// the rewind landed at an instruction the analysis had not read
    ///
    /// everything about the caller's line is read before the frame is forced
    /// out, from the offset a jump was **predicted** to land on. cpython picks
    /// that offset by stack depth rather than by offset order, so a line with
    /// more than one copy of its instructions can land somewhere else — and the
    /// span that was checked is then not the span that would run
    ///
    /// so it is read back and compared, and a mismatch stops the restart rather
    /// than resuming into code nobody checked. **nothing is put back**: the
    /// assignment has already succeeded by the time the landing is read, and the
    /// caller is left on the line it was moved to — an earlier version of this
    /// note claimed a put-back, which was residue of a speculative jump that has
    /// since been deleted. the frame that was forced out is gone either way
    LandedElsewhere {
        /// the offset the analysis was built on
        expected: u32,
        /// the offset cpython chose
        landed: u32,
    },

    /// a retry: control came back to the caller without the exception
    ///
    /// something between the raise and the caller caught it — an `except`, an
    /// `__exit__` that returned true, a `finally` that returned — so the call
    /// finished the way the program's own code decided, and there is nothing
    /// left to retry. the program went on exactly as it would have, and the
    /// thread is held at the first point bpd saw it back in the caller
    Caught,

    /// a retry: a different exception reached the caller
    ///
    /// a `finally` or an `__exit__` on the way raised one of its own. the
    /// retry was asked for against the exception that was in flight then, and
    /// discarding one nobody has seen would be deciding about it for them — so
    /// the thread is held where it arrived, with it in flight
    AnotherException {
        /// the exception that arrived instead
        error: PythonError,
    },

    /// a retry: the caller's line event was not where its handler was read to
    /// deliver it
    ///
    /// the handler was walked off the bytecode to the instruction cpython
    /// delivers its first line event at, and that walk has matched the
    /// interpreter in every shape measured. this is it not matching. the caller
    /// is not moved from somewhere nobody read, so the thread is held there,
    /// with the exception still in flight
    HandlerElsewhere {
        /// the offset the handler was read to reach its line at
        expected: u32,
        /// the offset the line event came at
        reached: u32,
    },
    /// asked again at the move, the caller's line is no longer one that can be
    /// run again
    ///
    /// everything about the line is decided when the restart is asked for, and
    /// then the program runs before the caller is moved: every `finally` and
    /// `__exit__` a retry's exception passes, every finaliser a rewind's forced
    /// return sets off. any of them can rebind the name the line calls through,
    /// or unbind one it reads. so the line is asked again at the moment of the
    /// move, against the object the name held the first time, and this is it
    /// failing. **the caller was not moved**: nothing was run again
    NoLongerRestartable {
        /// what the line is now
        reason: Unrestartable,
    },

    /// the line was run again and raised before the frame was built again
    ///
    /// the move was made and the line re-executed, and it raised in the caller
    /// with no fresh frame of the function begun: a function whose defaults
    /// were taken away so the call no longer binds, a name the line reads that
    /// something unbound, or native code the name was rebound to raising. the
    /// exception is in flight in the caller, raised by a pass over the line the
    /// program would not have made
    CallRaised {
        /// what it raised
        error: PythonError,
    },

    /// the call made again started some other frame
    ///
    /// the line re-executed and its call instruction began a python frame that
    /// is not the frame being restarted called directly: what the line calls was
    /// changed after the move was checked — by a finaliser a store on the line
    /// set off, or by another thread — or reached a python function through
    /// native code.
    /// the thread is held where that frame begins
    CalledSomethingElse {
        /// `co_qualname` of what it started
        function: String,
        /// whether it was called by the line directly, rather than through
        /// native code
        directly: bool,
    },

    /// a reset that had to unwind first: another tool raised on the way
    ///
    /// a `sys.monitoring`, `sys.setprofile` or `sys.settrace` tool of the program's
    /// own is told of each frame above returning, and of the first line of the one
    /// that was to be run again, as it would be of any other. one that raises has
    /// raised into the program. the thread is held where the exception has got to
    AnotherToolRaised {
        /// what it raised
        ///
        /// `None` when bpd cannot say: the tool raised again from being told of the
        /// exception, which keeps every tool after it from hearing
        error: Option<PythonError>,
        /// whether it is on its way into a handler: an `except` that may not match
        /// it, a `finally`, or a `with`. nothing is known yet of whether it is caught
        /// there. `false` when it is leaving the frame, or bpd cannot say
        reached_a_handler: bool,
    },

    /// a reset that had to unwind first: another tool moved one of the frames above
    ///
    /// a tool that is told of the line a frame's return is on can send the frame
    /// somewhere else. it then runs on from there as the program, and this one ended
    /// in an exception that reached the frame that was to be run again
    AnotherToolMovedAFrame {
        /// what reached the frame
        error: PythonError,
    },

    /// the caller went on from the line without the call starting a frame
    ///
    /// the line re-executed and its call completed without starting any python
    /// frame and without raising — so what it called this time was native
    /// code. the caller is held at the next point bpd saw it
    NotCalledAgain,
}

/// how [`Abandoned::AnotherToolRaised`] is said
fn another_tool_raised(
    formatter: &mut std::fmt::Formatter<'_>,
    error: Option<&PythonError>,
    reached_a_handler: bool,
) -> std::fmt::Result {
    formatter.write_str(
        "the frames above it were returning, and another tool of the \
         program's own raised as it was told of one of them or of the \
         line they return to. its locals had been emptied already. ",
    )?;
    match error {
        Some(error) if reached_a_handler => write!(
            formatter,
            "it raised `{error}`, which is on its way into a handler in \
             the frame the thread is held in — an `except` that may not \
             match it, a `finally`, or a `with`"
        ),
        Some(error) => write!(
            formatter,
            "it raised `{error}`, which is on its way out of the frame \
             the thread is held in"
        ),
        None => formatter.write_str(
            "bpd cannot say what it raised or where that went, because \
             the tool raised again from being told of it. the thread is \
             held at the first thing bpd has been told of since",
        ),
    }
}

/// how [`Abandoned::AnotherToolMovedAFrame`] is said
fn another_tool_moved_a_frame(
    formatter: &mut std::fmt::Formatter<'_>,
    error: &PythonError,
) -> std::fmt::Result {
    write!(
        formatter,
        "the frames above it were returning, and another tool of the program's own \
         moved one of them as it was told of its line. that frame ran on from there as \
         the program and ended in an exception, `{error}`. the locals of the frame that \
         was to be run again had been emptied already"
    )
}

impl std::fmt::Display for Abandoned {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { error } => {
                write!(formatter, "cpython refused to move it back there: {error}")
            }
            Self::CallerLeft => formatter.write_str(
                "an exception left the caller before it reached a line the move \
                 could be made from",
            ),
            Self::LandedElsewhere { expected, landed } => write!(
                formatter,
                "the move back landed at offset {landed} and the line was read \
                 from offset {expected}, so what would have run again is not \
                 what bpd checked. cpython picks the destination of a move by \
                 stack depth rather than by offset order, and a line with more \
                 than one copy of its instructions can land on either"
            ),
            Self::Caught => formatter.write_str(
                "control came back to the caller without the exception — \
                 something on the way caught it, so the call finished the way \
                 the program decided and there was nothing left to retry",
            ),
            Self::AnotherException { error } => write!(
                formatter,
                "a different exception reached the caller — `{error}`, raised by \
                 cleanup on the way — and the retry was asked for against the one \
                 that was in flight before it, so it is held here with this one \
                 in flight instead of discarding it unseen"
            ),
            Self::HandlerElsewhere { expected, reached } => write!(
                formatter,
                "the caller's handler was read to deliver its line event at \
                 offset {expected}, and cpython delivered it at {reached}. that \
                 is bpd's reading of the bytecode being wrong rather than \
                 anything about the program, so the caller was not moved from a \
                 place nobody had read — please report the shape. the exception \
                 is still in flight"
            ),
            Self::NoLongerRestartable { reason } => write!(
                formatter,
                "the program ran between the stop and the move, and asked again \
                 at the move, the caller's line no longer holds up: {reason}. \
                 the caller was **not** moved, so nothing ran a second time"
            ),
            Self::CallRaised { error } => write!(
                formatter,
                "the line was run again and raised `{error}` in the caller \
                 before a fresh frame of the function was begun — from the \
                 line itself, from binding the call's arguments, or from \
                 native code the line called instead. the exception is in \
                 flight in the caller, raised by a pass over the line the \
                 program would not have made"
            ),
            Self::CalledSomethingElse { function, directly } => write!(
                formatter,
                "the line was run again and its call started `{function}`{} — \
                 not the frame being restarted called directly. what the line \
                 calls was changed after the move was checked, by something the \
                 second pass ran or by another thread. the thread is held where \
                 `{function}` begins",
                if *directly {
                    ""
                } else {
                    " through native code"
                }
            ),
            Self::AnotherToolRaised {
                error,
                reached_a_handler,
            } => another_tool_raised(formatter, error.as_ref(), *reached_a_handler),
            Self::AnotherToolMovedAFrame { error } => another_tool_moved_a_frame(formatter, error),
            Self::NotCalledAgain => formatter.write_str(
                "the line was run again and its call finished without starting \
                 a python frame or raising — what it called this time was \
                 native code, not the frame being restarted",
            ),
        }
    }
}

/// a restart an earlier stop arranged, which the stop carrying this took off
///
/// a restart lets its thread go and is carried out over the events that follow.
/// if something else holds the thread first — a breakpoint in a `finally` the
/// exception runs on its way, in a `__del__` a forced return runs, a pause, an
/// exception stop — it is taken off there: the client may step, jump or ask for
/// another restart at that stop, and an operation left armed under any of them
/// would be carried out against a program it no longer describes
///
/// the client was told it was arranged, so being taken off is said **on the
/// stop that did it** rather than left for the client to infer. what that stop
/// is, is the reason: a breakpoint, a pause, an exception. what this says is
/// which restart, and where the program now goes instead, because that is not
/// the same for every point at which one is taken off
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TakenOff {
    /// the stop whose restart this was
    pub arranged_at: u64,
    /// `co_qualname` of the frame that was being restarted or retried
    pub function: String,
    /// how far it had got, which is what the program does instead
    pub midway: Midway,
}

/// how far a restart had got when it was taken off
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "midway", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Midway {
    /// a retry whose exception had not yet been discarded
    Propagating,
    /// a rewind whose frame had been made to return, and whose caller had not
    /// yet been moved back to the call
    Returned {
        /// `co_qualname` of the caller
        caller: String,
    },
    /// a rewind or a retry whose caller had been moved back to the call, and
    /// whose fresh frame had not reached its first line
    CallingAgain,
}

impl std::fmt::Display for TakenOff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            arranged_at,
            function,
            midway,
        } = self;
        let what = match midway {
            Midway::Propagating => "retry",
            Midway::Returned { .. } | Midway::CallingAgain => "restart",
        };
        write!(
            formatter,
            "the {what} of `{function}` arranged at stop {arranged_at} was taken \
             off, because this stop held the thread before it was done. "
        )?;
        match midway {
            Midway::Propagating => write!(
                formatter,
                "the exception goes on propagating as the program's own: nothing \
                 will move the caller back to the call, so `{function}` is not \
                 run again, and the caller's handler runs as written"
            ),
            Midway::Returned { caller } => write!(
                formatter,
                "`{function}` had already been made to return, and `{caller}` \
                 goes on from the call with the value that return loaded — a \
                 value the program did not compute — and the call is not made \
                 again"
            ),
            Midway::CallingAgain => write!(
                formatter,
                "the caller had already been moved back to the call, so \
                 `{function}` is being called again, and it runs on without the \
                 stop at its first line the restart would have made"
            ),
        }
    }
}

/// which way a step goes
///
/// a step is **one thread's**. the rest of the program keeps running while it
/// happens, which is the same model a stop has — see [`Stop`]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// run to the next line of this frame, whatever it calls on the way
    ///
    /// a call the line makes is run to its end. a frame that **suspends** is
    /// not left: a `yield` or an `await` hands control away and comes back, so
    /// a step over one lands on the next line of the same frame rather than in
    /// the generator's consumer or in the event loop
    Over,

    /// stop at the first line of the next frame this thread enters
    ///
    /// entering means a function called, a generator or coroutine resumed, or
    /// one thrown into. a line that enters nothing behaves as [`StepKind::Over`]
    In,

    /// run until this frame is finished, and stop at the next line of its caller
    ///
    /// finished, not suspended: a generator that yields is resumed later and is
    /// still the frame the step is in, so a step out of one runs it to its end
    Out,
}

impl std::fmt::Display for StepKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Over => "step over",
            Self::In => "step in",
            Self::Out => "step out",
        })
    }
}

/// which part of a breakpoint an expression belongs to
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// the expression that decides whether to stop
    Condition,
    /// an expression embedded in the log message
    LogMessage,
}

impl std::fmt::Display for Part {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Condition => formatter.write_str("condition"),
            Self::LogMessage => formatter.write_str("log message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_taken_off_says_where_the_program_goes_instead() {
        // what the program does instead is the half a client cannot work out,
        // and it differs by how far the restart got
        for (midway, kind, instead) in [
            (Midway::Propagating, "retry", "goes on propagating"),
            (
                Midway::Returned {
                    caller: "main".to_string(),
                },
                "restart",
                "`main` goes on from the call",
            ),
            (Midway::CallingAgain, "restart", "is being called again"),
        ] {
            let said = TakenOff {
                arranged_at: 4,
                function: "flaky".to_string(),
                midway,
            }
            .to_string();
            for wanted in [
                format!("the {kind} of `flaky` arranged at stop 4 was taken off"),
                instead.to_string(),
            ] {
                assert!(said.contains(&wanted), "expected {wanted:?} in {said:?}");
            }
        }
    }

    #[test]
    fn a_mode_says_what_was_moving_while_the_answer_was_taken() {
        let cases = [
            (
                Mode::NonStop,
                vec!["sample", "kept running", "frame chain is a snapshot"],
            ),
            (
                Mode::StopTheWorld { native: Vec::new() },
                vec!["nothing else in the program was running"],
            ),
            (
                Mode::StopTheWorld { native: vec![7] },
                vec!["C call", "[7]"],
            ),
        ];

        for (mode, expected) in cases {
            let said = mode.to_string();
            for wanted in expected {
                assert!(said.contains(wanted), "expected {wanted:?} in {said:?}");
            }
        }
    }

    #[test]
    fn non_stop_does_not_call_a_held_threads_own_stack_a_sample() {
        // this sentence is carried on a `stack` answer as well as on a value
        // read, and the frame chain of a held thread really is a snapshot: it
        // is inside a monitoring callback and cannot return. saying "this is a
        // sample" flatly would report a stack as less than it is, and the
        // `stack` tool says the opposite in the same session
        let said = Mode::NonStop.to_string();
        assert!(
            !said.contains("this is a sample"),
            "the whole answer is not a sample, and it said {said:?}"
        );
        assert!(
            said.contains("value read through it is a sample"),
            "what the rest of the program can move underneath is the values, \
             and it said {said:?}"
        );
    }

    #[test]
    fn what_a_held_thread_holds_says_who_it_blocks() {
        let cases = [
            (
                Holding::ImportSystem {
                    module: Some("app.db".to_string()),
                },
                vec!["`app.db`", "blocks until this one is resumed"],
            ),
            (
                Holding::ImportSystem { module: None },
                vec!["the import system", "blocks until this one is resumed"],
            ),
        ];

        for (holding, expected) in cases {
            let said = holding.to_string();
            for wanted in expected {
                assert!(said.contains(wanted), "expected {wanted:?} in {said:?}");
            }
        }
    }
}
