//! forcing the frames above one out, so that it can be run again where it stands
//!
//! [`crate::inplace`] decides what every frame of the stack is sent to and sends
//! it there, all inside the stop that asked. what is left is for the frames above
//! to **return**, and returning is the interpreter running — so unlike a
//! one-frame reset, the thread is let go and a stop arrives later. this is what
//! is there when it does
//!
//! ## what runs in between
//!
//! one return instruction of each frame above, and nothing of the program. the
//! target is returned into at the instruction its first line begins with, and
//! between a return and that there is no point at which cpython runs a signal
//! handler or a collection. nor does a finaliser run: what the frames held — their
//! locals, their operands, the exceptions they were handling — is **held here**,
//! and let go of once the target is where it is going
//!
//! so there is nothing an unwind can be interrupted by, and it is never taken off
//! the way a restart that goes through a caller is. that matters because there is
//! nothing it could be taken off **to**: the frames are already written, and every
//! one of them is at a place the program never put it
//!
//! the one thing that can run is another tool's callback. a profiler of the
//! program's own is told of each return as it would be of any other, and one that
//! raises has raised into the program. the frames above stand where no handler of
//! their code covers them, so the exception leaves them all. the target is not so
//! sure: a body whose first statement is in a `try` can catch what is raised as
//! its first line is announced. either way the frame is not run again, and the
//! thread is held where the exception has got to — see [`Standing::Lost`]
//!
//! a hold cannot be made in one. the frames are half way, and nothing asked at
//! such a stop would be asked of a program that exists, so a catchpoint reached
//! there is said to have been missed
//!
//! ## the tool the landing is made on
//!
//! the target has a value on its stack that has to come off before its first line
//! runs, so the landing is not something that may be missed. bpd's own tool can
//! miss a line: on a free-threaded build, another thread that decided to
//! `DISABLE` one can have that applied after this thread armed it — see
//! `on_line` in the crate root. a detach takes the tool away altogether
//!
//! `DISABLE` takes off only the tool that answered it. so an unwind claims a
//! **tool id of its own**, for as long as it takes, on which nothing ever answers
//! it. four events are armed:
//!
//! - `LINE` on the target's code, which is the landing, and on that of the frames
//!   above it, which says when another tool has moved one — see
//!   [`a_line_of_one_above`]
//! - `PY_START` on it as well, whose callback does nothing. it is what keeps the
//!   `RESUME` an instrumented one, and cpython announces the line after one of
//!   those even when it is the line it was on — which for a function written on one
//!   line it always is
//! - `PY_UNWIND` and `EXCEPTION_HANDLED`, which are how an exception that ended it
//!   is found. for the program, because neither can be asked for on one code object
//!
//! cpython calls the tools of an event from the highest id down, and bpd's own is
//! 0, so bpd's own hears of the landing's line **after** it was made. that line
//! is not one the program has reached, and [`before_a_line`] is how `on_line` knows
#![allow(
    unsafe_code,
    reason = "a code object is kept behind an atomic pointer, so that a forked \
              child can give a tool id back without a lock — see `CLAIMED`. and what \
              lets go of an unwind as its thread ends is kept in the thread state, \
              which pyo3 has no call for — see `Leaving`"
)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{MutexGuard, OnceLock};

use bpd_core::{Abandoned, HeldIn, Reset, StopReason, Unresettable, Unwinding};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyDict, PyModule, PyTuple};

use crate::cells::ForkCell;
use crate::inplace::Landing;
use crate::{
    TOOL_NAME, catches, conditions, events, exceptions, frames, held, inplace, session, steps,
};

/// one thread's unwind, held on that thread
struct Unwind {
    /// the frame that is run again once everything above it has gone
    target: Py<PyAny>,
    /// where an exception raised on the way can be in it
    sent: inplace::Sent,
    /// `co_qualname` of it, for the stop that says it did not work
    function: String,
    /// what is said of it when it lands
    reset: Reset,
    /// what puts it at the top of its body once it has been returned into
    landing: Landing,
    /// the frames above the target
    above: Vec<Above>,
    /// everything the frames let go of
    held: Vec<Py<PyAny>>,
    tool: Tool,
    _counted: Counted,
}

/// a frame above the target, on its way out
///
/// held as well as named, because cpython clears the locals of a frame as it returns
/// unless something else holds the frame, and clearing them is what runs a finaliser
struct Above {
    frame: Py<PyAny>,
    /// where an exception raised on the way can be in it
    sent: inplace::Sent,
    /// whether the line of the return it was sent to has been announced
    announced: bool,
    /// that line, for as long as the announcement of it may still be going round the
    /// tools
    announcing: Option<u32>,
    /// whether another tool moved it. it has been the program's since, wherever it is
    astray: bool,
}

/// how many unwinds the process has in flight
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// one of [`IN_FLIGHT`], for as long as it is held
struct Counted;

