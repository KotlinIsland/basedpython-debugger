//! a restart in flight, which is a thing that happens over three events
//!
//! restarting a frame is not a jump and cannot be done while a thread is held.
//! the interpreter has to actually **run** for a fresh frame to exist, so the
//! operation is arranged inside the stop that asked for it, the thread is let
//! go, and what it does next is watched for:
//!
//! 1. the frame was moved to a clean exit before the thread was let go, so
//!    it **returns**. that move is an `f_lineno` jump like any other and runs no
//!    block's cleanup: a `with` the frame was inside gets no `__exit__` and a
//!    `try` gets no `finally` — measured with a plain class context manager, two
//!    `__enter__` and one `__exit__`
//! 2. the caller is executing again, and the first `LINE` event in it is where
//!    the rewind is made. it has to be a line event: cpython answers `can only
//!    jump from a 'line' trace event` to anything else, which is why the request
//!    refused a call the caller has no statement after
//! 3. the caller re-executes the call line, the interpreter builds a frame that
//!    has never run, and the thread is held at its first line
//!
//! ## which frame, not which code object
//!
//! every identity here is a frame object compared with `is`, and every reference
//! is **strong**, for the reason [`crate::steps`] holds one: the address of a
//! freed frame is handed straight to the next one, so a recursive call would
//! look like the frame that was being watched for
//!
//! step 3 is the one that needs two things rather than one. a fresh frame is
//! recognised by its code object **and** by its `f_back` being the caller that
//! was rewound — a recursion that enters the same code object from somewhere
//! else is not the frame this call made
//!
//! ## the rewind wins the line it is made on
//!
//! the rewind happens at a `LINE` event, before that line runs, and the line
//! then does not run at all. so it is decided **before** the breakpoints on that
//! line are: a breakpoint that fired there would be reporting the program at a
//! line it never executed. the landing is decided with the steps instead, where
//! a breakpoint on the same line wins — there the line really is about to run

use std::cell::RefCell;
use std::sync::Arc;

use bpd_core::{Abandoned, Midway, StopReason, TakenOff};
use pyo3::prelude::*;

use crate::armed::{self, Interest};
use crate::conditions::{Plan, capture};
use crate::{events, frames, session, sources};

/// one thread's restart, held on that thread
#[derive(Debug)]
struct Restart {
    /// the interpreter's identity for the thread, which keys the interest
    thread: u64,
    /// the caller frame the rewind is made in
    caller: Py<PyAny>,
    /// the line of the caller to rewind to, in the interpreter's own numbering
    ///
    /// the breakpoint table and `f_lineno` are both keyed by the line the
    /// interpreter has, which for a basedpython build is not the line reported
    call_line: u32,
    /// the offset the caller's line was read from
    ///
    /// carried so that the landing can be **compared** rather than assumed. the
    /// caller is suspended in a call when the analysis runs, so its destination
    /// is the one thing about this operation that cannot be verified before the
    /// frame is forced out — it is verified here instead
    from: u32,
    /// `co_qualname` of what is being restarted, for the stop that says so
    function: String,
    /// where the caller's line loads what it calls from
    callee: crate::bytecode::Callee,
    /// what that held when the restart was decided, which the move checks the
    /// name still holds — see [`crate::frames::still_the_call`]
    calls: Py<PyAny>,
    /// the caller's call instruction
    ///
    /// the fresh frame is the call's only when the caller is at this
    /// instruction as it begins. anything else the line runs that starts a
    /// frame of the same code — a finaliser a store on the line sets off — is
    /// at another
    call_offset: u32,
    /// the stop that arranged it, for the stop that takes it off
    arranged_at: u64,
    /// the code object the fresh frame runs
    code: Py<PyAny>,
    /// the breakpoints the answer named as passed over, as they were asked for
    ///
    /// one bound since is not among them, and it fires — see [`Plan::asks_the_same`]
    passing: Vec<Arc<Plan>>,
    /// the code objects it has armed, so they can be put back as they were
    watching: Vec<Py<PyAny>>,
    /// how far along it is
    phase: Phase,
}

