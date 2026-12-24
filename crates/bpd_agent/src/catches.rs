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
//! ## what bpd runs here is bpd's
//!
//! everything this module runs inside the hook — reading the frame, the
//! condition, the log message, the arguments, the stop — runs with the
//! thread's tracing count raised, as cpython raises it around a monitoring
//! callback and around a python audit hook ("disallow tracing in hooks", in
//! `Python/sysmodule.c`). a condition is python, and its frames would otherwise
//! deliver events to a step the program was making and to the program's
//! breakpoints. and nothing that goes wrong here is handed to the program: the
//! audited call goes ahead, and the failure is said to the client as a
//! [`bpd_core::Missed`]
//!
//! ## what is never caught
//!
//! an event bpd raised itself, which is any event on a thread that is inside
//! one of bpd's monitoring callbacks, inside a stop, evaluating a condition, or
//! is a thread of the agent's own — see [`Ours`]. and an event whose innermost
//! frame is the bootstrap or the launcher running the program, which is how
//! bpd started it — except the print of an uncaught exception, which bpd makes
//! on the program's behalf and cpython makes for a program it runs itself; see
//! [`the_programs_own`]
//!
//! everything else is the program's. an event with no python frame on the
//! thread — a thread started on a builtin, an `atexit` callback that is one —
//! is held like any other, at no line. an event a subinterpreter raises is not
//! held, because the thread is that interpreter's: it is said instead — see
//! [`raised_in_a_subinterpreter`]

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use bpd_core::catch::{self, Named, Release};
use bpd_core::{
    Arming, CatchResolved, Catchpoint, Detail, LogRecord, Missed, StopReason, Uncatchable,
};
use bpd_protocol::message::FromAgent;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};

use crate::conditions::{self, Asked, Fired, Place, Plan};
use crate::{attach, events, frames, session, sources, unwinds, values};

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

    /// whether this thread is making, at the program's entry, an event that is
    /// the program's — see [`the_programs_own`]
    static PROGRAMS_OWN: Cell<bool> = const { Cell::new(false) };

    /// the module this thread is held at the `import` event of, for as long as
    /// it is held there
    static IMPORTING: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// the module this thread is held at the `import` event of, if it is
///
/// the program's import of it has begun and not yet run anything: cpython
/// raises `import` before the module exists. see [`crate::stdlib`]
pub(crate) fn held_importing() -> Option<String> {
    IMPORTING.with(|importing| importing.borrow().clone())
}

/// the subinterpreter events already said, by interpreter and event, since the
/// catchpoints were last set — see [`raised_in_a_subinterpreter`]
static SAID_ELSEWHERE: Mutex<Option<HashSet<(i64, String)>>> = Mutex::new(None);