impl Counted {
    fn one() -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// whether bpd's own tool has to be told of every frame an exception leaves
///
/// while any unwind is in flight. an exception that ends one is told to the landing's
/// tool first, and the thread is held there. a step taken from that stop goes where
/// the exception does, and the event it has to hear of is the one it was taken in —
/// whose tools cpython read before it told the first of them
pub(crate) fn wants_exits() -> bool {
    IN_FLIGHT.load(Ordering::Acquire) > 0
}

/// what a thread that ends in the middle of an unwind lets go of it with
///
/// a tool of the program's that raises from everything it is told of can end the
/// thread with bpd told of nothing. there is no thread left to hold. what the frames
/// held is let go of all the same, and on the thread, as it would have been: this is
/// kept in the thread state's own dictionary, which cpython clears as the thread ends
/// and before anything that joins it goes on
///
/// it says whose it is, because a thread's dictionary is not always cleared by the
/// thread. one that forks clears those of every thread the child does not have, and it
/// can be half way through an unwind of its own
#[pyclass(frozen)]
struct Leaving(u64);

impl Drop for Leaving {
    fn drop(&mut self) {
        if THIS_THREAD.try_with(|mine| *mine) != Ok(self.0) {
            return;
        }
        let Some(unwind) = UNWIND.with(|cell| cell.borrow_mut().take()) else {
            return;
        };
        // SAFETY: the interpreter deallocates an object with the thread attached
        let python = unsafe { Python::assume_attached() };
        // SAFETY: it takes nothing and only reads
        if unsafe { ffi::Py_IsFinalizing() } == 0 {
            let _ours = catches::ours();
            let _bpds = crate::watches::bpds_own();
            let given_back = unwind
                .tool
                .give_back(python)
                .and_then(|()| session::put_events_back(python));
            if let Err(error) = given_back {
                error.write_unraisable(python, None);
            }
        }
        drop((unwind.held, unwind.above, unwind.target));
    }
}

/// have this thread let go of an unwind it does not live to finish
fn let_go_as_it_ends(python: Python<'_>) -> PyResult<()> {
    static AT_EXIT: AtomicBool = AtomicBool::new(false);
    // SAFETY: it answers with a borrowed dictionary, or null for a thread state that
    // cannot have one
    let state = unsafe { Bound::from_borrowed_ptr_or_opt(python, ffi::PyThreadState_GetDict()) }
        .unwrap_or_else(|| unreachable!("a thread that is held in python has a thread state"));
    state.set_item(
        "bpd_leaving",
        Bound::new(python, Leaving(THIS_THREAD.with(|mine| *mine)))?,
    )?;
    if !AT_EXIT.swap(true, Ordering::AcqRel) {
        let module = PyModule::new(python, "bpd_landing")?;
        python
            .import("atexit")?
            .call_method1("register", (wrap_pyfunction!(before_exit, &module)?,))?;
    }
    Ok(())
}

/// let go of what the main thread's frames held, before the interpreter is taken apart
///
/// the main thread's own dictionary is cleared at the very end of that, with little
/// left for a finaliser to run in. the unwind is still in flight after this, so the
/// first thing bpd is told of says what became of it, as it would have
///
/// nothing of python is running by then. when something is, the program has asked for
/// its `atexit` functions itself, and the unwind may land yet
#[pyfunction]
fn before_exit(python: Python<'_>) {
    // SAFETY: it answers with a borrowed frame or null, and only null is looked for
    if !unsafe { ffi::PyEval_GetFrame() }.is_null() {
        return;
    }
    let held = UNWIND.with(|cell| {
        cell.borrow_mut().as_mut().map(|unwind| {
            (
                std::mem::take(&mut unwind.held),
                std::mem::take(&mut unwind.above),
                std::mem::replace(&mut unwind.target, python.None()),
            )
        })
    });
    drop(held);
}

/// the last number given to a thread, by the first thing that asked for its own
static THREADS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// a number no other thread of the process has, and no thread of a parent it was
    /// forked from but the one that forked
    static THIS_THREAD: u64 = THREADS.fetch_add(1, Ordering::Relaxed);

    /// the unwind this thread is making, if it is making one
    static UNWIND: RefCell<Option<Unwind>> = const { RefCell::new(None) };

    /// the line this thread was held at on the way past bpd's own tool, which may
    /// still be about to be told of it
    static HELD_AT: RefCell<Option<HeldAt>> = const { RefCell::new(None) };

    /// whether what a restart took out of its frames is being let go of
    static LETTING_GO: Cell<bool> = const { Cell::new(false) };
}

/// a `LINE` event the landing's tool held the thread in, which bpd's own tool is
/// told of straight after or not at all
///
/// so it is good until this thread runs an instruction of the code, or begins it
/// again. bpd's own tool is told of both: see [`Awaiting`]
struct HeldAt {
    /// held, so that nothing else can be at its address. nothing of the program's
    /// is kept alive by it but the code
    code: Py<PyAny>,
    /// the line that was being announced
    line: u32,
    /// where the stop left the frame
    at: u32,
    /// whether the line is still to be decided: the thread was held at it for a
    /// restart that did not land, and the frame is where it was
    undecided: bool,
    /// `None` for a frame left at its `RESUME`. cpython never announces a line there,
    /// so no other event can be taken for this one — and a `RESUME` with an
    /// `INSTRUCTION` on it is one cpython does not know for a `RESUME`, after which
    /// the line of a function written on one line is not announced
    awaiting: Option<Awaiting>,
}

/// the code objects a thread's next instruction is waited for in
struct Awaited {
    /// how many sessions the process has had end. a note is about one session: the
    /// next has not been told of anything the last one was
    session: u64,
    /// each, and by how many threads
    by: BTreeMap<usize, (Py<PyAny>, usize)>,
}

const fn nothing_awaited() -> Awaited {
    Awaited {
        session: 0,
        by: BTreeMap::new(),
    }
}

static AWAITED: ForkCell<Awaited> = ForkCell::new(nothing_awaited);

/// the session is over, and what its landings waited for with it
#[cfg(unix)]
pub(crate) fn forget_the_landings() {
    let freed = {
        let mut awaited = awaited();
        awaited.session += 1;
        std::mem::take(&mut awaited.by)
    };
    drop(freed);
}

fn awaited() -> MutexGuard<'static, Awaited> {
    AWAITED
        .get()
        .lock()
        .expect("nothing panics while holding the lock on the code a landing waits in")
}

/// `INSTRUCTION` and `PY_START` wanted on a code object, until this thread runs an
/// instruction of it or begins it
///
/// the first is what is next, unless another tool raises as it is told of the line
/// after the landing's was: then the frame may run nothing more. whatever gets to the
/// line after that is a frame of its own, and that begins with a `PY_START`
///
/// measured on 3.13, 3.14, 3.14t and 3.15: armed in a `LINE` callback, it is told of
/// the very instruction the line begins with, whether or not the same tool was told
/// of the line. `the_interpreter_tells_of_an_instruction_armed_as_its_line_is_announced`
/// fails if that changes
struct Awaiting {
    code: usize,
    session: u64,
}