/// how far along a restart is
#[derive(Debug)]
enum Phase {
    /// a retry: the exception is propagating, and the rewind is made at the
    /// caller's handler line once it has arrived there
    Propagating(Propagating),
    /// waiting for a line event in the caller, which is where the rewind is made
    Rewinding {
        /// whether the frame that was forced out has returned
        ///
        /// its locals are released after its `PY_RETURN`, with the caller still at the
        /// call, so a finaliser of the same code begins where that frame did
        gone: bool,
    },
    /// the caller was rewound; waiting for the frame its call builds
    ///
    /// the line runs again here, and the program can make it do something else
    /// than it was checked to: a finaliser a store on it sets off, another
    /// thread. so every way the caller can go on without the call building the
    /// frame is watched for and ends the restart truthfully — a frame of other
    /// code begun at the call, the line raising, the caller going on to another
    /// line or returning — rather than leaving it armed and reporting a later,
    /// unrelated call of the function as the restart
    Entering,
    /// the fresh frame exists; waiting for the first line of it
    Landing {
        /// the frame itself, so a recursive call is not mistaken for it
        frame: Py<PyAny>,
    },
}

/// a retry's exception on its way to the caller
///
/// the frame being retried is directly below the caller — that was checked —
/// so the exception's arrival in the caller **is** it leaving that frame, and
/// that is the event read: a `PY_UNWIND` of the frame, with the same exception.
/// what else can happen to it is the frame returning instead, because something
/// on the way caught it, or a different exception leaving it
#[derive(Debug)]
struct Propagating {
    /// the frame being retried
    frame: Py<PyAny>,
    /// the exception that was let go
    exception: Py<PyAny>,
    /// whether it has reached the caller yet
    arrival: Arrival,
    /// the handler's line event, as the bytecode was read to deliver it
    handler_offset: u32,
}

/// whether a retry's exception has reached the caller
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    /// it is still in the frames above
    NotYet,
    /// it left the frame being retried, into the caller
    Arrived,
}

thread_local! {
    /// the restart this thread is making, if it is making one
    static RESTART: RefCell<Option<Restart>> = const { RefCell::new(None) };
}

/// whether this thread is restarting a frame
pub(crate) fn armed_here() -> bool {
    RESTART.with(|cell| cell.borrow().is_some())
}

/// what a restart does with the line event it is offered
#[derive(Debug)]
pub(crate) enum Rewind {
    /// this event is not the one a restart is waiting for
    NotMine,
    /// a line of the forced exit, or the line the caller was rewound to
    ///
    /// it runs, and these breakpoints on it are not asked: the answer to the restart
    /// named them as ones it goes by without
    PassedOver(Vec<Arc<Plan>>),
    /// the caller was rewound, and the line this event is for will not run
    Rewound,
    /// the restart cannot complete, and this is what the thread is held with
    Abandoned(StopReason),
}

/// begin a restart on the thread that is about to be let go
///
/// called from inside the stop that asked for it, with the frame already moved
/// to its exit. the caller is the frame the rewind will be made in, and it
/// is `f_back` of the frame that was forced out
#[expect(
    clippy::too_many_arguments,
    reason = "each is one thing the restart was decided against, carried from \
              the stop that decided it to the events that carry it out"
)]
pub(crate) fn arm(
    python: Python<'_>,
    thread: u64,
    arranged_at: u64,
    caller: &Bound<'_, PyAny>,
    call_line: u32,
    from: u32,
    function: String,
    code: &Bound<'_, PyAny>,
    calls: &frames::Call<'_>,
    passing: Vec<Arc<Plan>>,
) -> PyResult<()> {
    // a step in flight on this thread is taken off first, for the reason
    // `steps::arm` takes off a restart: they share one registry entry
    crate::steps::cancel(python)?;

    let mut restart = Restart {
        thread,
        caller: caller.clone().unbind(),
        call_line,
        from,
        function,
        callee: calls.callee.clone(),
        calls: calls.calls.clone().unbind(),
        call_offset: calls.offset,
        arranged_at,
        code: code.clone().unbind(),
        passing,
        watching: Vec::new(),
        phase: Phase::Rewinding { gone: false },
    };
    armed::hold(thread, Interest::default());
    // only the caller, until the rewind has been made. the fresh frame does not
    // exist yet and `PY_START` for the whole program is what would catch it, so
    // it is paid for from the rewind onwards rather than from here
    watch(
        python,
        &mut restart,
        &caller.getattr("f_code")?,
        false,
        false,
    )?;
    // the forced-out frame's return, which is when it stops being the one whose lines
    // are passed over
    watch(python, &mut restart, code, false, true)?;
    RESTART.with(|cell| *cell.borrow_mut() = Some(restart));

    // a line of the caller that has already run told the interpreter never to
    // offer it again, and the rewind is made from one of those
    armed::restart_locations(python)?;
    session::refresh_events(python)
}

