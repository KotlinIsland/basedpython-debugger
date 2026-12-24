//! the exception being handled, across a move that leaves a handler
//!
//! a jump, a forced return and the caller's move back to a call are each an
//! assignment to `f_lineno`, and cpython's move pops the frame's stack down to where it lands. a popped slot cpython
//! reads as an exception is written into `tstate->exc_info`, which is right for
//! the slot a handler's `PUSH_EXC_INFO` saved the previous exception in and
//! wrong for the exception a handler is **entered** with, before that push has
//! run: a `with`'s handler carries the `with` line, and a move made at its line
//! event leaves the discarded exception as `sys.exception()` for the rest of
//! the run. see [`crate::bytecode::stacks`], which tells the two apart
//!
//! so each of those moves goes through here, the same way: [`leaving`] reads what the
//! frame's stack holds before the move, and [`Leaving::moved`] puts back what
//! cpython got wrong and says which exceptions in flight the move threw away
//!
//! a frame run again where it stands is not moved by cpython at all — see
//! [`crate::inplace`] — so nothing is put right after it. what its stack says was
//! being handled before it is read by [`standing`], and [`handle`] makes that so
//!
//! this is the rule the retry's own put back was the first instance of. it was
//! called from the retry alone, and a jump, an in-place reset and a rewind from
//! the same `with` line left `ValueError('first time')` as `sys.exception()` on
//! every later line, outside every handler

#![allow(
    unsafe_code,
    reason = "the handled exception has no python-level setter, and the getter \
              is read through the same api so the two sides agree"
)]

use bpd_core::PythonError;
use pyo3::prelude::*;

use crate::bytecode::stacks::{self, Kind};
use crate::{conditions, interpframe};

/// what a frame's stack held before a move, for the move to be squared with
#[must_use = "a move out of a handler is only right once `moved` has put back \
              what cpython got wrong"]
pub(crate) struct Leaving {
    /// what `sys.exception()` answered before the move
    handled: Option<Py<PyAny>>,
    /// the kinds of the frame's stack where it was
    stack: Vec<Kind>,
    /// the exception each in-flight slot of it held, by slot
    in_flight: Vec<(usize, Py<PyAny>)>,
}

/// read what a move of `frame` has to put right, before it is made
///
/// the frame is the one the thread is executing, held at a line event — the
/// only place cpython moves a frame from
///
/// [`interpframe::Unreachable`] only when the frame **has** an exception in
/// flight and this build's frame layout cannot be read to say which one: a
/// move would then throw away something bpd could not name, and the caller
/// says so rather than reporting a move whose effect it did not see
pub(crate) fn leaving(
    frame: &Bound<'_, PyAny>,
) -> PyResult<Result<Leaving, interpframe::Unreachable>> {
    let python = frame.py();
    let code = frame.getattr("f_code")?;
    let lasti: u32 = frame.getattr("f_lasti")?.extract()?;
    let stack = stacks::at(&code, lasti)?.unwrap_or_else(|| {
        unreachable!(
            "the frame is executing offset {lasti}, so cpython's own walk of its \
             code reaches it"
        )
    });
    let mut in_flight = Vec::new();
    for index in stacks::uncaught(&stack) {
        match exceptions_in(frame, index, stack[index], lasti)? {
            Ok(held) => in_flight.extend(held.into_iter().map(|held| (index, held.unbind()))),
            Err(why) => return Ok(Err(why)),
        }
    }
    Ok(Ok(Leaving {
        handled: handled_exception(python).map(Bound::unbind),
        stack,
        in_flight,
    }))
}

impl Leaving {
    /// the move was made: put back what cpython got wrong, and say what it threw
    /// away
    ///
    /// cpython pops the slots above where the frame lands, top first, and each
    /// one it reads as an exception becomes `sys.exception()` — so the last word
    /// is the **deepest** of those. a saved slot there is right. a raw one is
    /// the exception the handler was entered with, and the right answer is what
    /// was being handled before the move: nothing had been pushed over it yet
    ///
    /// the answer is every in-flight exception in a popped slot, innermost
    /// first and each once — a handler that copies its exception holds it
    /// twice. [`named`] is what says them
    pub(crate) fn moved<'py>(self, frame: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
        let python = frame.py();
        let code = frame.getattr("f_code")?;
        let landed: u32 = frame.getattr("f_lasti")?.extract()?;
        let kept = stacks::at(&code, landed)?
            .unwrap_or_else(|| {
                unreachable!("cpython moves a frame only to an offset its own walk reaches")
            })
            .len();
        assert!(
            kept <= self.stack.len(),
            "cpython moves a frame only to a stack no deeper than the one it \
             leaves, and offset {landed} keeps {kept} of {:?}",
            self.stack
        );

        if self.stack[kept..]
            .iter()
            .find(|kind| kind.is_an_exception())
            .is_some_and(|deepest| *deepest == Kind::Raw)
        {
            put_back_handled(self.handled.as_ref().map(|handled| handled.bind(python)));
        }

        Ok(self.thrown(python, kept))
    }

    /// the in-flight exceptions in the slots from `kept` up, innermost first and
    /// each once
    fn thrown<'py>(&self, python: Python<'py>, kept: usize) -> Vec<Bound<'py, PyAny>> {
        let mut thrown: Vec<Bound<'py, PyAny>> = Vec::new();
        for (index, exception) in &self.in_flight {
            let exception = exception.bind(python);
            if *index >= kept && !thrown.iter().any(|had| had.is(exception)) {
                thrown.push(exception.clone());
            }
        }
        thrown
    }
}

