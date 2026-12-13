//! catchpoints: holding the program inside the audit hook
//!
//! cpython calls an audit hook **before** the thing being audited happens, on
//! the thread doing it, with that thread's python frames intact. so a hold in
//! the hook is a hold with the file not yet open, the connection not yet made
//! and the module's body not yet run — which is what a catchpoint promises. the
//! measurements that decided it, including a hold inside an import, are in
//! `docs/development/catchpoints.md`
//!
//! ## what costs what
//!
//! the hook is called for **every** event the process raises, and an ordinary
//! program raises hundreds of thousands a second — bpd's own reads of a frame
//! raise `object.__getattr__`. so with no catchpoint set, the whole of this
//! module is [`armed`], one relaxed load. with one set, it is that, two
//! thread-local reads, and a hash lookup of the event's name; nothing reaches
//! for the interpreter until a catchpoint names the event
//!
//! ## what is never caught
//!
//! an event bpd raised itself, which is any event on a thread that is inside
//! one of bpd's monitoring callbacks, inside a stop, evaluating a condition, or
//! is a thread of the agent's own — see [`Ours`]. the rest are the program's
//! own and are caught wherever they are raised, with three exceptions that are
//! each a place where there is no program to hold: an event with no python
//! frame on the thread, one whose innermost frame is the bootstrap or the
//! launcher running the program, and one raised in a subinterpreter, whose
//! frames bpd does not debug

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use bpd_core::catch::{self, Named};
use bpd_core::{Arming, CatchResolved, Catchpoint, Detail, LogRecord, StopReason, Uncatchable};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};

use crate::conditions::{self, Asked, Fired, Place, Plan};
use crate::{events, frames, session, sources, values};

/// whether any catchpoint is armed
///
/// the hook's first question about catching, and with nothing set its last
static ARMED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// how deep this thread is in work of bpd's own
    ///
    /// a count rather than a flag, because the work nests: a stop is made from
    /// inside a monitoring callback, and a condition is evaluated inside a stop
    static OURS: Cell<u32> = const { Cell::new(0) };
}

/// one catchpoint, as the hook decides it
#[derive(Debug)]
struct Armed {
    plan: Plan,
    /// the event as the client named it, kept for a family's prefix
    named: String,
}

impl Armed {
    fn named(&self) -> Named<'_> {
        Named::read(&self.named).expect("only a name that read as one is armed")
    }
}

/// every armed catchpoint, by the event it names
#[derive(Debug, Default)]
struct Table {
    exact: HashMap<String, Vec<Arc<Armed>>>,
    families: Vec<Arc<Armed>>,
}

impl Table {
    /// the catchpoints this event decides, smallest id first
    fn matching(&self, event: &str) -> Vec<Arc<Armed>> {
        let mut matching: Vec<Arc<Armed>> = self.exact.get(event).cloned().unwrap_or_default();
        matching.extend(
            self.families
                .iter()
                .filter(|armed| armed.named().matches(event))
                .cloned(),
        );
        matching.sort_unstable_by_key(|armed| armed.plan.id);
        matching
    }
}

static TABLE: RwLock<Option<Table>> = RwLock::new(None);

/// whether a catchpoint is armed — the hook's whole cost when none is
pub(crate) fn armed() -> bool {
    ARMED.load(Ordering::Relaxed)
}

/// a stretch of work that is bpd's rather than the program's
///
/// every event this thread raises until it is dropped is one bpd raised, and
/// none of them is caught
#[derive(Debug)]
pub(crate) struct Ours(());

/// mark this thread's work as bpd's until the guard is dropped
pub(crate) fn ours() -> Ours {
    OURS.with(|depth| depth.set(depth.get() + 1));
    Ours(())
}

impl Drop for Ours {
    fn drop(&mut self) {
        OURS.with(|depth| depth.set(depth.get() - 1));
    }
}

/// whether the event being raised on this thread is one of bpd's own
fn is_ours() -> bool {
    OURS.with(Cell::get) > 0 || conditions::evaluating()
}

/// replace the whole catchpoint set, and say how each one was armed
///
/// the expressions are compiled here, with the GIL held and outside the lock,
/// for the reason a breakpoint's are: compiling raises the `compile` event, and
/// the hook reads this table
///
/// every catchpoint is compiled afresh, so a set starts every hit count again
pub(crate) fn set(python: Python<'_>, requested: Vec<Catchpoint>) -> Vec<CatchResolved> {
    let _ours = ours();
    let version = python.version_info();
    let mut table = Table::default();
    let mut resolved = Vec::with_capacity(requested.len());
    let mut seen = std::collections::BTreeSet::new();

    for catchpoint in requested {
        let arming = if seen.insert(catchpoint.id) {
            arm(
                python,
                &catchpoint,
                version.major,
                version.minor,
                &mut table,
            )
        } else {
            Arming::Refused {
                reason: Uncatchable::SameId,
            }
        };
        resolved.push(CatchResolved {
            id: catchpoint.id,
            arming,
        });
    }

    let any = !table.exact.is_empty() || !table.families.is_empty();
    *TABLE.write().expect(
        "the catchpoint lock is only held for a map lookup or a swap, which do not panic",
    ) = any.then_some(table);
    ARMED.store(any, Ordering::Relaxed);
    resolved
}