/// begin a retry on the thread that is about to be let go
///
/// called from inside the exception stop that asked for it, with nothing
/// moved. what is watched is the frame being retried, for its return, and the
/// caller, for its handler's line; the exception leaving the frame is a
/// `PY_UNWIND`, which is armed process wide for as long as anything is armed
#[expect(
    clippy::too_many_arguments,
    reason = "each is one thing the retry was decided against, carried from \
              the stop that decided it to the events that carry it out"
)]
pub(crate) fn arm_retry(
    python: Python<'_>,
    thread: u64,
    arranged_at: u64,
    frame: &Bound<'_, PyAny>,
    caller: &Bound<'_, PyAny>,
    exception: &Bound<'_, PyAny>,
    line: &crate::bytecode::RetryLine,
    function: String,
    code: &Bound<'_, PyAny>,
    leaving_now: bool,
    calls: &frames::Call<'_>,
    passing: Vec<Arc<Plan>>,
) -> PyResult<()> {
    crate::steps::cancel(python)?;

    let mut restart = Restart {
        thread,
        caller: caller.clone().unbind(),
        call_line: line.line,
        from: line.from,
        function,
        callee: calls.callee.clone(),
        calls: calls.calls.clone().unbind(),
        call_offset: calls.offset,
        arranged_at,
        code: code.clone().unbind(),
        passing,
        watching: Vec::new(),
        phase: Phase::Propagating(Propagating {
            frame: frame.clone().unbind(),
            exception: exception.clone().unbind(),
            arrival: if leaving_now {
                Arrival::Arrived
            } else {
                Arrival::NotYet
            },
            handler_offset: line.handler_offset,
        }),
    };
    armed::hold(thread, Interest::default());
    // the caller for its handler's line, and the frame for its return. one
    // code object when the call is a recursion, and the two asks are joined
    watch(
        python,
        &mut restart,
        &caller.getattr("f_code")?,
        false,
        false,
    )?;
    watch(python, &mut restart, code, false, true)?;
    RESTART.with(|cell| *cell.borrow_mut() = Some(restart));

    armed::restart_locations(python)?;
    session::refresh_events(python)
}