/// what the client is told of exceptions a move threw away
///
/// suppressed, because naming an exception runs its `__str__`, which is the
/// program's code
pub(crate) fn named(python: Python<'_>, thrown: &[Bound<'_, PyAny>]) -> Vec<PythonError> {
    // a restart is answered under the suppression its decision already holds,
    // and a suppression does not nest
    let _suppressed = (!conditions::evaluating()).then(conditions::suppress);
    thrown
        .iter()
        .map(|exception| conditions::capture(python, &PyErr::from_value(exception.clone())))
        .collect()
}

/// the exceptions in a slot a handler keeps one in, or a list of them
///
/// none when nothing is in flight there after all: an `except*` whose clauses
/// matched everything leaves the slot holding `None`, and what it ends with
/// re-raises nothing
fn exceptions_in<'py>(
    frame: &Bound<'py, PyAny>,
    index: usize,
    kind: Kind,
    lasti: u32,
) -> PyResult<Result<Vec<Bound<'py, PyAny>>, interpframe::Unreachable>> {
    let held = match interpframe::stack_object(frame, index)? {
        Ok(Some(held)) => held,
        Ok(None) => unreachable!(
            "slot {index} of the stack at offset {lasti} is where a handler keeps \
             the exception it was entered with, and it holds no object"
        ),
        Err(why) => return Ok(Err(why)),
    };
    let held = if kind == Kind::Collected {
        // the last raised first, as the slots are read
        let mut raised: Vec<Bound<'py, PyAny>> = held
            .cast::<pyo3::types::PyList>()
            .unwrap_or_else(|_| {
                unreachable!(
                    "slot {index} of the stack at offset {lasti} is where an \
                     `except*` keeps a list, and it holds a `{}`",
                    held.get_type()
                )
            })
            .iter()
            .collect();
        raised.reverse();
        raised
    } else {
        vec![held]
    };
    let exceptions: Vec<Bound<'py, PyAny>> =
        held.into_iter().filter(|one| !one.is_none()).collect();
    for one in &exceptions {
        assert!(
            one.is_instance_of::<pyo3::exceptions::PyBaseException>(),
            "slot {index} of the stack at offset {lasti} is where a handler keeps \
             what it was entered with, and it holds a `{}`",
            one.get_type()
        );
    }
    Ok(Ok(exceptions))
}

/// what a frame's stack says about exceptions, for a restart that empties it
pub(crate) struct Standing<'py> {
    /// every exception in flight in it, innermost first and each once
    pub(crate) in_flight: Vec<Bound<'py, PyAny>>,
    /// what was being handled before the outermost handler it is inside began,
    /// or `None` for a frame inside no handler
    pub(crate) before: Option<Handled>,
}

/// what `sys.exception()` is to answer: an exception, or that there is none
pub(crate) struct Handled(Option<Py<PyAny>>);

/// read what a frame's stack says about exceptions, `stack` being what is live
/// on it
pub(crate) fn standing<'py>(
    frame: &Bound<'py, PyAny>,
    stack: &[Kind],
) -> PyResult<Result<Standing<'py>, interpframe::Unreachable>> {
    let lasti: u32 = frame.getattr("f_lasti")?.extract()?;
    let mut standing = Standing {
        in_flight: Vec::new(),
        before: None,
    };
    let uncaught = stacks::uncaught(stack);
    for (index, kind) in stack.iter().enumerate().rev() {
        if !kind.is_an_exception() && *kind != Kind::Collected {
            continue;
        }
        let held = match exceptions_in(frame, index, *kind, lasti)? {
            Ok(held) => held,
            Err(why) => return Ok(Err(why)),
        };
        if *kind == Kind::Saved {
            // the walk is from the top, so the deepest is the last word
            standing.before = Some(Handled(held.into_iter().next().map(Bound::unbind)));
        } else if uncaught.contains(&index) {
            for held in held {
                if !standing.in_flight.iter().any(|had| had.is(&held)) {
                    standing.in_flight.push(held);
                }
            }
        }
    }
    Ok(Ok(standing))
}

/// make `handled` what `sys.exception()` answers, and keep what it answered
///
/// kept for the reason [`interpframe::Move::make`] keeps what it takes out:
/// the exception can be the last holder of a whole stack of the program's
/// objects
pub(crate) fn handle(python: Python<'_>, handled: &Handled, held: &mut Vec<Py<PyAny>>) {
    held.extend(handled_exception(python).map(Bound::unbind));
    put_back_handled(handled.0.as_ref().map(|handled| handled.bind(python)));
}

/// what `sys.exception()` answers, read without running anything of the program
fn handled_exception(python: Python<'_>) -> Option<Bound<'_, PyAny>> {
    // SAFETY: `PyErr_GetHandledException` is public api since 3.11 and returns
    // a new reference or null, and this thread holds the interpreter
    unsafe { Bound::from_owned_ptr_or_opt(python, pyo3::ffi::PyErr_GetHandledException()) }
}

/// make `handled` what `sys.exception()` answers again
fn put_back_handled(handled: Option<&Bound<'_, PyAny>>) {
    let pointer = handled.map_or(std::ptr::null_mut(), Bound::as_ptr);
    // SAFETY: `PyErr_SetHandledException` is public api since 3.11, takes a
    // borrowed reference or null for none, and this thread holds the
    // interpreter
    unsafe {
        pyo3::ffi::PyErr_SetHandledException(pointer);
    }
}