/// arm one catchpoint into `table`, or say why it is not armed
fn arm(
    python: Python<'_>,
    catchpoint: &Catchpoint,
    major: u8,
    minor: u8,
    table: &mut Table,
) -> Arming {
    let covers = match catch::covered(catchpoint, major, minor) {
        Ok(covers) => covers,
        Err(reason) => return Arming::Refused { reason },
    };
    let plan = Plan::of(
        python,
        Asked {
            whose: &format!("catchpoint {}", catchpoint.id),
            id: catchpoint.id,
            condition: catchpoint.condition.as_deref(),
            hits: catchpoint.hits,
            log: catchpoint.log.as_deref(),
            suspend: catchpoint.suspend,
        },
    );
    let plan = match plan {
        Ok(plan) => plan,
        Err(invalid) => {
            return Arming::Refused {
                reason: invalid.uncatchable(),
            };
        }
    };
    let evaluation = plan.evaluation();
    let armed = Arc::new(Armed {
        plan,
        named: catchpoint.event.clone(),
    });
    match armed.named() {
        Named::Exactly(name) => table
            .exact
            .entry(name.to_string())
            .or_default()
            .push(Arc::clone(&armed)),
        Named::Family(_) => table.families.push(Arc::clone(&armed)),
    }
    if catchpoint.custom {
        Arming::Unchecked { evaluation }
    } else {
        Arming::Armed {
            covers,
            interpreter: format!("{major}.{minor}"),
            evaluation,
        }
    }
}

/// what the catchpoints this event decides do about it
///
/// called by the audit hook for every event while a catchpoint is armed, with
/// the GIL held. `arguments` is the tuple cpython raised the event with
///
/// # errors
///
/// when bpd could not read the frame or the arguments it decides from. the
/// hook raises it into the audited call, as an error inside a monitoring
/// callback is raised into the line it was called for: the alternative is a
/// catchpoint that silently did not decide
pub(crate) fn saw(
    python: Python<'_>,
    event: &str,
    arguments: Option<&Bound<'_, PyAny>>,
) -> PyResult<()> {
    if is_ours() {
        return Ok(());
    }
    let matching = match TABLE
        .read()
        .expect("the catchpoint lock is only held for a map lookup or a swap, which do not panic")
        .as_ref()
    {
        Some(table) => table.matching(event),
        None => return Ok(()),
    };
    if matching.is_empty() {
        return Ok(());
    }
    // counted as a monitoring callback is, because a catch is a stop and a
    // thread let go from one puts the instrumentation back on its way out: a
    // detach that freed the tool id under it would raise into the program
    let Some(_inside) = events::Inside::enter() else {
        return Ok(());
    };

    let _ours = ours();
    decide(python, event, arguments, &matching)
}