/// take this thread's restart off, wherever it got to, and say what was
///
/// nothing when there is none, so a path that decided to hold the thread for
/// some other reason can call it unconditionally — and every such path does,
/// because one left armed keeps `armed_anywhere()` true and stops the
/// interpreter forgetting a single location for the rest of the run
///
/// what it answers goes on the stop the thread is about to be held in. the
/// client was told the restart was arranged, and a restart taken off without
/// that would leave it believing a frame is about to run again — see
/// [`TakenOff`]
pub(crate) fn cancel(python: Python<'_>) -> PyResult<Option<TakenOff>> {
    let Some(restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    let midway = match &restart.phase {
        Phase::Propagating(_) => Midway::Propagating,
        Phase::Rewinding { .. } => Midway::Returned {
            caller: restart
                .caller
                .bind(python)
                .getattr("f_code")?
                .getattr("co_qualname")?
                .extract()?,
        },
        Phase::Entering | Phase::Landing { .. } => Midway::CallingAgain,
    };
    release(python, &restart)?;
    Ok(Some(TakenOff {
        arranged_at: restart.arranged_at,
        function: restart.function,
        midway,
    }))
}

/// a line is about to run, and a restart may want to rewind instead of it
///
/// asked **before** anything else on the line decides anything, because a
/// rewind means the line does not run — see the module note
pub(crate) fn rewinding(python: Python<'_>) -> PyResult<Rewind> {
    if !armed_here() {
        return Ok(Rewind::NotMine);
    }
    let Some(restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(Rewind::NotMine);
    };
    if matches!(restart.phase, Phase::Landing { .. }) {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(Rewind::NotMine);
    }

    let frame = events::current_frame(python)?;
    if matches!(restart.phase, Phase::Rewinding { gone: false }) && forced_out(&restart, &frame)? {
        let passing = restart.passing.clone();
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(Rewind::PassedOver(passing));
    }
    if !frame.is(restart.caller.bind(python)) {
        // the caller's code object in another frame — a recursion, or another
        // thread's would never reach this thread local at all
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(Rewind::NotMine);
    }

    if matches!(restart.phase, Phase::Entering) {
        return re_executing(python, restart, &frame);
    }

    let moved = match &restart.phase {
        Phase::Propagating(propagating) => {
            let Arrival::Arrived = propagating.arrival else {
                unreachable!(
                    "the frame being retried was checked to be called by the \
                     caller directly, so the caller is suspended in that call \
                     until the frame leaves — by a return, which ends the retry, \
                     or by an unwind, which is its arrival"
                )
            };
            let reached: u32 = frame.getattr("f_lasti")?.extract()?;
            if reached != propagating.handler_offset {
                return Ok(Rewind::Abandoned(abandon(
                    python,
                    &restart,
                    &frame,
                    Abandoned::HandlerElsewhere {
                        expected: propagating.handler_offset,
                        reached,
                    },
                )?));
            }
            if let Some(why) = no_longer_the_call(python, &restart, &frame)? {
                return Ok(Rewind::Abandoned(abandon(python, &restart, &frame, why)?));
            }
            let moved = move_the_caller(&frame, restart.call_line)?;
            if let Ok(thrown) = &moved {
                let retried = propagating.exception.bind(python);
                assert!(
                    thrown.iter().all(|one| one.is(retried)),
                    "a retry's move is made at the handler its own exception \
                     arrived in, so that exception is the only one in flight \
                     above the line it goes back to"
                );
            }
            moved
        }
        Phase::Rewinding { .. } => {
            if let Some(why) = no_longer_the_call(python, &restart, &frame)? {
                return Ok(Rewind::Abandoned(abandon(python, &restart, &frame, why)?));
            }
            let moved = move_the_caller(&frame, restart.call_line)?;
            if let Ok(thrown) = &moved {
                assert!(
                    thrown.is_empty(),
                    "a rewind's move goes back to the start of the line the \
                     caller is past, and cpython refuses a move to a stack that \
                     keeps a slot the frame is not holding — so it pops only \
                     what the line itself pushed, which is never an exception"
                );
            }
            moved
        }
        Phase::Entering | Phase::Landing { .. } => {
            unreachable!("only the two phases that wait on a caller's line reach here")
        }
    };
    if let Err(error) = moved {
        return Ok(Rewind::Abandoned(abandon(
            python,
            &restart,
            &frame,
            Abandoned::Refused {
                error: capture(python, &error),
            },
        )?));
    }

    if let Some(reason) = landed_elsewhere(python, &restart, &frame)? {
        return Ok(Rewind::Abandoned(reason));
    }
    entering(python, restart, &frame)
}

/// give a rewind up when it did not land on the instruction the call's line was read from
fn landed_elsewhere(
    python: Python<'_>,
    restart: &Restart,
    frame: &Bound<'_, PyAny>,
) -> PyResult<Option<StopReason>> {
    // **verified, not assumed** — and no test reaches this, deliberately said
    // here rather than left to be discovered.
    //
    // the argument that it cannot fire: cpython accepts a move only to a
    // candidate whose stack is shallower than or equal to where the frame is
    // (measured — jumping *out* of a `with` works, back *in* answers
    // `incompatible stacks`), and a rewind is made at a `LINE` event, where the
    // operand stack is at a block boundary. so any range start in the middle of
    // an expression is incompatible, which leaves the copies cpython makes of a
    // `finally` body — and those are refused up front by
    // [`bpd_core::Unrestartable::CopiedLine`]
    //
    // it is kept because the argument rests on a measurement of cpython's
    // choice rule rather than on a promise cpython makes, and the cost of being
    // wrong is resuming into a span nobody read. an abandoned restart is a bad
    // outcome; running unchecked code is the outcome this whole feature exists
    // to prevent
    let landed: u32 = frame.getattr("f_lasti")?.extract()?;
    if landed != restart.from {
        return Ok(Some(abandon(
            python,
            restart,
            frame,
            Abandoned::LandedElsewhere {
                expected: restart.from,
                landed,
            },
        )?));
    }
    Ok(None)
}

/// the caller was moved: wait for the frame its call builds
fn entering(
    python: Python<'_>,
    mut restart: Restart,
    caller: &Bound<'_, PyAny>,
) -> PyResult<Rewind> {
    // the fresh frame is caught by `PY_START` for the whole program: a frame
    // that does not exist yet cannot be watched for on its code object
    restart.phase = Phase::Entering;
    armed::wait_for_a_frame(python, restart.thread)?;
    let code = restart.code.bind(python).clone();
    watch(python, &mut restart, &code, false, false)?;
    // and the caller returning, which a call that is its line's last act does
    // with no line event in between
    let caller_code = caller.getattr("f_code")?;
    watch(python, &mut restart, &caller_code, false, true)?;
    RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
    session::refresh_events(python)?;
    Ok(Rewind::Rewound)
}

/// a line event of the caller as it re-executes its line
///
/// one inside the line itself — a call split over source lines has one per
/// argument line — is the line still on its way to the call. one anywhere else
/// is the caller gone on without the call having built the frame, because what
/// the line called this time was native code
///
/// the interpreter does not announce the instruction a move lands on, and it can
/// still announce the **line** before the call is made: a caller whose line is the
/// one its body begins with is sent to its `RESUME`, with the line ahead of it, and
/// a call split over source lines comes back to its own line for the `CALL`. it is
/// one pass of one line either way, so a breakpoint on it is passed over in both
fn re_executing(
    python: Python<'_>,
    restart: Restart,
    caller: &Bound<'_, PyAny>,
) -> PyResult<Rewind> {
    let reached: u32 = caller.getattr("f_lasti")?.extract()?;
    if (restart.from..=restart.call_offset).contains(&reached) {
        let the_call_line = frames::line_now(caller)? == restart.call_line;
        let passing = restart.passing.clone();
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(if the_call_line {
            Rewind::PassedOver(passing)
        } else {
            Rewind::NotMine
        });
    }
    Ok(Rewind::Abandoned(abandon(
        python,
        &restart,
        caller,
        Abandoned::NotCalledAgain,
    )?))
}

/// whether a frame is the one a rewind forced out, on its way to its return
///
/// asked only until that frame has returned. the caller stands at its call until then,
/// and the frame was found to be called directly, so one of the same code that was begun
/// there is that one. it is not true afterwards: the frame's locals are released with the
/// caller still at the call, and a finaliser of the same code begins there too
fn forced_out(restart: &Restart, frame: &Bound<'_, PyAny>) -> PyResult<bool> {
    let python = frame.py();
    let caller = restart.caller.bind(python);
    if !frame.getattr("f_code")?.is(restart.code.bind(python))
        || !frame.getattr("f_back")?.is(caller)
    {
        return Ok(false);
    }
    let at: u32 = caller.getattr("f_lasti")?.extract()?;
    Ok(at == restart.call_offset)
}

/// what the caller's line no longer is, asked at the move and before it
///
/// `None` when it still calls the very object it did when the restart was
/// decided, and still runs to the call without raising — see
/// [`frames::still_the_call`]. **nothing is moved** when it is not: the line is
/// not run again, so nothing it would have called is called
fn no_longer_the_call(
    python: Python<'_>,
    restart: &Restart,
    caller: &Bound<'_, PyAny>,
) -> PyResult<Option<Abandoned>> {
    Ok(frames::still_the_call(
        caller,
        restart.code.bind(python),
        &restart.callee,
        restart.calls.bind(python),
        restart.call_line,
        restart.from,
        restart.call_offset,
    )?
    .map(|reason| Abandoned::NoLongerRestartable { reason }))
}

/// the stop a restart that cannot be finished is held with, and the restart
/// taken off
///
/// `at` is where the thread is held, which is the caller for every reason but
/// the ones met in another frame
fn abandon(
    python: Python<'_>,
    restart: &Restart,
    at: &Bound<'_, PyAny>,
    why: Abandoned,
) -> PyResult<StopReason> {
    let place = frames::describe_where(at)?;
    let reason = StopReason::RestartAbandoned {
        function: restart.function.clone(),
        wanted: reported_line(restart.caller.bind(python), restart.call_line)?,
        file: place.file,
        line: place.line,
        why,
    };
    release(python, restart)?;
    Ok(reason)
}

/// move a caller back to the line of its call, for a rewind or a retry
///
/// the move does two things to the caller besides moving it, and both are put
/// back, because neither is something the program did:
///
/// - it binds every unbound local to `None`, and warns about it into the
///   program's stderr. the line runs again from its start, and a fresh pass
///   over it reads those names as the program left them — `Moved::NotYet` is
///   what the line was checked against. so they are bound first, which keeps
///   cpython quiet, and emptied again after. the rewind used to leave them
///   bound: a caller's local assigned after the call read `None` rather than
///   raising `UnboundLocalError`, and the program was warned about a move it
///   never made
/// - from a `with`'s handler a retry's move leaves the discarded exception as
///   the handled one, which is put back the way every move out of a handler
///   is — see [`crate::handled`]
///
/// the outer result is bpd failing; the inner one is cpython's answer to the
/// move, and what the move threw away when it was taken
fn move_the_caller<'py>(
    caller: &Bound<'py, PyAny>,
    call_line: u32,
) -> PyResult<PyResult<Vec<Bound<'py, PyAny>>>> {
    let python = caller.py();
    let Ok(leaving) = crate::handled::leaving(caller)? else {
        unreachable!(
            "a rewind or a retry is decided only after the caller's data was \
             read through the calibrated layout — that is how it was found to \
             be called directly"
        )
    };
    let place = frames::Place::of(caller)?;
    let unbound: Vec<String> = place
        .unbound()?
        .into_iter()
        .filter(|(scope, _)| *scope == bpd_core::Scope::Local)
        .map(|(_, name)| name)
        .collect();
    let named: Vec<(bpd_core::Scope, String)> = unbound
        .iter()
        .map(|name| (bpd_core::Scope::Local, name.clone()))
        .collect();
    frames::bind_the_unbound(python, &place, &named)?;

    // suppressed for the reason any other jump is: an assignment to `f_lineno`
    // can run the warnings machinery, which is the program's own code
    let moved = {
        let _suppressed = crate::conditions::suppress();
        caller.setattr("f_lineno", call_line)
    };
    let moved = match moved {
        Ok(()) => Ok(leaving.moved(caller)?),
        Err(error) => Err(error),
    };

    // emptied again whether the move was taken or not: a refused move moved
    // nothing, and the handler then runs with the frame as the program left it
    let code = caller.getattr("f_code")?;
    let names: Vec<String> = code.getattr("co_varnames")?.extract()?;
    let keep: Vec<bool> = (0..crate::interpframe::nlocalsplus(&code)?)
        .map(|slot| names.get(slot).is_none_or(|name| !unbound.contains(name)))
        .collect();
    match crate::interpframe::unbind_locals(caller, &keep)? {
        Ok(()) => Ok(moved),
        Err(why) => unreachable!(
            "a rewind or a retry is decided only after the caller's data was \
             read through the calibrated layout and held its own code object — \
             that is how it was found to be called directly — and neither a \
             move nor a propagating exception changes either: {why:?}"
        ),
    }
}