impl Awaiting {
    fn on(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let address = code.as_ptr() as usize;
        let awaiting = {
            let mut awaited = awaited();
            awaited
                .by
                .entry(address)
                .or_insert_with(|| (code.clone().unbind(), 0))
                .1 += 1;
            Self {
                code: address,
                session: awaited.session,
            }
        };
        session::refresh_code(code.py(), code)?;
        // a code object's start is forgotten once it is known, and an attribute
        // breakpoint may have forgotten the instructions that use none. asking for
        // either again does not undo that
        events::restart(code.py())?;
        Ok(awaiting)
    }
}

impl Drop for Awaiting {
    fn drop(&mut self) {
        let mut awaited = awaited();
        if awaited.session != self.session {
            return;
        }
        // a forked child has none of its parent's
        let Some(entry) = awaited.by.get_mut(&self.code) else {
            return;
        };
        entry.1 -= 1;
        if entry.1 == 0 {
            let freed = awaited.by.remove(&self.code);
            drop(awaited);
            drop(freed);
        }
    }
}

/// what the landings in the process want of one code object
///
/// `LINE` as well, which nothing here reads: giving the landing's tool back takes it
/// off in the line's own event, and cpython 3.13 then leaves out the `INSTRUCTION` of
/// the instruction the line begins with — see [`crate::attributes::local`]
pub(crate) fn local(address: usize) -> events::Local {
    let awaited = awaited().by.contains_key(&address);
    events::Local {
        line: awaited,
        instruction: awaited,
        py_start: awaited,
        ..events::Local::default()
    }
}

/// whether any thread's next instruction is waited for, so that none may be
/// forgotten
pub(crate) fn awaiting_anywhere() -> bool {
    !awaited().by.is_empty()
}

/// this thread has run an instruction or begun a frame, so the line it was held at
/// is behind it
pub(crate) fn gone_on(python: Python<'_>) -> PyResult<()> {
    match HELD_AT.with(|cell| cell.borrow_mut().take()) {
        Some(held_at) => held_at.over(python),
        None => Ok(()),
    }
}

impl HeldAt {
    /// whether it was made in the session there is now
    fn is_of_this_session(&self) -> bool {
        self.awaiting
            .as_ref()
            .is_none_or(|awaiting| awaiting.session == awaited().session)
    }

    fn over(self, python: Python<'_>) -> PyResult<()> {
        if self.awaiting.is_none() {
            return Ok(());
        }
        drop(self.awaiting);
        session::refresh_code(python, self.code.bind(python))
    }
}

/// what became of an event before bpd's own tool was told of it
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Before {
    /// nothing. it is the program's, and is decided as any other is
    Nothing,
    /// the thread has been held in it already, to say that a restart did not land
    ///
    /// so whatever is on it is still to be decided, but a step or a restart that is
    /// armed was armed there, and has not got anywhere yet
    Held,
    /// it is no event of the program's: a frame on its way out for a restart, or
    /// a line the frame has been sent away from
    Settled,
}

/// let go of what a restart took out of its frames, which runs the program's
/// finalisers
///
/// where cpython raises no event, so a breakpoint in one is not hit. a catchpoint
/// could be, and is said to have been missed instead: the thread is in the middle
/// of being restarted
pub(crate) fn let_go(held: Vec<Py<PyAny>>) {
    let already = LETTING_GO.replace(true);
    drop(held);
    LETTING_GO.set(already);
}

/// whether the frames of an unwind of this thread's are on their way out
///
/// `false` once the unwind is lost, though nobody has been told that yet. what asks
/// this and not [`before`] is what cannot be held: an audit hook, which something
/// running in another tool's callback can reach, and a frame being gone on with
pub(crate) fn half_way(python: Python<'_>) -> PyResult<bool> {
    Ok(in_flight_here() && matches!(standing(python)?, Standing::OnTheWay | Standing::Arrived))
}

/// whether a finaliser of the program's is what this thread is running for bpd
pub(crate) fn letting_go() -> bool {
    LETTING_GO.get()
}

/// how an unwind of this thread's is getting on, by the frame that is running
enum Standing {
    /// there is none, or a frame above the target is still returning
    OnTheWay,
    /// a frame above the target is running the program's code again. another tool
    /// moved it as it was told of the line its return is on. it gets back to the
    /// target in the end, and what it does until then is the program's
    Astray,
    /// the target has been returned into, and nothing has gone wrong
    Arrived,
    /// it will not land. another tool raised, and the exception has got here
    Lost,
}

/// whether this thread is on its way through the frames above a target, or bpd has
/// not been told otherwise
///
/// what every callback of bpd's own tool asks first, by [`before`]. all it could
/// be told of on the way is a frame returning a value the program did not compute,
/// from a place the program did not get to, and what listens for returns believes
/// them: a task recorded from `create_task` returning `None`, a template read half
/// parsed
pub(crate) fn in_flight_here() -> bool {
    UNWIND.with(|cell| cell.borrow().is_some())
}