/// run the catchpoints this event decides, and hold the thread if one says to
fn decide(
    python: Python<'_>,
    event: &str,
    arguments: Option<&Bound<'_, PyAny>>,
    matching: &[Arc<Armed>],
) -> PyResult<()> {
    let Some(frame) = innermost(python) else {
        return Ok(());
    };
    if frames::is_entry(&frame)? {
        return Ok(());
    }

    let arguments = match arguments {
        Some(arguments) => arguments.clone(),
        None => PyTuple::empty(python).into_any(),
    };
    let file: String = frame.getattr("f_code")?.getattr("co_filename")?.extract()?;
    let at = sources::locate(file, frames::line_now(&frame)?);
    let thread = events::thread_ident(python)?;

    let namespace = PyDict::new(python);
    // the builtins of the frame that raised it, read off the frame rather than
    // imported: an import from inside the hook goes through
    // `builtins.__import__`, which the program can replace
    namespace.set_item("__builtins__", frame.getattr("f_builtins")?)?;
    namespace.set_item("event", event)?;
    namespace.set_item("args", &arguments)?;
    let location = conditions::Location {
        file: &at.file,
        line: at.line,
        thread,
    };

    let mut stopping = Vec::new();
    let mut failure = None;
    {
        let _suppressed = conditions::suppress();
        let mut place = Place::given(python, namespace.clone().into_any(), namespace.into_any());
        for armed in matching {
            match armed.plan.fire(python, &mut place, &location)? {
                Fired::Nothing | Fired::Passed => {}
                Fired::Stop => stopping.push(armed.plan.id),
                Fired::Logged(record) => session::log(LogRecord {
                    caught: Some(event.to_string()),
                    ..record
                }),
                Fired::Failed(raised) => {
                    failure = Some((armed.plan.id, raised));
                    break;
                }
            }
        }
    }

    let reason = if let Some((catchpoint, raised)) = failure {
        StopReason::CatchFailed {
            catchpoint,
            part: raised.part,
            expression: raised.expression,
            event: event.to_string(),
            file: at.file,
            line: at.line,
            error: raised.error,
        }
    } else if stopping.is_empty() {
        return Ok(());
    } else {
        StopReason::Caught {
            catchpoints: stopping,
            event: event.to_string(),
            arguments: read_arguments(python, &arguments)?,
            file: at.file,
            line: at.line,
        }
    };
    // a catch is a hold like any other, and one made in a `finally` a retry's
    // exception runs on its way out takes that retry off and says so
    let taken_off = crate::left_armed_here(python)?;
    held_as_a_callback_would_be(|| session::stop_taking_off(python, taken_off, thread, reason))
}

/// the innermost python frame of this thread, or `None` when it has none
///
/// read through `PyEval_GetFrame` rather than `sys._getframe`, which would
/// raise an audit event of its own from inside the hook that is deciding one
fn innermost(python: Python<'_>) -> Option<Bound<'_, PyAny>> {
    // SAFETY: called with the GIL held, on the thread whose frame it is. the
    // frame is a borrowed reference owned by the thread's frame chain, which
    // outlives this call, and `from_borrowed_ptr_or_opt` takes a reference of
    // its own. null — no python frame — is the `None`
    #[expect(
        unsafe_code,
        reason = "reading the frame without raising `sys._getframe` is a raw call"
    )]
    unsafe {
        Bound::from_borrowed_ptr_or_opt(python, pyo3::ffi::PyEval_GetFrame().cast())
    }
}

/// whether the hook is running in the main interpreter
///
/// a C audit hook is the runtime's, so a subinterpreter calls it too. bpd's
/// monitoring, its frames and every object it holds are the main
/// interpreter's, and a hold made with them on another interpreter's thread
/// would be reading one interpreter's state with another's objects
pub(crate) fn in_the_main_interpreter() -> bool {
    // SAFETY: both take nothing and read the runtime's state for the calling
    // thread, which an audit hook is always called with
    #[expect(
        unsafe_code,
        reason = "which interpreter is running is only answered by the C api"
    )]
    unsafe {
        pyo3::ffi::PyInterpreterState_Get() == pyo3::ffi::PyInterpreterState_Main()
    }
}

/// run a hold with the thread marked as tracing, as a monitoring callback is
///
/// every other stop is made inside a `sys.monitoring` callback, which cpython
/// calls with the thread's tracing count raised, so nothing the stop runs —
/// an evaluation, a read of a property — delivers a monitoring event. an audit
/// hook is not called that way, and a stop made in one without it would be a
/// stop where an evaluation runs into the program's breakpoints
fn held_as_a_callback_would_be(hold: impl FnOnce() -> PyResult<()>) -> PyResult<()> {
    // SAFETY: the GIL is held, so the thread state is this thread's and is
    // attached. the two calls are paired around the hold on every path out of
    // it, which is all `PyThreadState_EnterTracing` asks
    #[expect(
        unsafe_code,
        reason = "the tracing count is only reachable through the C api"
    )]
    let state = unsafe {
        let state = pyo3::ffi::PyThreadState_Get();
        pyo3::ffi::PyThreadState_EnterTracing(state);
        state
    };
    let held = hold();
    // SAFETY: the same thread state, still this thread's: a hold gives the GIL
    // back and takes it again on the same thread
    #[expect(unsafe_code, reason = "see above")]
    unsafe {
        pyo3::ffi::PyThreadState_LeaveTracing(state);
    }
    held
}

/// the event's arguments, read the way a variable is
fn read_arguments(
    python: Python<'_>,
    arguments: &Bound<'_, PyAny>,
) -> PyResult<Vec<bpd_core::Value>> {
    let mut reader = values::Reader::new(python, Detail::default());
    let mut read = Vec::new();
    for (index, argument) in arguments.try_iter()?.enumerate() {
        read.push(reader.read(&argument?, &format!("args[{index}]"))?);
    }
    Ok(read)
}
