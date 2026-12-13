//! stepping, which is one thread's business
//!
//! a stop holds one thread and the rest of the program keeps running, so a step
//! steps **one** thread and says nothing about the others. the state of a step
//! therefore lives in a thread local: the thread that asked is the thread that
//! is held, the thread that arms it, and the thread every event about it
//! arrives on
//!
//! ## a step follows a frame, not a code object
//!
//! the thing a step is "in" is a frame, and a code object is not one. a
//! recursive call re-enters the same code object in a different frame, and a
//! generator or a coroutine re-enters the same code object in the **same**
//! frame. so the step holds the frame object itself and compares identity
//!
//! it holds a **strong** reference to it, and that is load bearing rather than
//! tidy: the address of a frame that has been freed is handed straight back to
//! the next one. two coroutines awaited one after another from the same line
//! get the same frame address, which
//! `a_coroutine_awaited_from_two_places_steps_into_the_right_one` would not
//! catch a pointer comparison out on unless something kept the first alive
//!
//! ## what leaves a frame, and what does not
//!
//! `PY_RETURN` and `PY_UNWIND` finish a frame. `PY_YIELD` does not — it hands
//! control away and the frame is resumed later, still holding its locals and
//! still where the step is. so a step over an `await` lands on the next line of
//! the same coroutine rather than somewhere in the event loop, and a step out
//! of a generator runs it to its end rather than to its next `yield`
//!
//! ## where a finished frame puts the step, and why the two ways differ
//!
//! a **return** hands control straight back to the caller, at the instruction
//! after the call. that is where the step goes, and waiting for the caller to
//! reach a *line* instead is wrong twice over. cpython covers the call, the pop
//! of its result and — when the call is the caller's last statement — the
//! caller's own return with **one** line table entry, so the line event for it
//! has already been and gone: a step waiting for another one is waiting for
//! something that will not happen, and follows the caller out too, and its
//! caller, until the program ends. even where a next line does exist, running
//! on to it spends the value the call returned before anyone can look at it
//!
//! an **unwind** is not the same event wearing a different name. the caller is
//! still propagating, and where it comes to rest is the first line of whichever
//! handler catches — a line, and not one that can be worked out from here. so a
//! return lands on the next instruction and an unwind on the next line
//!
//! ## what it costs
//!
//! arming a step calls `restart_events()`. a line of the frame being stepped in
//! may have run before and told the interpreter never to offer it again — which
//! is exactly what a breakpoint in that function makes happen — and a step that
//! silently skipped it would land somewhere other than where it said. there is
//! no per-location undo, so the process-wide one is what there is
//!
//! what a step wants of the interpreter lives in [`crate::armed`], shared with
//! the other operation that arms instrumentation and lets a thread go — a
//! restart. the two are different operations and what they need is the same
//! shape, so the registry the event path reads is one rather than two

use std::cell::RefCell;

use bpd_core::StepKind;
use pyo3::prelude::*;

use crate::armed::{self, Interest};
use crate::{events, frames, session};

/// what a step is waiting for in the frame it follows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Landing {
    /// nothing yet — a step out has not left the frame it was asked in
    NotYet,
    /// the next line of it
    Line,
    /// the next instruction of it, which is where a call it made returned to
    ///
    /// only ever set on a caller, and only from the return that put the step
    /// there. it is taken off again at the first instruction that arrives, so
    /// the most expensive event `sys.monitoring` has is armed across a window
    /// one instruction wide
    Instruction,
}

/// how the frame a step was following came to an end
#[derive(Debug, Clone, Copy)]
pub(crate) enum Finish {
    /// it returned, and the caller is at the call
    Returned,
    /// an exception left it, and the caller is still propagating
    Unwound,
}

impl Finish {
    /// what the step that was in that frame waits for in the caller
    fn landing(self) -> Landing {
        match self {
            Self::Returned => Landing::Instruction,
            Self::Unwound => Landing::Line,
        }
    }
}