/// begin an unwind on the thread that is held, which is let go straight after
///
/// everything that can fail comes before the first frame is written. once they
/// are, the thread **has** to be let go into them
pub(crate) fn begin(
    target: &Bound<'_, PyAny>,
    above: &[Bound<'_, PyAny>],
) -> PyResult<Result<Unwinding, Unresettable>> {
    let python = target.py();
    let mut plan = match inplace::plan(target, above)? {
        Ok(plan) => plan,
        Err(why) => return Ok(Err(why)),
    };
    let code = target.getattr("f_code")?;
    let function: String = code.getattr("co_qualname")?.extract()?;
    let landing = Landing::of(target)?;
    let unwinding = Unwinding {
        frame: frames::describe_where(target)?,
        above: std::mem::take(&mut plan.discarded),
    };
    let sent = inplace::Sent::to_its_top(target)?;
    let above = above
        .iter()
        .map(|frame| {
            Ok(Above {
                frame: frame.clone().unbind(),
                sent: inplace::Sent::back(frame)?,
                announced: false,
                announcing: None,
                astray: false,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    // before the events are decided, because it is one of the things that decide them
    let counted = Counted::one();
    // a step in flight on this thread is taken off for the reason `steps::arm`
    // takes off a restart, and whatever this stop armed that nothing needs any
    // more comes off with it: nothing asks again before the landing
    steps::cancel(python)?;
    session::refresh_events(python)?;
    let_go_as_it_ends(python)?;
    let mut codes = vec![code];
    for frame in &above {
        let code = frame.frame.bind(python).getattr("f_code")?;
        if codes.iter().all(|had| !had.is(&code)) {
            codes.push(code);
        }
    }
    let Some(tool) = Tool::claim(&PyTuple::new(python, codes)?)? else {
        return Ok(Err(Unresettable::NoToolIdLeft));
    };

    // a trace function may move a frame from any line it is told of, and the return a
    // frame is sent to can be on one. these frames have no more lines to be told of
    for above in &above {
        above.frame.bind(python).setattr("f_trace_lines", false)?;
    }

    // nothing above this point has touched the program. from here it has
    let (reset, held) = plan.make(python);
    let replaced = UNWIND.with(|cell| {
        cell.borrow_mut().replace(Unwind {
            target: target.clone().unbind(),
            sent,
            function,
            reset,
            landing,
            above,
            held,
            tool,
            _counted: counted,
        })
    });
    assert!(
        replaced.is_none(),
        "a thread unwinding runs nothing a stop could be made in, so it is never \
         asked for a second one"
    );
    Ok(Ok(unwinding))
}

/// how this thread's unwind is getting on
///
/// asked of the innermost frame of the unwind that is still on the stack. what is
/// above that one is another tool's callback, or something the target called after
/// an exception got to it
fn standing(python: Python<'_>) -> PyResult<Standing> {
    if !in_flight_here() {
        return Ok(Standing::OnTheWay);
    }
    // asking for a frame raises an audit event, and this one is bpd's
    let _ours = catches::ours();
    let mut running = Some(events::current_frame(python)?);
    while let Some(frame) = running {
        let at: i64 = frame.getattr("f_lasti")?.extract()?;
        let found = UNWIND.with(|cell| {
            let mut unwind = cell.borrow_mut();
            let Some(unwind) = unwind.as_mut() else {
                return Some(Standing::OnTheWay);
            };
            if let Some(above) = unwind.above.iter_mut().find(|above| frame.is(&above.frame)) {
                above.astray |= !above.sent.holds(at);
                return Some(if above.astray {
                    Standing::Astray
                } else {
                    Standing::OnTheWay
                });
            }
            frame.is(&unwind.target).then(|| {
                if unwind.landing.is_here() {
                    Standing::Arrived
                } else {
                    Standing::Lost
                }
            })
        });
        if let Some(standing) = found {
            return Ok(standing);
        }
        running = frame.getattr("f_back")?.extract()?;
    }
    Ok(Standing::Lost)
}

/// whether an exception came through a frame of this thread's unwind, on its way out
///
/// cpython adds a frame to an exception's traceback before it tells anybody that
/// the exception is there, with the instruction the frame was at. one that was in
/// none of the frames where they were **sent** is some other exception: the
/// program's own, raised after the one that ended the unwind had been dealt with
/// somewhere bpd was not told of. that includes one a frame of these had caught
/// before any of this, which has the frame in it and somewhere else
fn came_through_it(python: Python<'_>, exception: &Bound<'_, PyAny>) -> PyResult<bool> {
    any_frame_it_left(python, exception, |unwind, frame, at, from_a_call| {
        if frame.is(&unwind.target) {
            return unwind.sent.was_in_it(at, from_a_call);
        }
        unwind
            .above
            .iter()
            .any(|above| frame.is(&above.frame) && above.sent.was_in_it(at, from_a_call))
    })
}

/// whether an exception left a frame that another tool had moved
///
/// which was the program's by then, whatever raised it
fn left_a_moved_frame(python: Python<'_>, exception: &Bound<'_, PyAny>) -> PyResult<bool> {
    any_frame_it_left(python, exception, |unwind, frame, _, _| {
        unwind
            .above
            .iter()
            .any(|above| above.astray && frame.is(&above.frame))
    })
}

/// ask something of each frame in an exception's traceback, of the instruction it was
/// at, and of whether that instruction had called what raised it
fn any_frame_it_left(
    python: Python<'_>,
    exception: &Bound<'_, PyAny>,
    asked: impl Fn(&Unwind, &Bound<'_, PyAny>, i64, bool) -> bool,
) -> PyResult<bool> {
    let mut entry = PyErr::from_value(exception.clone())
        .traceback(python)
        .map(Bound::into_any);
    while let Some(one) = entry {
        let frame = one.getattr("tb_frame")?;
        let at: i64 = one.getattr("tb_lasti")?.extract()?;
        entry = one.getattr("tb_next")?.extract()?;
        if UNWIND.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|unwind| asked(unwind, &frame, at, entry.is_some()))
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// take this thread's unwind, once it is known to be over
fn take() -> Unwind {
    UNWIND
        .with(|cell| cell.borrow_mut().take())
        .unwrap_or_else(|| unreachable!("an unwind that is over was in flight"))
}

/// hold the thread and say that its unwind did not land
///
/// `carried` is the exception of the event it was found out in, if it has one
fn abandoned(
    python: Python<'_>,
    inside: held::Inside,
    carried: Option<&Bound<'_, PyAny>>,
) -> PyResult<()> {
    let _ours = catches::ours();
    let raised = match carried {
        Some(carried) if came_through_it(python, carried)? => Some(carried),
        _ => None,
    };
    let moved = match raised {
        Some(raised) => left_a_moved_frame(python, raised)?,
        None => false,
    };
    let unwind = take();
    unwind.tool.give_back(python)?;
    let session = events::Inside::enter();
    let mut held = unwind.held;
    held.extend(unwind.above.into_iter().map(|above| above.frame));
    let_go(held);
    if session.is_none() {
        return Ok(());
    }
    if let Some(raised) = raised {
        exceptions::told_of(raised);
    }
    let reached_a_handler = raised.is_some() && matches!(inside, held::Inside::Unmovable(_));
    let captured =
        |error: &Bound<'_, PyAny>| conditions::capture(python, &PyErr::from_value(error.clone()));
    let why = match raised {
        Some(raised) if moved => Abandoned::AnotherToolMovedAFrame {
            error: captured(raised),
        },
        _ => Abandoned::AnotherToolRaised {
            error: raised.map(captured),
            reached_a_handler,
        },
    };
    let _held = held::enter(inside);
    let taken_off = crate::left_armed_here(python)?;
    let at = frames::describe_where(&events::current_frame(python)?)?;
    let reason = StopReason::RestartAbandoned {
        function: unwind.function,
        wanted: at.line,
        file: at.file,
        line: at.line,
        why,
    };
    session::stop_taking_off(python, taken_off, events::thread_ident(python)?, reason)
}

/// what an unwind makes of an event, asked before bpd's own tool decides anything
///
/// an unwind bpd was never told the end of is said here, at the first event it is
/// told of afterwards. that is the last resort, for a program whose other tool
/// raises from everything it is told: without it bpd would go on answering nothing
/// on this thread for ever
///
/// one that carries the exception the unwind was lost to is left alone. a `RAISE`
/// comes before cpython knows whether anything handles it, and the landing's tool
/// is told that next
pub(crate) fn before(
    python: Python<'_>,
    carried: Option<&Bound<'_, PyAny>>,
    inside: impl FnOnce() -> held::Inside,
) -> PyResult<Before> {
    if !in_flight_here() {
        return Ok(Before::Nothing);
    }
    match standing(python)? {
        Standing::OnTheWay | Standing::Arrived => return Ok(Before::Settled),
        Standing::Astray => return Ok(Before::Nothing),
        Standing::Lost => {}
    }
    if let Some(carried) = carried
        && came_through_it(python, carried)?
    {
        return Ok(Before::Settled);
    }
    abandoned(python, inside(), None)?;
    Ok(Before::Held)
}

/// [`before`], for a line, which the landing's tool may have held the thread at
pub(crate) fn before_a_line(
    python: Python<'_>,
    code: &Bound<'_, PyAny>,
    line: u32,
) -> PyResult<Before> {
    let held_at = HELD_AT.with(|cell| cell.borrow_mut().take());
    let settled = held_at
        .as_ref()
        .map(|held_at| -> PyResult<Option<bool>> {
            Ok((held_at.is_of_this_session()
                && held_at.code.is(code)
                && held_at.line == line
                && held_at.at == where_it_is(python)?.1)
                .then_some(!held_at.undecided))
        })
        .transpose()?
        .flatten();
    if let Some(held_at) = held_at {
        held_at.over(python)?;
    }
    if in_flight_here() {
        let from = where_it_is(python)?;
        // the line a frame was on its way out by, which a tool has just moved it from
        if matches!(standing(python)?, Standing::Astray)
            && of_one_above(python, |above| above.announcing == Some(line))?
        {
            return Ok(Before::Settled);
        }
        return Ok(match before(python, None, || held::Inside::Line)? {
            Before::Held if where_it_is(python)? != from => Before::Settled,
            before => before,
        });
    }
    Ok(match settled {
        None => Before::Nothing,
        Some(true) => Before::Settled,
        Some(false) => Before::Held,
    })
}

/// the frame that is running, by address, and the offset it is at
fn where_it_is(python: Python<'_>) -> PyResult<(usize, u32)> {
    let _ours = catches::ours();
    let running = events::current_frame(python)?;
    Ok((
        running.as_ptr() as usize,
        running.getattr("f_lasti")?.extract()?,
    ))
}

/// remember that the thread was held at a line, for bpd's own tool
fn held_at(
    python: Python<'_>,
    code: &Bound<'_, PyAny>,
    line: u32,
    undecided: bool,
) -> PyResult<()> {
    // the session can end in the stop: the program forked in it, or the client went.
    // bpd's own tool is told of nothing more, and in a forked child it is gone
    if session::is_over() {
        return Ok(());
    }
    let at = where_it_is(python)?.1;
    let held_at = HeldAt {
        code: code.clone().unbind(),
        line,
        at,
        undecided,
        awaiting: if inplace::at_its_resume(code, at)? {
            None
        } else {
            Some(Awaiting::on(code)?)
        },
    };
    HELD_AT.with(|cell| *cell.borrow_mut() = Some(held_at));
    Ok(())
}

/// the landing: the target has been returned into, and its first line is about
/// to run
fn on_landing_line(python: Python<'_>, code: &Bound<'_, PyAny>, line: u32) -> PyResult<()> {
    a_line_of_one_above(python, line)?;
    // a frame above can be running the target's own code, when the function calls
    // itself, and cpython announces the line of the return it was sent to
    match standing(python)? {
        Standing::OnTheWay | Standing::Astray => return Ok(()),
        Standing::Arrived => {}
        // a tracer can send the frame somewhere as it is told of the same line. it
        // has still been returned into, and has a value to be rid of
        Standing::Lost if sent_elsewhere(python)? => {}
        Standing::Lost => {
            let from = where_it_is(python)?;
            abandoned(python, held::Inside::Line, None)?;
            held_at(python, code, line, where_it_is(python)? == from)?;
            return Ok(());
        }
    }
    let unwind = take();
    let target = unwind.target.bind(python);
    // before anything of the program's can run, and it cannot fail. from here the
    // frame is one the program can go on with
    let mut held = unwind.held;
    unwind.landing.make(python, &mut held);
    held.extend(unwind.above.into_iter().map(|above| above.frame));
    let _ours = catches::ours();
    unwind.tool.give_back(python)?;

    // a session that ended while this was in flight has nobody to tell. the frame
    // is run again all the same, because there is no other way for it to go on
    let inside = events::Inside::enter();
    let_go(held);
    if inside.is_none() {
        return Ok(());
    }

    let _held = held::enter(held::Inside::Line);
    let reset = Reset {
        frame: frames::describe_where(target)?,
        ..unwind.reset
    };
    // a frame another tool sent astray can have been stepped in
    let taken_off = crate::left_armed_here(python)?;
    session::stop_taking_off(
        python,
        taken_off,
        events::thread_ident(python)?,
        StopReason::FrameReset(reset),
    )?;
    held_at(python, code, line, false)?;
    Ok(())
}

/// see whether a frame above the target has been moved, as a line of it is announced
///
/// the one it has to be told of is that of its return, once. where it is says so the
/// first time, and a frame a tool moved can get there again as the program
fn a_line_of_one_above(python: Python<'_>, line: u32) -> PyResult<()> {
    if !in_flight_here() {
        return Ok(());
    }
    let at = i64::from(where_it_is(python)?.1);
    of_one_above(python, |above| {
        above.astray |= above.announced || !above.sent.goes_on_at(at);
        above.announcing = (!above.announced).then_some(line);
        above.announced = true;
        true
    })?;
    Ok(())
}

/// ask something of the frame above the target that is running, and answer `false`
/// when none of them is
fn of_one_above(python: Python<'_>, asked: impl FnOnce(&mut Above) -> bool) -> PyResult<bool> {
    let _ours = catches::ours();
    let running = events::current_frame(python)?;
    Ok(UNWIND.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .and_then(|unwind| {
                unwind
                    .above
                    .iter_mut()
                    .find(|above| running.is(&above.frame))
            })
            .is_some_and(asked)
    }))
}

/// whether an instruction is one another tool has just moved a frame of this thread's
/// unwind from, on its way out
pub(crate) fn moved_from(python: Python<'_>, offset: u32) -> PyResult<bool> {
    Ok(in_flight_here()
        && matches!(standing(python)?, Standing::Astray)
        && where_it_is(python)?.1 != offset
        && of_one_above(python, |above| above.sent.goes_on_at(offset.into()))?)
}

/// the function this thread is part way through a restart of, if it is
pub(crate) fn part_way_through(python: Python<'_>) -> PyResult<Option<String>> {
    if !half_way(python)? {
        return Ok(None);
    }
    Ok(UNWIND.with(|cell| cell.borrow().as_ref().map(|unwind| unwind.function.clone())))
}

/// whether the target was moved in the event it was to land in, and have it land
/// where it is now if it was
fn sent_elsewhere(python: Python<'_>) -> PyResult<bool> {
    let _ours = catches::ours();
    let frame = events::current_frame(python)?;
    if !UNWIND.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|unwind| frame.is(&unwind.target))
    }) {
        return Ok(false);
    }
    let Some(landing) = Landing::elsewhere(&frame)? else {
        return Ok(false);
    };
    // the line it was moved to is not announced, and the one it was to land on is
    // not run
    let unannounced = inplace::will_not_fire(&frame)?;
    // and the locals it had been emptied of were bound by the move
    let bound = frame.getattr("f_locals")?;
    let was_to_be = UNWIND.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|unwind| unwind.reset.emptied.clone())
    });
    let mut emptied = Vec::new();
    for name in was_to_be.into_iter().flatten() {
        if !bound.contains(&name)? {
            emptied.push(name);
        }
    }
    UNWIND.with(|cell| {
        if let Some(unwind) = &mut *cell.borrow_mut() {
            unwind.landing = landing;
            unwind.reset.unannounced = unannounced;
            unwind.reset.emptied = emptied;
        }
    });
    Ok(true)
}

