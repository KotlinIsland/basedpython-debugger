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
//! - `LINE` on the target's code, which is the landing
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
              child can give a tool id back without a lock — see `CLAIMED`"
)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{MutexGuard, OnceLock};

use bpd_core::{Abandoned, HeldIn, Reset, StopReason, Unresettable, Unwinding};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::PyModule;

use crate::cells::ForkCell;
use crate::inplace::Landing;
use crate::{
    TOOL_NAME, breakpoints, catches, conditions, events, exceptions, frames, held, inplace,
    session, steps, unheld,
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
    ///
    /// held as well as named, because cpython clears the locals of a frame as it
    /// returns unless something else holds the frame, and clearing them is what
    /// runs a finaliser. each with where an exception raised on the way can be in it
    above: Vec<(Py<PyAny>, inplace::Sent)>,
    /// everything the frames let go of
    held: Vec<Py<PyAny>>,
    tool: Tool,
    _counted: Counted,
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

/// the unwind a thread is making, which can outlive the thread
///
/// a tool of the program's that raises from everything it is told of can end the
/// thread with bpd told of nothing. there is no thread left to hold, and what there
/// is to do is done on one of bpd's own: the id is given back
struct Making(Option<Unwind>);

impl Drop for Making {
    fn drop(&mut self) {
        if let Some(unwind) = self.0.take() {
            let mut held = unwind.held;
            held.extend(unwind.above.into_iter().map(|(frame, _)| frame));
            ended().push((unwind.tool, held));
            unheld::give_back_ids();
        }
    }
}

/// what the unwinds of threads that have ended left behind: the id, and what the
/// frames let go of
static ENDED: ForkCell<Vec<(Tool, Vec<Py<PyAny>>)>> = ForkCell::new(Vec::new);

fn ended() -> MutexGuard<'static, Vec<(Tool, Vec<Py<PyAny>>)>> {
    ENDED
        .get()
        .lock()
        .expect("nothing panics while holding the lock on the unwinds that outlived a thread")
}

/// give back the ids of the unwinds whose threads have ended
pub(crate) fn give_back_ids(python: Python<'_>) -> PyResult<()> {
    let over = std::mem::take(&mut *ended());
    for (tool, held) in over {
        tool.give_back(python)?;
        let_go(held);
    }
    session::refresh_events(python)
}

thread_local! {
    /// the unwind this thread is making, if it is making one
    static UNWIND: RefCell<Making> = const { RefCell::new(Making(None)) };

    /// the line this thread was held at on the way past bpd's own tool, which may
    /// still be about to be told of it
    static HELD_AT: RefCell<Option<HeldAt>> = const { RefCell::new(None) };

    /// whether what a restart took out of its frames is being let go of
    static LETTING_GO: Cell<bool> = const { Cell::new(false) };
}

/// a `LINE` event the landing's tool held the thread in, which bpd's own tool is
/// told of straight after or not at all
///
/// so it is good until this thread runs an instruction. the one the line begins
/// with is next, and bpd's own tool is told of it: see [`Awaiting`]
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

/// the code objects a thread's next instruction is waited for in, and by how many
static AWAITED: ForkCell<BTreeMap<usize, (Py<PyAny>, usize)>> = ForkCell::new(BTreeMap::new);

fn awaited() -> MutexGuard<'static, BTreeMap<usize, (Py<PyAny>, usize)>> {
    AWAITED
        .get()
        .lock()
        .expect("nothing panics while holding the lock on the code a landing waits in")
}

/// `INSTRUCTION` wanted on a code object, until this thread runs one of it
///
/// measured on 3.13, 3.14, 3.14t and 3.15: armed in a `LINE` callback, it is told of
/// the very instruction the line begins with, whether or not the same tool was told
/// of the line. `the_interpreter_tells_of_an_instruction_armed_as_its_line_is_announced`
/// fails if that changes
struct Awaiting(usize);