/// one thread's step, held on that thread
#[derive(Debug)]
struct Step {
    kind: StepKind,
    /// the interpreter's identity for the thread, which keys the interest
    thread: u64,
    /// the frame the step is following
    frame: Py<PyAny>,
    /// the code objects it has armed, so they can be put back as they were
    armed: Vec<Py<PyAny>>,
    /// what reaching `frame` again means for this step
    landing: Landing,
    /// whether a frame this thread enters is what it follows next
    entering: bool,
    /// the one call of the line the step was asked to go into, by its offset
    ///
    /// until that call enters a frame, no other frame entered is a landing:
    /// the line's other calls, and anything they call, are gone through
    target: Option<u32>,
    /// whether the frame it follows is one it is only passing through — code at
    /// no line, or the launcher's — rather than one it could land in
    through: bool,
    /// the line of the frame it follows that is not a landing, because the
    /// step came back into the middle of it from a frame it passed through
    ///
    /// re-arming a frame part way through a line can offer that line again, and
    /// a step in that came back out of a helper it could not land in has not
    /// left the line it was asked about. what it lands on is a different line,
    /// or a call — which is `step` in gdb, that goes on until the line changes
    not_again: Option<u32>,
}

thread_local! {
    /// the step this thread is making, if it is making one
    static STEP: RefCell<Option<Step>> = const { RefCell::new(None) };
}

/// whether this thread is stepping
pub(crate) fn armed_here() -> bool {
    STEP.with(|cell| cell.borrow().is_some())
}

/// begin a step on the thread that is about to be let go
///
/// called from the stop the step was asked for, so `sys._getframe()` is the
/// frame that stopped and the step follows it from here
pub(crate) fn arm(
    python: Python<'_>,
    thread: u64,
    kind: StepKind,
    target: Option<u32>,
) -> PyResult<()> {
    debug_assert!(
        !armed_here(),
        "a thread is held while it is stepping, so it cannot be asked to step \
         again until the step it is making has landed"
    );

    // a restart in flight on this thread is taken off first. both want the same
    // registry entry, and a thread asked to step while one was armed used to
    // replace it silently — which de-instrumented the caller and left the
    // restart unable to land. a step is armed only when a stop ends, and
    // the hold that made the stop took the restart off and said so on it, so
    // there is nothing here to take off — and one found would be taken off
    // with nobody told, after the stop that should have said so was sent
    let taken = crate::restarts::cancel(python)?;
    assert!(
        taken.is_none(),
        "a step is armed at the end of a stop, and every hold takes a restart \
         off and reports it on the stop it makes, so none is armed here: {taken:?}"
    );

    let frame = events::current_frame(python)?;
    let mut step = Step {
        kind,
        thread,
        frame: frame.clone().unbind(),
        armed: Vec::new(),
        landing: if matches!(kind, StepKind::Out) {
            Landing::NotYet
        } else {
            Landing::Line
        },
        entering: matches!(kind, StepKind::In),
        target,
        through: false,
        not_again: None,
    };

    armed::hold(
        thread,
        Interest {
            entering: step.entering,
            ..Interest::default()
        },
    );

    watch(python, &mut step, &frame.getattr("f_code")?)?;
    STEP.with(|cell| *cell.borrow_mut() = Some(step));

    // a line of this frame that has already run told the interpreter never to
    // offer it again. there is no per-location undo, so the step that has to be
    // offered it pays for the process-wide one
    armed::restart_locations(python)?;
    session::refresh_events(python)
}

/// take this thread's step off, wherever it got to
///
/// a no-op when there is none, so the line path can call it whenever something
/// else decided to hold the thread
pub(crate) fn cancel(python: Python<'_>) -> PyResult<()> {
    let taken = STEP.with(|cell| cell.borrow_mut().take());
    match taken {
        Some(step) => release(python, &step),
        None => Ok(()),
    }
}

/// a line of a code object some step watches is about to run
///
/// the step it belongs to, when it belongs to this thread's and this thread's
/// is waiting for exactly this frame
pub(crate) fn reached_line(python: Python<'_>) -> PyResult<Option<StepKind>> {
    reaching(python, Landing::Line)
}

/// an instruction of a code object some step watches is about to run
///
/// the caller a return put a step in, reached again — which is the landing for
/// every step whose frame finished, because a return comes back mid-line
pub(crate) fn reached_instruction(python: Python<'_>) -> PyResult<Option<StepKind>> {
    reaching(python, Landing::Instruction)
}