#[expect(unsafe_code, reason = "a C api the ffi crate does not declare")]
unsafe extern "C" {
    /// `threading.get_ident()`, which is this. read natively because the
    /// hook's failure path must not be one more thing that can fail
    fn PyThread_get_thread_ident() -> std::ffi::c_ulong;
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

/// a stretch of the bootstrap's work that is the program's
#[derive(Debug)]
pub(crate) struct ProgramsOwn(());

/// mark what the bootstrap does next as done for the program, until dropped
///
/// what an event raised with the bootstrap innermost is, ordinarily, is bpd
/// starting the program, and it is not caught. the print of an uncaught
/// exception is the one thing the bootstrap does that cpython does for a
/// program it runs itself — `sys.excepthook` is raised from `_PyErr_PrintEx`
/// in `Python/pythonrun.c`, with no frame of the program's left — so an event
/// raised while it prints is the program's, at no line
pub(crate) fn the_programs_own() -> ProgramsOwn {
    PROGRAMS_OWN.with(|flag| flag.set(true));
    ProgramsOwn(())
}

impl Drop for ProgramsOwn {
    fn drop(&mut self) {
        PROGRAMS_OWN.with(|flag| flag.set(false));
    }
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
    // the agent's own build's platform rather than `sys.platform`, which the
    // program can rebind: the agent is compiled for the platform it runs on
    let compiled_without = crate::compiled::without(version.minor, std::env::consts::OS);
    let release = Release {
        major: version.major,
        minor: version.minor,
        platform: std::env::consts::OS,
        compiled_without: compiled_without.as_deref().unwrap_or(&[]),
    };
    let mut table = Table::default();
    let mut resolved = Vec::with_capacity(requested.len());
    let mut seen = std::collections::BTreeSet::new();

    for catchpoint in requested {
        let arming = if let Err(reason) = &compiled_without
            && !catchpoint.custom
        {
            Arming::Refused {
                reason: Uncatchable::BuildUnread {
                    reason: reason.clone(),
                },
            }
        } else if seen.insert(catchpoint.id) {
            arm(python, &catchpoint, release, &mut table)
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
    *said_elsewhere() = None;
    ARMED.store(any, Ordering::Relaxed);
    resolved
}

fn said_elsewhere() -> std::sync::MutexGuard<'static, Option<HashSet<(i64, String)>>> {
    SAID_ELSEWHERE
        .lock()
        .expect("the subinterpreter memory is only held for a set operation, which does not panic")
}

/// arm one catchpoint into `table`, or say why it is not armed
fn arm(
    python: Python<'_>,
    catchpoint: &Catchpoint,
    release: Release<'_>,
    table: &mut Table,
) -> Arming {
    let covers = match catch::covered(catchpoint, release) {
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
            interpreter: format!("{}.{}", release.major, release.minor),
            evaluation,
        }
    }
}

/// the catchpoints a name covers, from the table, smallest id first
fn named(event: &str) -> Vec<Arc<Armed>> {
    TABLE
        .read()
        .expect("the catchpoint lock is only held for a map lookup or a swap, which do not panic")
        .as_ref()
        .map_or_else(Vec::new, |table| table.matching(event))
}

/// what the catchpoints this event decides do about it
///
/// called by the audit hook for every event while a catchpoint is armed, with
/// the GIL held. `arguments` is the tuple cpython raised the event with
///
/// nothing here fails into the program. the audited call goes ahead whatever
/// bpd does or fails to do, and a failure is said to the client instead
pub(crate) fn saw(python: Python<'_>, event: &str, arguments: Option<&Bound<'_, PyAny>>) {
    // what a restart lets go of runs the program's finalisers, and what they do is
    // the program's whatever is running them
    let letting_go = unwinds::letting_go();
    if is_ours() && !letting_go {
        return;
    }
    let matching = named(event);
    if matching.is_empty() {
        return;
    }
    // counted as a monitoring callback is, because a catch is a stop and a
    // thread let go from one puts the instrumentation back on its way out: a
    // detach that freed the tool id under it would raise into the program
    let Some(_inside) = events::Inside::enter() else {
        return;
    };

    let _ours = ours();
    // SAFETY: reads the calling thread's identity and takes nothing
    #[expect(unsafe_code, reason = "see the extern block above")]
    let ident = unsafe { PyThread_get_thread_ident() };
    // `unsigned long`, which is 32 bits on windows and 64 everywhere else
    #[cfg(windows)]
    let thread = u64::from(ident);
    #[cfg(not(windows))]
    let thread = ident;
    let catchpoints: Vec<u32> = matching.iter().map(|armed| armed.plan.id).collect();
    let failed = |error: &PyErr, holding: bool| Missed::Failed {
        catchpoints: catchpoints.clone(),
        event: event.to_string(),
        thread,
        error: conditions::capture(python, error),
        holding,
    };

    let said = held_as_a_callback_would_be(|| {
        let half_way = match unwinds::half_way(python) {
            Ok(half_way) => half_way,
            Err(error) => return Some(failed(&error, false)),
        };
        if letting_go || half_way {
            return Some(Missed::WhileRestarting {
                catchpoints: catchpoints.clone(),
                event: event.to_string(),
                thread,
                finalising: letting_go,
            });
        }
        // an unwind that was lost without bpd being told is said before anything
        // is decided, because the next stop is of a program that is past it
        let lost = unwinds::before(python, None, || {
            crate::held::Inside::Unmovable(bpd_core::HeldIn::NoEvent)
        });
        if let Err(error) = lost {
            return Some(failed(&error, true));
        }
        let reason = match decide(python, event, arguments, &matching) {
            Ok(Some(reason)) => reason,
            Ok(None) => return None,
            Err(error) => return Some(failed(&error, false)),
        };
        // a catch is a hold like any other, and one made in a `finally` a
        // retry's exception runs on its way out takes that retry off and says so
        let taken_off = match crate::left_armed_here(python) {
            Ok(taken_off) => taken_off,
            Err(error) => return Some(failed(&error, false)),
        };
        let importing = if event == "import" {
            importing_name(arguments)
        } else {
            None
        };
        IMPORTING.with(|held| *held.borrow_mut() = importing);
        let held = session::stop_taking_off(python, taken_off, thread, reason);
        IMPORTING.with(|held| *held.borrow_mut() = None);
        held.err().map(|error| failed(&error, true))
    });
    if let Some(missed) = said {
        attach::send(&FromAgent::Missed { missed });
    }
}

/// the module an `import` event names: its first argument, cpython's `str`
fn importing_name(arguments: Option<&Bound<'_, PyAny>>) -> Option<String> {
    arguments?.get_item(0).ok()?.extract().ok()
}

/// a catchpoint's name covers an event a subinterpreter raised
///
/// called by the audit hook on that interpreter's thread, with that
/// interpreter's thread state, so nothing here touches a python object: the
/// table is native and so is the connection. the conditions are not asked —
/// they are compiled into the main interpreter's objects — and nothing is held
///
/// said once per interpreter and event until the catchpoints are set again,
/// because an interpreter in a loop raises its events as often as the main
/// one does, and the client needs the fact rather than the count
pub(crate) fn raised_in_a_subinterpreter(event: &str) {
    if !armed() {
        return;
    }
    let matching = named(event);
    if matching.is_empty() {
        return;
    }
    // SAFETY: the hook is called with this interpreter's thread state, and
    // both calls read it and take nothing
    #[expect(
        unsafe_code,
        reason = "which interpreter is running is only answered by the C api"
    )]
    let interpreter =
        unsafe { pyo3::ffi::PyInterpreterState_GetID(pyo3::ffi::PyInterpreterState_Get()) };
    let first = said_elsewhere()
        .get_or_insert_with(HashSet::new)
        .insert((interpreter, event.to_string()));
    if first {
        attach::send(&FromAgent::Missed {
            missed: Missed::InASubinterpreter {
                catchpoints: matching.iter().map(|armed| armed.plan.id).collect(),
                event: event.to_string(),
                interpreter,
            },
        });
    }
}