/// what keeps the target's `RESUME` instrumented, and does nothing else
#[pyfunction]
fn on_landing_start<'py>(
    python: Python<'py>,
    _code: &Bound<'py, PyAny>,
    _offset: i32,
) -> Bound<'py, PyAny> {
    python.None().into_bound(python)
}

/// a frame is being left by an exception, and it may be the last of the unwind
#[pyfunction]
fn on_landing_unwind<'py>(
    python: Python<'py>,
    _code: &Bound<'py, PyAny>,
    _offset: i32,
    exception: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if matches!(standing(python)?, Standing::Arrived | Standing::Lost) {
        let inside = held::Inside::InFlight {
            held_in: HeldIn::Unwind,
            exception: exception.clone().unbind(),
        };
        abandoned(python, inside, Some(exception))?;
    }
    Ok(python.None().into_bound(python))
}

/// an exception that ended an unwind is on its way into a handler
///
/// which is any entry of an exception table: an `except` that has not been matched
/// yet, a `finally`, a `with`
#[pyfunction]
fn on_landing_handled<'py>(
    python: Python<'py>,
    _code: &Bound<'py, PyAny>,
    _offset: i32,
    exception: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if matches!(standing(python)?, Standing::Arrived | Standing::Lost) {
        let inside = held::Inside::Unmovable(HeldIn::Handled);
        abandoned(python, inside, Some(exception))?;
    }
    Ok(python.None().into_bound(python))
}