/// this thread reached a `waited` event in a code object some step watches
fn reaching(python: Python<'_>, waited: Landing) -> PyResult<Option<StepKind>> {
    decide(python, |python, step| {
        if step.landing != waited {
            return Ok(Outcome::Carry);
        }
        let frame = events::current_frame(python)?;
        if !frame.is(step.frame.bind(python)) {
            // the same code object in another frame: a recursive call, or a
            // second generator built from the same function
            return Ok(Outcome::Carry);
        }

        // the launcher's own code is how the program was started, and a step
        // that came back into it — the program's module returning into the
        // import hook that ran it — goes on through it to wherever it returns.
        // only its finishing is waited for, so none of its lines are offered
        let code = frame.getattr("f_code")?;
        if frames::is_launchers(&code) || crate::libraries::skips(&code)? {
            follow(python, step, frame, Landing::NotYet)?;
            return Ok(Outcome::Carry);
        }

        // **line 0 is not a line.** it is what an instruction no source line is
        // behind reports — `by run` gives every line the transpiler wrote on its
        // own line 0 of the `.by` — and a step held there would be a stop the
        // editor cannot show. so it goes on to the next line that is one, which
        // for a helper with none at all is the line its caller resumes on. gdb's
        // `step` goes through a function without line information for the same
        // reason. a return that came back into such a line waits for the next
        // line rather than the next instruction
        let line = frames::line_now(&frame)?;
        if line == 0 {
            if waited == Landing::Instruction {
                follow(python, step, frame, Landing::Line)?;
            }
            return Ok(Outcome::Carry);
        }
        if waited == Landing::Line && step.not_again == Some(line) {
            return Ok(Outcome::Carry);
        }
        Ok(Outcome::Land)
    })
}

/// a step in that is passing through code it cannot land in still lands in the
/// first frame that code calls
///
/// following a frame stops a step in from entering others, because the frame it
/// follows is where it has already arrived. a frame passed through is not
/// arrived at: what a step into a call through a helper is looking for is the
/// function the helper calls
fn go_on_entering(python: Python<'_>, step: &mut Step, whatever_the_kind: bool) -> PyResult<()> {
    if (step.kind != StepKind::In && !whatever_the_kind) || step.entering {
        return Ok(());
    }
    step.entering = true;
    armed::amend(step.thread, |interest| interest.entering = true);
    session::refresh_events(python)
}

/// this thread entered a frame — a call, a resumption, or a `throw()` into one
pub(crate) fn entered_frame(python: Python<'_>) -> PyResult<()> {
    decide(python, |python, step| {
        if !step.entering {
            return Ok(Outcome::Carry);
        }
        let frame = events::current_frame(python)?;
        // the step's own frame waking up is not a frame it entered. it is the
        // one it was already in, and the next line of it is still the landing
        if frame.is(step.frame.bind(python)) {
            return Ok(Outcome::Carry);
        }
        // a step into one call of the line enters only what that call enters:
        // a frame whose caller is the line's frame, stopped at that call. every
        // other frame — the line's other calls, and what they call — is gone
        // through. once it is entered the step is an ordinary step in from
        // there, which is what passes through a library or a launcher on the way
        if let Some(target) = step.target {
            let caller = frame.getattr("f_back")?;
            let from_the_call = caller.is(step.frame.bind(python))
                && caller.getattr("f_lasti")?.extract::<i64>()? == i64::from(target);
            if !from_the_call {
                return Ok(Outcome::Carry);
            }
            step.target = None;
        }
        // a frame of the launcher's is never where a step into lands, and with
        // just-my-code on neither is a library's. the step goes on waiting to
        // enter one that is the program's, which is what they call next
        let code = frame.getattr("f_code")?;
        if frames::is_launchers(&code) || crate::libraries::skips(&code)? {
            return Ok(Outcome::Carry);
        }
        follow(python, step, frame, Landing::Line)?;
        Ok(Outcome::Carry)
    })?;
    Ok(())
}

/// a frame finished — returned, or was left by an exception
///
/// deliberately not a yield: that suspends a frame rather than finishing it
pub(crate) fn left_frame(python: Python<'_>, finish: Finish) -> PyResult<()> {
    decide(python, |python, step| {
        let frame = events::current_frame(python)?;
        if !frame.is(step.frame.bind(python)) {
            return Ok(Outcome::Carry);
        }

        let caller = frame.getattr("f_back")?;
        if caller.is_none() || frames::is_entry(&caller)? {
            // there is no frame above this one that bpd would ever report, so
            // the step has nowhere left to land. it is given up rather than
            // left armed, and what the program does next — finish, or raise —
            // is what the client is told about
            return Ok(Outcome::Abandon);
        }
        // a step in that went through a frame it could not land in, and came
        // out again without entering anything, is still a step in from where it
        // started: it goes on to the next line, or into the next call, rather
        // than stopping mid-way through the line it was asked about
        let passed_through = step.through && step.kind == StepKind::In;
        let landing = if passed_through {
            Landing::Line
        } else {
            finish.landing()
        };
        follow(python, step, caller.clone(), landing)?;
        if passed_through {
            step.not_again = Some(frames::line_now(&caller)?);
            go_on_entering(python, step, false)?;
        }
        Ok(Outcome::Carry)
    })?;
    Ok(())
}

