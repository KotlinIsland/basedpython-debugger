//! every way a session can refuse to answer, of the reasons that are about the
//! program rather than about `bpd`
//!
//! the split is what the failure *describes*. an interpreter that cannot be
//! debugged, a program with nothing held, a request that names a stop when
//! several are held — all of those describe the thing being debugged, so every
//! front end has to render them and they belong here. a socket that failed, an
//! agent artifact that could not be found, an interval that does not fit the
//! wire — those describe `bpd`'s own machinery, and they live in `bpd_engine`
//!
//! there is deliberately no catch-all string variant and no `NotImplemented`.
//! a variant exists because a real, reachable failure mode exists, and every
//! one of them carries enough context for a user to act on it

use std::path::PathBuf;

use crate::python::{Implementation, PythonVersion};
use crate::refusal::Refusal;

/// the result type used throughout `bpd`
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// a failure that `bpd` reports rather than works around
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// the interpreter could not be executed at all
    #[error("could not run `{path}`")]
    InterpreterLaunch {
        /// the interpreter that was asked for
        path: PathBuf,
        /// the underlying spawn failure
        #[source]
        source: std::io::Error,
    },

    /// the interpreter ran but did not answer the capability probe
    ///
    /// this is a broken or non-conforming interpreter, not an unsupported one
    #[error("`{path}` did not answer the capability probe: {reason}")]
    InterpreterProbe {
        /// the interpreter that was asked for
        path: PathBuf,
        /// what was wrong with the answer
        reason: String,
    },

    /// the interpreter is older than the minimum this debugger supports
    ///
    /// there is no fallback path — see `docs/development/python-support.md`
    #[error(
        "`{path}` is python {found}, and bpd requires at least {minimum}. \
         the event backbone is PEP 669 (`sys.monitoring`), and there is no \
         `sys.settrace` fallback"
    )]
    UnsupportedVersion {
        /// the interpreter that was asked for
        path: PathBuf,
        /// the version it reported
        found: PythonVersion,
        /// the oldest version that can be debugged
        minimum: PythonVersion,
    },

    /// the interpreter is not cpython
    #[error(
        "`{path}` is {found}, and bpd only drives cpython. PEP 669 and PEP 768 \
         are cpython interfaces, and emulating them on another implementation \
         would mean reporting state bpd cannot verify"
    )]
    UnsupportedImplementation {
        /// the interpreter that was asked for
        path: PathBuf,
        /// the implementation it reported
        found: Implementation,
    },

    /// the interpreter claims a supported version but has no `sys.monitoring`
    ///
    /// a patched or stripped build. it cannot be debugged, and pretending
    /// otherwise would mean silently attaching a debugger that never stops
    #[error("`{path}` reports python {found} but has no `sys.monitoring`")]
    MonitoringUnavailable {
        /// the interpreter that was asked for
        path: PathBuf,
        /// the version it reported
        found: PythonVersion,
    },

    /// two breakpoints in one request claimed the same id
    ///
    /// the id is how every later report — a rebinding, a stop — names which
    /// breakpoint it is about. sharing one would mean the client is given one
    /// answer for two questions and cannot tell which it belongs to
    #[error(
        "two breakpoints in the same request both have id {id}. an id names one \
         breakpoint in every report about it, so it has to be unique within a set"
    )]
    DuplicateBreakpointId {
        /// the id that was used twice
        id: u32,
    },

    /// something about a **thread** was asked of a debuggee with no thread held
    ///
    /// a frame belongs to a thread, and a thread that is running has no frame
    /// that stays still long enough to be read — so a stack, a variable or an
    /// expression needs one held. what is about the **process** rather than
    /// about one of its threads is answered while the program runs, on a thread
    /// of the agent's own, and never reaches this
    #[error(
        "no thread of the debuggee is held, so it cannot be asked for {wanted}. \
         that is read off a frame, and a frame belongs to a thread that has to \
         be standing still — hold one first, by letting the program run to a \
         breakpoint or by pausing it. what is about the whole process — its \
         breakpoints, its threads, its code, where it has been — is answered \
         while it runs"
    )]
    NotStopped {
        /// what was asked for
        wanted: &'static str,
    },

    /// something was asked of a program that has ended
    ///
    /// distinct from [`Self::NotStopped`], and the distinction is the whole
    /// reason this variant exists: "nothing is held" invites holding something,
    /// and there is nothing left to hold. a client told the first would go on
    /// pausing a process that is not there
    #[error(
        "the program has exited with {code}, so there is nothing left to ask \
         for {wanted}. every stop it had has ended with it — `launch` another \
         program to debug one again"
    )]
    ProgramExited {
        /// what the program exited with, as [`crate::exit_code`] renders one
        code: i64,
        /// what was asked for
        wanted: &'static str,
    },

    /// something was asked of a program that is over, whose exit bpd never saw
    ///
    /// distinct from [`Self::ProgramExited`] because it carries no number and
    /// must not. bpd did not start this process — it connected to bpd's
    /// listener — so bpd is not its parent, cannot reap it and never learns
    /// what it exited with. saying "exited with 0" here would be the debugger
    /// inventing the one thing the caller is asking about
    #[error(
        "the program is over, so there is nothing left to ask for {wanted}. bpd \
         did not start that process and is not its parent, so what it exited \
         with is not bpd's to read. every stop it had has ended with it"
    )]
    ProgramEnded {
        /// what was asked for
        wanted: &'static str,
    },

    /// a request that is about one stop was made while several were held
    ///
    /// a stop holds one thread and there can be more than one of them at a
    /// time. answering from whichever happened to be first would be answering
    /// about a thread the caller did not name
    #[error(
        "{wanted} is about one held thread and {} are held: {held:?}. name the \
         stop it is about",
        held.len()
    )]
    AmbiguousStop {
        /// what was asked for
        wanted: &'static str,
        /// the stops that are held
        held: Vec<u64>,
    },

    /// a request named a session this debugger does not hold
    ///
    /// the sibling of [`Self::NoSuchSnapshot`] one level up. a session id names
    /// one debugged program, and one that resolves to nothing names a session
    /// that has ended or one this engine never minted — answering it from
    /// whichever session is nearest would be reporting one program's state as
    /// another's
    #[error(
        "no session of this debugger is {named}, so it cannot be asked for \
         {wanted}. it holds {}. every stop carries the session it is of, and an \
         id that resolves to nothing names one that has ended or one that was \
         never minted here",
        open.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    NoSuchSession {
        /// the session that was named
        named: crate::session::SessionId,
        /// the sessions this debugger holds
        open: Vec<crate::session::SessionId>,
        /// what was asked for
        wanted: &'static str,
    },

    /// a request that names no session was made while several were open
    ///
    /// the sibling of [`Self::AmbiguousStop`] one level up. answering from
    /// whichever session happened to be first would be answering about a
    /// program the caller did not name
    #[error(
        "{wanted} is about one session and {} are open: {}. name the session it \
         is for",
        open.len(),
        open.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    AmbiguousSession {
        /// what was asked for
        wanted: &'static str,
        /// the sessions this debugger holds
        open: Vec<crate::session::SessionId>,
    },

    /// a session was asked to end a program bpd did not start
    ///
    /// ending a debuggee is signalling the child process bpd holds and reaping
    /// it. a session that arrived on bpd's listener has no child — bpd is not
    /// that process's parent — so there is nothing to signal and nothing to
    /// wait on. it is refused by name rather than quietly doing nothing, which
    /// is the shape a client reads as success
    #[error(
        "{session} cannot be ended by bpd: bpd did not start that process and \
         is not its parent, so there is nothing to signal and no exit to read. \
         resume its held threads and let it finish, or end it from outside"
    )]
    NotOurProcess {
        /// the session that was asked
        session: crate::session::SessionId,
    },

    /// a detach was asked of a program bpd started rather than attached to
    #[error(
        "{session} is a program bpd started, and bpd detaches only from a \
         program it attached to: one it started is ended with its session. \
         end the session, or resume its threads and let it finish"
    )]
    NotAttached {
        /// the session that was asked
        session: crate::session::SessionId,
    },

    /// a debug script was refused before any of it ran
    ///
    /// examined rather than attempted: a script that cannot be walked, or one
    /// with nowhere to arm its own breakpoint, is answered without touching the
    /// program at all. that is the whole advantage of a step tree over
    /// submitted python — it can be read before it runs
    #[error("this debug script was not run: {reason}")]
    ScriptRefused {
        /// what stood in the way
        reason: crate::script::Refused,
    },

    /// a state was asked for under an id this session never gave out
    ///
    /// the one way a snapshot id fails. it does not go stale — it names a
    /// reading that was already taken rather than a promise to take one — so an
    /// id that resolves to nothing is one this session did not mint, and
    /// answering it from whichever state happened to be nearest would be
    /// comparing something nobody asked about
    #[error(
        "no state of this session is `{id}`. the states it holds are {held:?}. \
         an id is given out by the state query and stays valid for the whole \
         session, so one that resolves to nothing came from somewhere else"
    )]
    NoSuchSnapshot {
        /// the id that was asked for
        id: crate::query::SnapshotId,
        /// the ids this session holds
        held: Vec<String>,
    },

    /// a step that is not a step in named a call to step into
    #[error(
        "a {kind} was asked to go into one call of the line, and only a step in \
         goes into a call. ask for a step in with the target"
    )]
    TargetedStepNotIn {
        /// the kind of step that was asked for
        kind: crate::StepKind,
    },

    /// a step into one call of the line named a call the line does not make
    ///
    /// checked against the calls the line makes before the thread is let go,
    /// because a target that matches no call is a step in that never enters
    /// anything and lands where a step over does while claiming otherwise
    #[error(
        "the held line makes no call at offset {target} that a step can go into. \
         the calls it makes are at offsets {offered:?}: ask for them and name one"
    )]
    NoSuchStepTarget {
        /// the offset that was named
        target: u32,
        /// the offsets of the calls the line does make
        offered: Vec<u32>,
    },

    /// the agent understood the request and would not answer it
    ///
    /// not a failure of `bpd`'s machinery: answering would have meant guessing
    /// what was meant about the program
    #[error("{reason}")]
    Refused {
        /// what stood in the way
        reason: Refusal,
    },
}