impl Awaiting {
    fn on(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let address = code.as_ptr() as usize;
        awaited()
            .entry(address)
            .or_insert_with(|| (code.clone().unbind(), 0))
            .1 += 1;
        let awaiting = Self(address);
        session::refresh_code(code.py(), code)?;
        // an attribute breakpoint has it armed there already, and may have forgotten
        // the instructions that use none
        if crate::attributes::armed() {
            events::restart(code.py())?;
        }
        Ok(awaiting)
    }
}

impl Drop for Awaiting {
    fn drop(&mut self) {
        let mut awaited = awaited();
        // a forked child has none of its parent's
        let Some(entry) = awaited.get_mut(&self.0) else {
            return;
        };
        entry.1 -= 1;
        if entry.1 == 0 {
            let freed = awaited.remove(&self.0);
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
    let awaited = awaited().contains_key(&address);
    events::Local {
        line: awaited,
        instruction: awaited,
        ..events::Local::default()
    }
}

/// whether any thread's next instruction is waited for, so that none may be
/// forgotten
pub(crate) fn awaiting_anywhere() -> bool {
    !awaited().is_empty()
}

/// this thread has run an instruction, so the line it was held at is behind it
pub(crate) fn gone_on(python: Python<'_>) -> PyResult<()> {
    match HELD_AT.with(|cell| cell.borrow_mut().take()) {
        Some(held_at) => held_at.over(python),
        None => Ok(()),
    }
}

impl HeldAt {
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
    Ok(in_flight_here() && !matches!(standing(python)?, Standing::Lost))
}

/// whether a finaliser of the program's is what this thread is running for bpd
pub(crate) fn letting_go() -> bool {
    LETTING_GO.get()
}

/// how an unwind of this thread's is getting on, by the frame that is running
enum Standing {
    /// there is none, or a frame above the target is still returning
    OnTheWay,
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
fn in_flight_here() -> bool {
    UNWIND.with(|cell| cell.borrow().0.is_some())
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
        .map(|frame| Ok((frame.clone().unbind(), inplace::Sent::back(frame)?)))
        .collect::<PyResult<Vec<_>>>()?;
    // before the events are decided, because it is one of the things that decide them
    let counted = Counted::one();
    // a step in flight on this thread is taken off for the reason `steps::arm`
    // takes off a restart, and whatever this stop armed that nothing needs any
    // more comes off with it: nothing asks again before the landing
    steps::cancel(python)?;
    session::refresh_events(python)?;
    let Some(tool) = Tool::claim(&code)? else {
        return Ok(Err(Unresettable::NoToolIdLeft));
    };

    // nothing above this point has touched the program. from here it has
    let (reset, held) = plan.make(python);
    let replaced = UNWIND.with(|cell| {
        cell.borrow_mut().0.replace(Unwind {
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
        let found = UNWIND.with(|cell| match &cell.borrow().0 {
            None => Some(Standing::OnTheWay),
            Some(unwind) if unwind.above.iter().any(|(above, _)| frame.is(above)) => {
                Some(Standing::OnTheWay)
            }
            Some(unwind) if frame.is(&unwind.target) => Some(if unwind.landing.is_here() {
                Standing::Arrived
            } else {
                Standing::Lost
            }),
            Some(_) => None,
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
    let mut entry = PyErr::from_value(exception.clone())
        .traceback(python)
        .map(Bound::into_any);
    while let Some(one) = entry {
        let frame = one.getattr("tb_frame")?;
        let at: i64 = one.getattr("tb_lasti")?.extract()?;
        entry = one.getattr("tb_next")?.extract()?;
        let sent = UNWIND.with(|cell| {
            cell.borrow().0.as_ref().and_then(|unwind| {
                unwind
                    .above
                    .iter()
                    .map(|(above, sent)| (above, *sent))
                    .chain([(&unwind.target, unwind.sent)])
                    .find(|(of_it, _)| frame.is(of_it))
                    .map(|(_, sent)| sent)
            })
        });
        if sent.is_some_and(|sent| sent.was_in_it(at, entry.is_some())) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// take this thread's unwind, once it is known to be over
fn take() -> Unwind {
    UNWIND
        .with(|cell| cell.borrow_mut().0.take())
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
    let unwind = take();
    unwind.tool.give_back(python)?;
    let session = events::Inside::enter();
    let mut held = unwind.held;
    held.extend(unwind.above.into_iter().map(|(frame, _)| frame));
    let_go(held);
    if session.is_none() {
        return Ok(());
    }
    if let Some(raised) = raised {
        exceptions::told_of(raised);
    }
    let reached_a_handler = raised.is_some() && matches!(inside, held::Inside::Unmovable(_));
    let _held = held::enter(inside);
    let at = frames::describe_where(&events::current_frame(python)?)?;
    session::stop(
        python,
        events::thread_ident(python)?,
        StopReason::RestartAbandoned {
            function: unwind.function,
            wanted: at.line,
            file: at.file,
            line: at.line,
            why: Abandoned::AnotherToolRaised {
                error: raised
                    .map(|raised| conditions::capture(python, &PyErr::from_value(raised.clone()))),
                reached_a_handler,
            },
        },
    )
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
    if !matches!(standing(python)?, Standing::Lost) {
        return Ok(Before::Settled);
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
            Ok((held_at.code.is(code)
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
#[pyfunction]
fn on_landing_line<'py>(
    python: Python<'py>,
    code: &Bound<'py, PyAny>,
    line: u32,
) -> PyResult<Bound<'py, PyAny>> {
    let answer = python.None().into_bound(python);
    // a frame above can be running the target's own code, when the function calls
    // itself, and cpython announces the line of the return it was sent to
    match standing(python)? {
        Standing::OnTheWay => return Ok(answer),
        Standing::Arrived => {}
        // a tracer can send the frame somewhere as it is told of the same line. it
        // has still been returned into, and has a value to be rid of
        Standing::Lost if sent_elsewhere(python, code)? => {}
        Standing::Lost => {
            let from = where_it_is(python)?;
            abandoned(python, held::Inside::Line, None)?;
            held_at(python, code, line, where_it_is(python)? == from)?;
            return Ok(answer);
        }
    }
    let unwind = take();
    let target = unwind.target.bind(python);
    // before anything of the program's can run, and it cannot fail. from here the
    // frame is one the program can go on with
    let mut held = unwind.held;
    unwind.landing.make(python, &mut held);
    held.extend(unwind.above.into_iter().map(|(frame, _)| frame));
    let _ours = catches::ours();
    unwind.tool.give_back(python)?;

    // a session that ended while this was in flight has nobody to tell. the frame
    // is run again all the same, because there is no other way for it to go on
    let inside = events::Inside::enter();
    let_go(held);
    if inside.is_none() {
        return Ok(answer);
    }

    let _held = held::enter(held::Inside::Line);
    let reset = Reset {
        frame: frames::describe_where(target)?,
        ..unwind.reset
    };
    session::stop(
        python,
        events::thread_ident(python)?,
        StopReason::FrameReset(reset),
    )?;
    held_at(python, code, line, false)?;
    Ok(answer)
}

/// whether the target was moved in the event it was to land in, and have it land
/// where it is now if it was
fn sent_elsewhere(python: Python<'_>, code: &Bound<'_, PyAny>) -> PyResult<bool> {
    let _ours = catches::ours();
    let frame = events::current_frame(python)?;
    if !UNWIND.with(|cell| {
        let unwind = cell.borrow();
        unwind
            .0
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
    let unannounced = breakpoints::bound_at(code.as_ptr() as usize, frames::line_now(&frame)?);
    UNWIND.with(|cell| {
        if let Some(unwind) = &mut cell.borrow_mut().0 {
            unwind.landing = landing;
            unwind.reset.unannounced = unannounced;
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
    if !matches!(standing(python)?, Standing::OnTheWay) {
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
    if !matches!(standing(python)?, Standing::OnTheWay) {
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

/// the code object each claimed id has events on, or null for one bpd has not
/// claimed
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
    /// for each event, its bit and the callback for it
    events: [(u32, Py<PyAny>); 4],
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
    let found = Monitoring {
        events: [
            (
                bit("LINE")?,
                wrap_pyfunction!(on_landing_line, &module)?
                    .into_any()
                    .unbind(),
            ),
            (
                bit("PY_START")?,
                wrap_pyfunction!(on_landing_start, &module)?
                    .into_any()
                    .unbind(),
            ),
            (
                bit("PY_UNWIND")?,
                wrap_pyfunction!(on_landing_unwind, &module)?
                    .into_any()
                    .unbind(),
            ),
            (
                bit("EXCEPTION_HANDLED")?,
                wrap_pyfunction!(on_landing_handled, &module)?
                    .into_any()
                    .unbind(),
            ),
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

    /// set the events of an id, for the program and on one code object
    fn set(&self, code: &Bound<'_, PyAny>, id: u8, (program, local): (u32, u32)) -> PyResult<()> {
        let python = code.py();
        self.set_events.bind(python).call1((id, program))?;
        self.set_local_events
            .bind(python)
            .call1((id, code, local))?;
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
    fn disarm(&self, code: &Bound<'_, PyAny>, id: u8) -> PyResult<()> {
        let python = code.py();
        self.set(code, id, (0, 0))?;
        for (event, _) in &self.events {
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
    code: Py<PyAny>,
    /// the events it had for the program, and on the target's code
    events: (u32, u32),
    /// what it had registered, for each of [`Monitoring::events`]
    callbacks: Vec<Py<PyAny>>,
}

impl Tool {
    /// claim an id and arm it on the code a landing is made in
    ///
    /// `None` when every id is taken
    fn claim(code: &Bound<'_, PyAny>) -> PyResult<Option<Self>> {
        let python = code.py();
        let monitoring = monitoring(python)?;
        for id in TRIED {
            if !monitoring.is_free(python, id)? {
                continue;
            }
            let kept = code.clone().into_ptr();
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
            return match Self::arm(monitoring, id, code) {
                Ok(tool) => Ok(Some(tool)),
                Err(error) => {
                    monitoring.disarm(code, id)?;
                    unclaim(python, id);
                    Err(error)
                }
            };
        }
        Ok(None)
    }

    fn arm(monitoring: &Monitoring, id: u8, code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let python = code.py();
        let events = (
            monitoring.get_events.bind(python).call1((id,))?.extract()?,
            monitoring
                .get_local_events
                .bind(python)
                .call1((id, code))?
                .extract()?,
        );
        let mut callbacks = Vec::with_capacity(monitoring.events.len());
        for (event, callback) in &monitoring.events {
            callbacks.push(monitoring.register(python, id, *event, callback)?);
        }
        // to nothing first. a line the id's last tool disabled is one this tool
        // would never be told of, and taking a code object's events to zero is
        // what undoes that
        monitoring.set(code, id, (0, 0))?;
        let bit = |event: usize| monitoring.events[event].0;
        monitoring.set(
            code,
            id,
            (
                bit(PY_UNWIND) | bit(EXCEPTION_HANDLED),
                bit(LINE) | bit(PY_START),
            ),
        )?;
        Ok(Self {
            id,
            code: code.clone().unbind(),
            events,
            callbacks,
        })
    }

    /// put the id back as it was found, and give it up
    fn give_back(self, python: Python<'_>) -> PyResult<()> {
        let monitoring = monitoring(python)?;
        monitoring.set(self.code.bind(python), self.id, self.events)?;
        for ((event, _), callback) in monitoring.events.iter().zip(&self.callbacks) {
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
    let mine = UNWIND.with(|cell| cell.borrow().0.as_ref().map(|unwind| unwind.tool.id));
    IN_FLIGHT.store(usize::from(mine.is_some()), Ordering::Release);
    for id in TRIED {
        let code = CLAIMED[usize::from(id)].load(Ordering::Acquire);
        if code.is_null() || mine == Some(id) {
            continue;
        }
        let monitoring = monitoring(python)?;
        // SAFETY: the table's own reference, which [`unclaim`] releases after
        let code = unsafe { Bound::from_borrowed_ptr(python, code) };
        if !monitoring.is_free(python, id)? {
            monitoring.disarm(&code, id)?;
        }
        unclaim(python, id);
    }
    Ok(())
}