/// this thread entered a frame — the fresh one, if it is the call's own
///
/// the call's own is the one begun by the caller **at its call instruction**,
/// running the frame's code, and called directly. a frame begun anywhere else
/// is not the call: a finaliser a store on the line sets off begins one at the
/// store, and a recursion begins one from another frame. a frame begun at the
/// call that is not the function called directly is the call made to something
/// else, and the restart ends there, held where that frame begins
pub(crate) fn entered_frame(python: Python<'_>) -> PyResult<Option<StopReason>> {
    let Some(mut restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    if !matches!(restart.phase, Phase::Entering) {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }

    let frame = events::current_frame(python)?;
    let caller = restart.caller.bind(python).clone();
    let at_the_call = frame.getattr("f_back")?.is(&caller) && {
        let lasti: u32 = caller.getattr("f_lasti")?.extract()?;
        lasti == restart.call_offset
    };
    if !at_the_call {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }

    let directly = match crate::interpframe::called_directly(&frame, &caller)? {
        Ok(directly) => directly,
        Err(why) => unreachable!(
            "the restart was decided only after the caller's link to the frame \
             it called was read through the calibrated layout, which is how a \
             link is read here: {why:?}"
        ),
    };
    let code = frame.getattr("f_code")?;
    if directly && code.is(restart.code.bind(python)) {
        // the whole program's `PY_START` is not needed once the frame exists
        armed::amend(restart.thread, |interest| interest.entering = false);
        restart.phase = Phase::Landing {
            frame: frame.unbind(),
        };
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        session::refresh_events(python)?;
        return Ok(None);
    }
    Ok(Some(abandon(
        python,
        &restart,
        &frame,
        Abandoned::CalledSomethingElse {
            function: code.getattr("co_qualname")?.extract()?,
            directly,
        },
    )?))
}

/// an exception was raised in a frame of this thread — the caller's line, if
/// it is the caller re-executing it
///
/// the fresh frame was not begun, or the restart would be landing rather than
/// entering, so what raised is the line itself: a load, binding the call's
/// arguments, or native code it called instead. the exception is in flight in
/// the caller, and the thread is held with it
pub(crate) fn raised(
    python: Python<'_>,
    exception: &Bound<'_, PyAny>,
) -> PyResult<Option<StopReason>> {
    let Some(restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    let frame = events::current_frame(python)?;
    if !matches!(restart.phase, Phase::Entering) || !frame.is(restart.caller.bind(python)) {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }
    Ok(Some(abandon(
        python,
        &restart,
        &frame,
        Abandoned::CallRaised {
            error: capture(python, &PyErr::from_value(exception.clone())),
        },
    )?))
}

/// a frame a restart still needs was left before it could finish
///
/// two of them, and neither can be recovered from:
///
/// - the **caller** left before the rewind was made. only an exception can do
///   that: the request refused a call the caller has no statement after, so a
///   caller that returns always runs a line first. **no test reaches it**, and
///   the argument has been wrong twice, so it is written out in full. what runs
///   between the forced return and the caller's next line event is the tail of
///   the call line, and `BESIDE_THE_CALL` permits loads and
///   stack shuffles there as well as stores — so the allow list alone guarantees
///   nothing about raising, which is what an earlier cut of this claimed. what
///   does is the [`crate::bytecode::Namespaces`] gates, and it takes all four of
///   them: `unresolvable` for a name bound nowhere, `unbound_cells` for
///   `LOAD_DEREF`, `unbound_fasts` for `LOAD_FAST_CHECK`, and the two exactness
///   flags for a mapping that runs its own code. the third of those was missing
///   until a caller whose tail read a conditionally-bound local answered
///   `Arranged` and then abandoned as `CallerLeft` — a restart that was never
///   possible, discovered by attempting it. with all four passed the tail runs
///   nothing of the program that raises, and the exception has to come from
///   outside its control flow: a signal handler at the eval breaker, or a
///   `KeyboardInterrupt`
/// - the same variant is also produced from `Phase::Entering` — after the rewind
///   and before the fresh frame's `PY_START` — where the argument above does not
///   apply at all. there the caller is re-executing the call line, which runs
///   the call itself, and anything that raises out of it leaves the caller. that
///   half is reachable by ordinary program behaviour and is not argued away
/// - the **caller** left after the rewind, before the call it was rewound to
///   built a frame. a restart left armed there would never land, and it would
///   keep the whole process's locations un-forgettable for the rest of the run
///
/// the frame that was forced out is gone either way, and a restart that quietly
/// did half of itself is what this exists to prevent
pub(crate) fn left_frame(
    python: Python<'_>,
    unwinding: &Bound<'_, PyAny>,
) -> PyResult<Option<StopReason>> {
    let Some(mut restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    let leaving = events::current_frame(python)?;

    // a retry's exception leaving the frame it retries is its arrival in the
    // caller — the call is direct, so there is nothing between them
    if let Phase::Propagating(propagating) = &mut restart.phase
        && matches!(propagating.arrival, Arrival::NotYet)
        && leaving.is(propagating.frame.bind(python))
    {
        if unwinding.is(propagating.exception.bind(python)) {
            propagating.arrival = Arrival::Arrived;
            RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
            return Ok(None);
        }
        let at = frames::describe_where(&leaving)?;
        let reason = StopReason::RestartAbandoned {
            function: restart.function.clone(),
            wanted: reported_line(restart.caller.bind(python), restart.call_line)?,
            file: at.file,
            line: at.line,
            why: Abandoned::AnotherException {
                error: capture(python, &PyErr::from_value(unwinding.clone())),
            },
        };
        release(python, &restart)?;
        return Ok(Some(reason));
    }

    // `Landing` is not here: the fresh frame exists and leaving the caller
    // cannot happen before it, because the caller is suspended in the call that
    // built it
    let waiting_on_the_caller = matches!(
        restart.phase,
        Phase::Rewinding { .. } | Phase::Entering | Phase::Propagating(_)
    );
    if !waiting_on_the_caller || !leaving.is(restart.caller.bind(python)) {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }

    let at = frames::describe_where(&leaving)?;
    let reason = StopReason::RestartAbandoned {
        function: restart.function.clone(),
        wanted: reported_line(&leaving, restart.call_line)?,
        file: at.file,
        line: at.line,
        why: Abandoned::CallerLeft,
    };
    release(python, &restart)?;
    Ok(Some(reason))
}

/// a frame of a code object a retry watches is returning
///
/// the frame the retry let its exception go from returning, rather than being
/// left by it, means something on the way caught it — an `except`, an
/// `__exit__` that answered true, a `finally` that returned. the program has
/// already gone on the way it decided, and the thread is held where the frame
/// returns, with the caller about to receive its value
pub(crate) fn returned(python: Python<'_>) -> PyResult<Option<StopReason>> {
    let Some(mut restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    let returning = events::current_frame(python)?;
    if matches!(restart.phase, Phase::Rewinding { gone: false })
        && forced_out(&restart, &returning)?
    {
        restart.phase = Phase::Rewinding { gone: true };
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }
    // the caller returning with the call not having built the frame: the call
    // was the line's last act, and what it called this time was native code
    if matches!(restart.phase, Phase::Entering) && returning.is(restart.caller.bind(python)) {
        return Ok(Some(abandon(
            python,
            &restart,
            &returning,
            Abandoned::NotCalledAgain,
        )?));
    }
    let caught = matches!(
        &restart.phase,
        Phase::Propagating(Propagating {
            arrival: Arrival::NotYet,
            frame,
            ..
        }) if returning.is(frame.bind(python))
    );
    if !caught {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }

    let at = frames::describe_where(&returning)?;
    let reason = StopReason::RestartAbandoned {
        function: restart.function.clone(),
        wanted: reported_line(restart.caller.bind(python), restart.call_line)?,
        file: at.file,
        line: at.line,
        why: Abandoned::Caught,
    };
    release(python, &restart)?;
    Ok(Some(reason))
}

/// a line of a code object a restart watches is about to run
///
/// the landing, decided alongside a step's for the reason a step's is: the line
/// really is about to run, so a breakpoint on it is a breakpoint that fired
pub(crate) fn reached_line(python: Python<'_>) -> PyResult<Option<StopReason>> {
    let Some(restart) = RESTART.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };
    let Phase::Landing { frame: landing } = &restart.phase else {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    };

    let frame = events::current_frame(python)?;
    if !frame.is(landing.bind(python)) {
        RESTART.with(|cell| *cell.borrow_mut() = Some(restart));
        return Ok(None);
    }

    let at = frames::describe_where(&frame)?;
    let reason = StopReason::Restarted {
        function: restart.function.clone(),
        file: at.file,
        line: at.line,
    };
    release(python, &restart)?;
    Ok(Some(reason))
}

/// arm one code object for this restart
fn watch(
    python: Python<'_>,
    restart: &mut Restart,
    code: &Bound<'_, PyAny>,
    py_start: bool,
    py_return: bool,
) -> PyResult<()> {
    let wanted = events::Local {
        // the rewind is made from a line event in the caller and the landing
        // from one in the fresh frame
        line: true,
        // a restart lands on a line of a frame it started itself, never
        // mid-line in a caller, so it never needs the instruction a step out
        // does
        instruction: false,
        // a retry asks for it on the frame it let the exception go from: that
        // frame returning is how something catching the exception on the way is
        // seen. a rewind asks for it on the frame it forced out, to know when
        // that frame has gone, and on the caller while its line runs again. a
        // frame being left by an exception is caught by `PY_UNWIND`, which
        // cannot be a local event at all, so it is armed globally by
        // `refresh_events` for as long as anything is armed
        py_return,
        py_start,
    };
    // joined rather than replaced: a recursion is one code object asked for by
    // both the caller's watch and the frame's
    armed::amend(restart.thread, |interest| {
        interest
            .watching
            .entry(code.as_ptr() as usize)
            .and_modify(|had| *had = *had | wanted)
            .or_insert(wanted);
    });
    restart.watching.push(code.clone().unbind());
    session::refresh_code(python, code)
}

/// put back everything a restart armed, and forget it
fn release(python: Python<'_>, restart: &Restart) -> PyResult<()> {
    armed::release(restart.thread);
    for code in &restart.watching {
        session::refresh_code(python, code.bind(python))?;
    }
    session::refresh_events(python)
}

/// a line of the interpreter's, said the way a client is told it
fn reported_line(frame: &Bound<'_, PyAny>, line: u32) -> PyResult<u32> {
    let file: String = frames::filename(&frame.getattr("f_code")?)?;
    Ok(sources::locate(file, line).line)
}