/// what a step event decided
enum Outcome {
    /// the step goes on
    Carry,
    /// the step is over and the thread is held here
    Land,
    /// the step can never complete and is given up
    Abandon,
}

/// run `decide` against this thread's step, if it has one
///
/// the step is taken out of the cell for the duration, so nothing that runs
/// inside can find it half updated. everything `decide` calls is interpreter
/// state — a frame, a code object, an instrumentation change — and none of it
/// runs the program's code, so nothing re-enters this
fn decide<F>(python: Python<'_>, decide: F) -> PyResult<Option<StepKind>>
where
    F: FnOnce(Python<'_>, &mut Step) -> PyResult<Outcome>,
{
    let Some(mut step) = STEP.with(|cell| cell.borrow_mut().take()) else {
        return Ok(None);
    };

    match decide(python, &mut step) {
        Ok(Outcome::Land) => {
            let kind = step.kind;
            release(python, &step)?;
            Ok(Some(kind))
        }
        Ok(Outcome::Abandon) => {
            release(python, &step)?;
            Ok(None)
        }
        Ok(Outcome::Carry) => {
            STEP.with(|cell| *cell.borrow_mut() = Some(step));
            Ok(None)
        }
        Err(error) => {
            STEP.with(|cell| *cell.borrow_mut() = Some(step));
            Err(error)
        }
    }
}

/// follow a different frame from here on, waiting for `landing` in it
fn follow(
    python: Python<'_>,
    step: &mut Step,
    frame: Bound<'_, PyAny>,
    landing: Landing,
) -> PyResult<()> {
    let code = frame.getattr("f_code")?;
    // a frame the step cannot land in is one it passes through: the launcher's
    // code, and code at no line. decided here, as the step takes the frame up,
    // because cpython may offer such a frame no line event at all — a table
    // that gives every instruction line 0 has none to offer
    let library = crate::libraries::skips(&code)?;
    step.through = library || frames::is_launchers(&code) || frames::line_now(&frame)? == 0;
    // the chosen call is an offset of the frame whose line makes it. a frame
    // taken up after that one has left has other code at that offset, so a
    // target never made is a step in from here on
    if !frame.is(step.frame.bind(frame.py())) {
        step.target = None;
    }
    step.frame = frame.unbind();
    step.landing = landing;
    step.entering = false;
    step.not_again = None;

    let stale = std::mem::take(&mut step.armed);
    armed::amend(step.thread, |interest| {
        interest.watching.clear();
        interest.entering = false;
    });
    for code in &stale {
        session::refresh_code(python, code.bind(python))?;
    }

    watch(python, step, &code)?;
    // a step over or out that came back into a library's code is on its way
    // back to the program's, and the program's code it reaches first may be a
    // function the library calls rather than the one that called the library —
    // a callback, the next task of an event loop. so it lands in whichever
    // comes first
    if step.through && (step.kind == StepKind::In || library) {
        go_on_entering(python, step, true)?;
    }
    session::refresh_events(python)
}

/// arm one code object for this step
fn watch(python: Python<'_>, step: &mut Step, code: &Bound<'_, PyAny>) -> PyResult<()> {
    let wanted = events::Local {
        line: step.landing == Landing::Line,
        instruction: step.landing == Landing::Instruction,
        py_return: true,
        // a step never wants a start on a code object it is following: a frame
        // being entered is caught globally, because "some frame, somewhere"
        // cannot be scoped to a code object that has not been reached yet
        py_start: false,
    };
    armed::amend(step.thread, |interest| {
        interest.watching.insert(code.as_ptr() as usize, wanted);
    });
    step.armed.push(code.clone().unbind());
    session::refresh_code(python, code)
}

/// put back everything a step armed, and forget it
fn release(python: Python<'_>, step: &Step) -> PyResult<()> {
    armed::release(step.thread);

    for code in &step.armed {
        session::refresh_code(python, code.bind(python))?;
    }
    session::refresh_events(python)
}
