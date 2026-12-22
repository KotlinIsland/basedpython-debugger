//! the debug session model, shared by every `bpd` front end
//!
//! two things live here, and nothing else does:
//!
//! - the **vocabulary** that describes a debugged program — stops, breakpoints,
//!   frames, scopes, values, threads, the exceptions it raises and the refusals
//!   it earns
//! - the **capability surface**, as [`Request`] and [`Response`]: everything a
//!   client can ask of a session, named as data so it can be enumerated
//!
//! [`parity`] is the second of those two enumerated — the surface, the
//! capabilities carried inside it, and the vocabulary a front end uses to say
//! how it reaches one. it enumerates what the debugger **says** as well, because
//! [`Reporting`] having no default bodies forces an implementation to exist and
//! is satisfied by an empty one. it is about this crate's own enums rather than
//! about any protocol, which is why it is here and not in an adapter that would
//! then be the only one it fitted
//!
//! nothing in this crate knows about DAP, MCP, or any wire format. the adapters
//! are thin translations of the types defined here, which is what keeps the
//! front ends at exact feature parity. the serde derives are not a wire format
//! in that sense: they are how one definition of a type reaches the agent
//! without a second definition to convert to

pub mod attribute;
pub mod audit;
pub mod breakpoint;
pub mod catch;
pub mod error;
pub mod exception;
pub mod fact;
pub mod frame;
pub mod jump;
pub mod parity;
pub mod path;
pub mod peer;
pub mod python;
pub mod query;
pub mod recompose;
pub mod refusal;
pub mod replace;
pub mod script;
pub mod session;
pub mod socket;
pub mod source_map;
pub mod spawn;
pub mod stop;
pub mod thread;
pub mod value;
pub mod watch;

pub use attribute::{AccessKind, Accessed, Found, Owner};
pub use breakpoint::{
    Binding, Evaluation, HitCondition, LogRecord, NoArming, Resolved, Site, SourceBreakpoint,
    Suspend, Unbound,
};
pub use catch::{Arming, CatchResolved, Catchpoint, Missed, Release, Uncatchable};
pub use error::{Error, Result};
pub use exception::{PythonError, TracebackFrame};
pub use fact::{Class, Fact, Facts, Limit, Mutation, Observed, Silence, Silent, Stability};
pub use frame::{
    Coverage, Depth, Frame, FrameId, FrameKind, Kept, NO_LINE, Retainer, Retainers, Scheduling,
    Scope, TASK_NOT_SEEN, Trail, Visited, caught_at, place,
};
pub use jump::{
    Access, Address, Again, Blocked, Discarded, HeldIn, Holds, Jump, Jumped, Reset, Restarted,
    Restarting, Retrying, Suspendable, Through, Unresettable, Unrestartable, Unwinding,
    WHAT_READING_THE_BYTECODE_COSTS, Whose, discarding_told,
};
pub use parity::{Carried, Facet, Naming, Reach, Told, ran, ran_as, say, surface};
pub use peer::peer_is_gone;
pub use query::{
    Answer, Appeared, Changed, Difference, FrameState, Frames, Moved, NotCompared, NotRead,
    QueryPart, ScopeState, Seen, Side, Snapshot, SnapshotId, Source, State, StateQuery, Subject,
    Taken, Unverified, Wanted, WhyNot, difference,
};
pub use recompose::{
    Cause, Disposed, Key, Location, Origin, Recomposed, Recompositions, TraceRecord,
};
pub use refusal::Refusal;
pub use replace::{
    Divergence, LiveFrame, Rebound, Remapped, Replaced, Replacement, Replacements, StillRunning,
    Unreplaceable,
};
pub use script::{
    Answered, At, Bound, Budget, Did, Disarmed, Halted, Landed, Outcome, Place, Predicate, Record,
    Script, Step, Transcript,
};
pub use session::{
    Addressed, ArmedClass, ClassFound, ContextLayer, ExceptionBreakpoints, ExceptionClass, Exit,
    Forwarded, HandleError, Joined, JustMyCode, Reporting, Request, Response, Running, SessionId,
    Shadowed, Stack, StepInTarget, TemplateContext, Threads, Variables, WorldStopped, exit_code,
    instance, only_session, only_stop,
};
pub use source_map::{Located, MapError, MappedFile, Mapping, Run, SourceMap, Unmapped};
pub use spawn::{Blindspot, Brief, Spawn, Verdict};
pub use stop::{
    Abandoned, Holding, Midway, Mode, Part, Reported, StepKind, Stop, StopReason, TakenOff,
};
pub use thread::{Progress, ThreadState, Where, Which};
pub use value::{Content, Detail, Entry, Evaluated, Omitted, Pair, Repr, Selection, Value};
pub use watch::{
    Change, DataBreakpoint, Held, Holder, Hop, Target, Unheld, Unholdable, Unwatchable,
    WatchAccess, Watchable, Write,
};

/// the environment variable `bpd dap --connect` reads the token it presents
/// to its client from
///
/// here rather than in the adapter, because the engine is what keeps it out of
/// the program's environment and the probe here keeps it from the interpreter's,
/// and two copies of a variable's name is one copy too many. it is in the
/// environment rather than on a command line so that `ps` does not show it
pub const DAP_TOKEN_VARIABLE: &str = "BPD_DAP_TOKEN";

/// the environment variable that starts bpd as a launcher, holding what the
/// launcher is to do
///
/// a program that inherited it could not run a `bpd` of its own, which is why
/// it is one of [`WITHHELD`]
pub const LAUNCHER_VARIABLE: &str = "BPD_AS_LAUNCHER";

/// the variables bpd reads for itself, which no interpreter it starts sees
///
/// the program, and the interpreter asked what it is before there is one
pub const WITHHELD: [&str; 2] = [DAP_TOKEN_VARIABLE, LAUNCHER_VARIABLE];