/// how many tool ids a program has to give, of the eight there are
///
/// the last two are cpython's own, for `sys.setprofile` and `sys.settrace`
const TOOL_IDS: usize = 6;

/// the order the ids are tried in, highest first
///
/// cpython calls the tools of an event from the highest id down and stops at one
/// that raises. so the higher this one is, the fewer there are that could keep it
/// from being told. 0 is bpd's own and is not here
const TRIED: [u8; 5] = [5, 4, 3, 2, 1];

/// the code objects each claimed id has events on, a tuple, or null for one bpd has
/// not claimed
///
/// a strong reference. it is behind an atomic rather than a lock so that a
/// forked child can give the ids back: a fork keeps only the thread that made
/// it, and a thread that was unwinding is not there to
static CLAIMED: [AtomicPtr<ffi::PyObject>; TOOL_IDS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; TOOL_IDS];

/// everything an unwind needs of `sys.monitoring`, looked up once
///
/// the landing is made inside a callback, and one may not look a name up — see
/// [`crate::events`]. the callbacks are here to be **kept**: the landing takes
/// them off from inside one of them, and `sys.monitoring` holds the only other
/// reference
struct Monitoring {
    /// the bit of each event
    events: [u32; 4],
    /// the callback for a `LINE`, for each id
    ///
    /// one for each, because two threads can be unwinding through the same code. an
    /// event of either is then an event of both ids, and is the business of one
    lines: Vec<Py<PyAny>>,
    /// the callback for each of the others, in order
    others: [Py<PyAny>; 3],
    get_tool: Py<PyAny>,
    use_tool_id: Py<PyAny>,
    free_tool_id: Py<PyAny>,
    get_events: Py<PyAny>,
    set_events: Py<PyAny>,
    get_local_events: Py<PyAny>,
    set_local_events: Py<PyAny>,
    register_callback: Py<PyAny>,
}