/// run the catchpoints this event decides, and say why to hold the thread if
/// one of them says to
fn decide(
    python: Python<'_>,
    event: &str,
    arguments: Option<&Bound<'_, PyAny>>,
    matching: &[Arc<Armed>],
) -> PyResult<Option<StopReason>> {
    let frame = match frames::innermost(python) {
        Some(frame) if frames::is_entry(&frame)? => {
            if !PROGRAMS_OWN.with(Cell::get) {
                return Ok(None);
            }
            // the bootstrap, printing what the program did not catch: no frame
            // of the program's is left, as there would be none under cpython
            None
        }
        frame => frame,
    };

    let arguments = match arguments {
        Some(arguments) => arguments.clone(),
        None => PyTuple::empty(python).into_any(),
    };
    let at = match &frame {
        Some(frame) => Some(sources::locate(
            frames::filename(&frame.getattr("f_code")?)?,
            frames::line_now(frame)?,
        )),
        None => None,
    };
    let thread = events::thread_ident(python)?;
    let builtins = builtins(python)?;
    let location = conditions::Location {
        file: at.as_ref().map(|at| at.file.as_str()),
        line: at.as_ref().map(|at| at.line),
        thread,
    };

    let mut stopping = Vec::new();
    let mut failure = None;
    {
        let _suppressed = conditions::suppress();
        for armed in matching {
            // a namespace of its own for each, so one condition's walrus is not
            // the next one's `args`
            let namespace = PyDict::new(python);
            namespace.set_item("__builtins__", &builtins)?;
            namespace.set_item("event", event)?;
            namespace.set_item("args", &arguments)?;
            let mut place =
                Place::given(python, namespace.clone().into_any(), namespace.into_any());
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

    let (file, line) = match at {
        Some(at) => (Some(at.file), Some(at.line)),
        None => (None, None),
    };
    Ok(if let Some((catchpoint, raised)) = failure {
        Some(StopReason::CatchFailed {
            catchpoint,
            part: raised.part,
            expression: raised.expression,
            event: event.to_string(),
            file,
            line,
            error: raised.error,
        })
    } else if stopping.is_empty() {
        None
    } else {
        Some(StopReason::Caught {
            catchpoints: stopping,
            event: event.to_string(),
            arguments: read_arguments(python, &arguments)?,
            file,
            line,
        })
    })
}

/// the builtins of the frame that raised the event, or the interpreter's when
/// there is none
///
/// read through the C api rather than imported: an import from inside the hook
/// goes through `builtins.__import__`, which the program can replace
fn builtins(python: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    // SAFETY: called with the GIL held. a new reference, or null with an
    // exception set, which `from_owned_ptr_or_err` takes either way
    #[expect(unsafe_code, reason = "the frame's builtins are a raw call")]
    unsafe {
        Bound::from_owned_ptr_or_err(python, pyo3::ffi::PyEval_GetFrameBuiltins())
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

/// run bpd's work with the thread marked as tracing, as a monitoring callback is
///
/// every other stop is made inside a `sys.monitoring` callback, which cpython
/// calls with the thread's tracing count raised, so nothing bpd runs there —
/// a condition, an evaluation, a read of a property — delivers a monitoring
/// event. a native audit hook is not called that way (cpython raises it around
/// a python one), and without it a catchpoint's condition would be python
/// whose lines a step the program was making stops in
fn held_as_a_callback_would_be<T>(hold: impl FnOnce() -> T) -> T {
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