/// where each event is in [`Monitoring::events`]
const LINE: usize = 0;
const PY_START: usize = 1;
const PY_UNWIND: usize = 2;
const EXCEPTION_HANDLED: usize = 3;

fn monitoring(python: Python<'_>) -> PyResult<&'static Monitoring> {
    static MONITORING: OnceLock<Monitoring> = OnceLock::new();
    if let Some(found) = MONITORING.get() {
        return Ok(found);
    }
    let monitoring = python.import("sys")?.getattr("monitoring")?;
    let module = PyModule::new(python, "bpd_landing")?;
    let bit =
        |name: &str| -> PyResult<u32> { monitoring.getattr("events")?.getattr(name)?.extract() };
    let function = |name: &str| -> PyResult<Py<PyAny>> { Ok(monitoring.getattr(name)?.unbind()) };
    let lines = (0..u8::try_from(TOOL_IDS).expect("there are six ids"))
        .map(|id| {
            let told = move |args: &Bound<'_, PyTuple>, _: Option<&Bound<'_, PyDict>>| {
                let (code, line): (Bound<'_, PyAny>, u32) = args.extract()?;
                let mine = UNWIND.with(|cell| {
                    cell.borrow()
                        .as_ref()
                        .is_some_and(|unwind| unwind.tool.id == id)
                });
                if mine {
                    on_landing_line(args.py(), &code, line)?;
                }
                Ok::<_, PyErr>(args.py().None())
            };
            Ok(
                PyCFunction::new_closure(python, Some(c"on_landing_line"), None, told)?
                    .into_any()
                    .unbind(),
            )
        })
        .collect::<PyResult<_>>()?;
    let found = Monitoring {
        events: [
            bit("LINE")?,
            bit("PY_START")?,
            bit("PY_UNWIND")?,
            bit("EXCEPTION_HANDLED")?,
        ],
        lines,
        others: [
            wrap_pyfunction!(on_landing_start, &module)?
                .into_any()
                .unbind(),
            wrap_pyfunction!(on_landing_unwind, &module)?
                .into_any()
                .unbind(),
            wrap_pyfunction!(on_landing_handled, &module)?
                .into_any()
                .unbind(),
        ],
        get_tool: function("get_tool")?,
        use_tool_id: function("use_tool_id")?,
        free_tool_id: function("free_tool_id")?,
        get_events: function("get_events")?,
        set_events: function("set_events")?,
        get_local_events: function("get_local_events")?,
        set_local_events: function("set_local_events")?,
        register_callback: function("register_callback")?,
    };
    Ok(MONITORING.get_or_init(|| found))
}

impl Monitoring {
    /// whether nothing holds an id
    fn is_free(&self, python: Python<'_>, id: u8) -> PyResult<bool> {
        Ok(self.get_tool.bind(python).call1((id,))?.is_none())
    }

    /// set the events of an id for the program
    fn set(&self, python: Python<'_>, id: u8, events: u32) -> PyResult<()> {
        self.set_events.bind(python).call1((id, events))?;
        Ok(())
    }

    /// set the events of an id on one code object
    fn set_on(&self, code: &Bound<'_, PyAny>, id: u8, events: u32) -> PyResult<()> {
        self.set_local_events
            .bind(code.py())
            .call1((id, code, events))?;
        Ok(())
    }

    /// register a callback for one event of an id, and answer with what was there
    fn register(
        &self,
        python: Python<'_>,
        id: u8,
        event: u32,
        callback: &Py<PyAny>,
    ) -> PyResult<Py<PyAny>> {
        Ok(self
            .register_callback
            .bind(python)
            .call1((id, event, callback))?
            .unbind())
    }

    fn free(&self, python: Python<'_>, id: u8) -> PyResult<()> {
        self.free_tool_id.bind(python).call1((id,))?;
        Ok(())
    }

    /// take every event and callback of an unwind's off an id, and free it
    ///
    /// for an id whose unwind is not going to land: one that could not be armed,
    /// and one a forked child inherited from a thread it does not have
    fn disarm(&self, codes: &Bound<'_, PyTuple>, id: u8) -> PyResult<()> {
        let python = codes.py();
        self.set(python, id, 0)?;
        for code in codes {
            self.set_on(&code, id, 0)?;
        }
        for event in &self.events {
            self.register(python, id, *event, &python.None())?;
        }
        self.free(python, id)
    }
}

/// whether an unwind could claim a tool id now
///
/// asked by the stack too, so that a frame it offers is one the restart takes
/// up. another tool can take the last one in between, and [`begin`] asks again
/// before it writes anything
pub(crate) fn a_tool_id_is_free(python: Python<'_>) -> PyResult<bool> {
    let monitoring = monitoring(python)?;
    for id in TRIED {
        if monitoring.is_free(python, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// a tool id claimed for one unwind, and what was there before it
///
/// an id nobody holds is not always one nobody has used: until 3.14, giving one
/// back clears nothing but its name, so the callbacks and the events of the tool
/// that had it are still there. they are put back as they were found
struct Tool {
    id: u8,
    /// the events it had for the program
    program: u32,
    /// the code objects it is armed on, and the events it had on each
    on: Vec<(Py<PyAny>, u32)>,
    /// what it had registered, for each of [`Monitoring::events`]
    callbacks: Vec<Py<PyAny>>,
}

impl Tool {
    /// claim an id and arm it on the code a landing is made in, which is the first,
    /// and on that of the frames above it
    ///
    /// `None` when every id is taken
    fn claim(codes: &Bound<'_, PyTuple>) -> PyResult<Option<Self>> {
        let python = codes.py();
        let monitoring = monitoring(python)?;
        for id in TRIED {
            if !monitoring.is_free(python, id)? {
                continue;
            }
            let kept = codes.clone().into_ptr();
            if CLAIMED[usize::from(id)]
                .compare_exchange(
                    std::ptr::null_mut(),
                    kept,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                // another thread's unwind has just claimed it
                // SAFETY: the reference made just above, which nothing else has
                drop(unsafe { Bound::from_owned_ptr(python, kept) });
                continue;
            }
            if monitoring
                .use_tool_id
                .bind(python)
                .call1((id, TOOL_NAME))
                .is_err()
            {
                // a tool of the program's got there between the two questions
                unclaim(python, id);
                continue;
            }
            return match Self::arm(monitoring, id, codes) {
                Ok(tool) => Ok(Some(tool)),
                Err(error) => {
                    monitoring.disarm(codes, id)?;
                    unclaim(python, id);
                    Err(error)
                }
            };
        }
        Ok(None)
    }

    fn arm(monitoring: &Monitoring, id: u8, codes: &Bound<'_, PyTuple>) -> PyResult<Self> {
        let python = codes.py();
        let program = monitoring.get_events.bind(python).call1((id,))?.extract()?;
        let mut on = Vec::with_capacity(codes.len());
        for code in codes {
            let had = monitoring
                .get_local_events
                .bind(python)
                .call1((id, &code))?
                .extract()?;
            on.push((code.unbind(), had));
        }
        let mut callbacks = Vec::with_capacity(monitoring.events.len());
        let lines = &monitoring.lines[usize::from(id)];
        for (event, callback) in monitoring
            .events
            .iter()
            .zip(std::iter::once(lines).chain(&monitoring.others))
        {
            callbacks.push(monitoring.register(python, id, *event, callback)?);
        }
        let bit = |event: usize| monitoring.events[event];
        for (index, (code, _)) in on.iter().enumerate() {
            let code = code.bind(python);
            // to nothing first. a line the id's last tool disabled is one this tool
            // would never be told of, and taking a code object's events to zero is
            // what undoes that
            monitoring.set_on(code, id, 0)?;
            let start = if index == 0 { bit(PY_START) } else { 0 };
            monitoring.set_on(code, id, bit(LINE) | start)?;
        }
        monitoring.set(python, id, bit(PY_UNWIND) | bit(EXCEPTION_HANDLED))?;
        // the first time a code object has events of two tools, cpython makes the list
        // of which tool wants each instruction, and makes it empty. whoever had
        // `INSTRUCTION` there is told of nothing more, until it is all worked out again
        events::restart(python)?;
        Ok(Self {
            id,
            program,
            on,
            callbacks,
        })
    }

    /// put the id back as it was found, and give it up
    fn give_back(self, python: Python<'_>) -> PyResult<()> {
        let monitoring = monitoring(python)?;
        monitoring.set(python, self.id, self.program)?;
        for (code, had) in &self.on {
            monitoring.set_on(code.bind(python), self.id, *had)?;
        }
        for (event, callback) in monitoring.events.iter().zip(&self.callbacks) {
            monitoring.register(python, self.id, *event, callback)?;
        }
        monitoring.free(python, self.id)?;
        unclaim(python, self.id);
        Ok(())
    }
}

/// say that bpd no longer holds an id
fn unclaim(python: Python<'_>, id: u8) {
    let code = CLAIMED[usize::from(id)].swap(std::ptr::null_mut(), Ordering::AcqRel);
    if !code.is_null() {
        // SAFETY: every pointer in the table is the owned reference
        // [`Tool::claim`] put there, and the swap has taken it out
        drop(unsafe { Bound::from_owned_ptr(python, code) });
    }
}

/// give back every id another thread's unwind had claimed when it forked
///
/// in the child, which has none of those threads. the thread that forked can be
/// unwinding itself — a profiler of the program's own may fork as it is told of a
/// return — and its id stays, because its landing has still to be made there
#[cfg(unix)]
pub(crate) fn abandon(python: Python<'_>) -> PyResult<()> {
    let mine = UNWIND.with(|cell| cell.borrow().as_ref().map(|unwind| unwind.tool.id));
    IN_FLIGHT.store(usize::from(mine.is_some()), Ordering::Release);
    for id in TRIED {
        let codes = CLAIMED[usize::from(id)].load(Ordering::Acquire);
        if codes.is_null() || mine == Some(id) {
            continue;
        }
        let monitoring = monitoring(python)?;
        // SAFETY: the table's own reference, which [`unclaim`] releases after
        let codes = unsafe { Bound::from_borrowed_ptr(python, codes) };
        if !monitoring.is_free(python, id)? {
            monitoring.disarm(codes.cast()?, id)?;
        }
        unclaim(python, id);
    }
    Ok(())
}
