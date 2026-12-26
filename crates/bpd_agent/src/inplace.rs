//! running a frame again where it stands, rather than making its caller call again
//!
//! the other way a frame is restarted is [`crate::restarts`]: force it out, let
//! the thread go, and rewind the **caller** to the call so that the interpreter
//! builds a fresh frame. that mechanism asks a great deal of the caller — it has
//! to have a statement after the call, make only that one call on the line, and
//! do nothing on it that runs code of the program — and every one of those is a
//! restart somebody asked for and did not get
//!
//! this asks nothing of the caller, because it never touches it. the frame is
//! put back at the top of its own body with its locals what a frame the
//! interpreter had just built would hold. the caller stays suspended in its
//! `CALL`, and when the frame does finally return, its value goes where the
//! program was always going to put it
//!
//! so `x = f(f2())` restarts `f` without `f2` running twice, and
//! `x = f(obj.attr)` restarts `f` without the property's getter running twice —
//! not because either is analysed and found safe, but because neither is
//! re-executed at all. the same is true of a frame called from C, one reached by
//! `LOAD_ATTR`, and one whose caller's line makes six other calls
//!
//! ## what it is not
//!
//! **the frame object is the same object.** a fresh call makes a new frame, and
//! this does not: `id(frame)` is unchanged, and anything the program is holding
//! that frame by still holds it. that is a real difference from calling again
//! and it is reported rather than glossed
//!
//! ## a frame with others above it
//!
//! those have to go first, and they go by **returning**: each is sent to a
//! return instruction of its own, so what the interpreter runs of it is that one
//! instruction and nothing else. the rest of the line it was called from does not
//! run in the frame below either, because that frame has been sent somewhere too
//! — the next frame out to its own return, and the target to its first line
//!
//! ## it is written, not asked of cpython
//!
//! assigning to `f_lineno` is how a debugger moves a frame, and nothing here does
//! it. cpython moves only the frame that is executing, refuses one with more than
//! 21 values on its stack, and binds every unbound local on the way with a
//! warning through the program's own machinery. so what a move is, is written:
//! see [`crate::interpframe::Move`]
//!
//! which makes the order everything. [`plan`] reads and decides, for **every**
//! frame, and touches none of them; [`Plan::make`] is stores, and cannot stop
//! half way. a frame is only written once what its stack holds has been counted
//! two ways that agree — by the interpreter's own stack pointer, and by walking
//! its code
use bpd_core::{Discarded, Reset, Unresettable};
use pyo3::prelude::*;

use std::cell;

use crate::bytecode::stacks::{self, Kind};
use crate::interpframe::{self, Destination, Move};
use crate::{bytecode, events, frames, handled};

/// run `frame` again from the top of its own body
///
/// the caller has already established that this frame is one bpd will restart —
/// that it is executing, that it is the frame the request named, and that the
/// thread is held in it at a line
pub(crate) fn reset(frame: &Bound<'_, PyAny>) -> PyResult<Result<Reset, Unresettable>> {
    let python = frame.py();
    let plan = match plan(frame, &[])? {
        Ok(plan) => plan,
        Err(why) => return Ok(Err(why)),
    };
    // nothing above this point has touched the program. from here it has
    let (reset, held) = plan.make(python);
    // released now that nothing is half moved, which can run a finaliser of the
    // program's
    crate::unwinds::let_go(held);
    Ok(Ok(Reset {
        frame: frames::describe_where(frame)?,
        ..reset
    }))
}

thread_local! {
    /// whether a frame of this thread's has been put back at its top since the last
    /// time it was let go
    static PUT_BACK: cell::Cell<bool> = const { cell::Cell::new(false) };
}

/// whether an offset is where a frame's body has its `RESUME`
pub(crate) fn at_its_resume(code: &Bound<'_, PyAny>, at: u32) -> PyResult<bool> {
    Ok(bytecode::body(code)?.is_some_and(|body| body.resume == at))
}

/// whether the line a frame is on is the one its body begins with, and still ahead
///
/// true of a function written on one line that stands at its `RESUME`, whichever way
/// it was sent there. the line is announced when the frame gets to it, for as long as
/// its start is instrumented — which a breakpoint on it sees to, see
/// [`crate::breakpoints::local`]
pub(crate) fn has_its_line_ahead(frame: &Bound<'_, PyAny>) -> PyResult<bool> {
    let code = frame.getattr("f_code")?;
    let Some(body) = bytecode::body(&code)? else {
        return Ok(false);
    };
    Ok(at(frame)? == body.resume
        && bytecode::line_at(&code, body.resume)? == bytecode::line_at(&code, body.first)?)
}

/// the breakpoints on the line a frame has been moved to that this pass of it goes by
/// without
pub(crate) fn will_not_fire(frame: &Bound<'_, PyAny>) -> PyResult<Vec<u32>> {
    if has_its_line_ahead(frame)? {
        return Ok(Vec::new());
    }
    Ok(crate::breakpoints::bound_at(
        frame.getattr("f_code")?.as_ptr() as usize,
        frames::line_now(frame)?,
    ))
}

/// have the line a frame begins on announced to it, as this thread is let go
///
/// a function written on one line has its body on the line of its `def`, and cpython
/// announces a line that is the one it was on already only after a `RESUME` nothing
/// has specialised. an instrumented one is not, and bpd's `PY_START` is what
/// instruments it — which it answers with `DISABLE` once it knows the code
pub(crate) fn have_its_line_announced(python: Python<'_>) -> PyResult<()> {
    if !PUT_BACK.take() {
        return Ok(());
    }
    if has_its_line_ahead(&events::current_frame(python)?)? {
        events::restart(python)?;
    }
    Ok(())
}

/// a restart that has been decided for every frame it moves, and not made
pub(crate) struct Plan {
    /// every frame's move, the target's last
    moves: Vec<Move>,
    /// what is to be handled once they are made, for a restart that leaves a
    /// handler
    handled: Option<handled::Handled>,
    reset: Reset,
    /// the frames above the target, innermost first
    pub(crate) discarded: Vec<Discarded>,
}

impl Plan {
    /// move every frame, and hand back what they let go of
    ///
    /// it runs nothing of the program and it cannot fail. what comes back is
    /// still referenced, and dropping it is what can run a finaliser
    pub(crate) fn make(self, python: Python<'_>) -> (Reset, Vec<Py<PyAny>>) {
        let mut held = Vec::new();
        PUT_BACK.set(true);
        for one in self.moves {
            one.make(python, &mut held);
        }
        if let Some(handled) = &self.handled {
            handled::handle(python, handled, &mut held);
        }
        (self.reset, held)
    }
}

/// decide a reset of `target`, with the frames `above` it going first
///
/// `above` is innermost first, and empty when the target is the frame the thread
/// is executing. everything that can refuse does so here
pub(crate) fn plan(
    target: &Bound<'_, PyAny>,
    above: &[Bound<'_, PyAny>],
) -> PyResult<Result<Plan, Unresettable>> {
    let python = target.py();
    let executing = above.is_empty();
    if let Err(why) = resettable(target, executing)? {
        return Ok(Err(why));
    }

    let mut moves = Vec::with_capacity(above.len() + 1);
    let mut discarded = Vec::with_capacity(above.len());
    let mut handling = None;
    for (index, frame) in above.iter().enumerate() {
        let innermost = index == 0;
        if let Err(why) = leaves(frame, innermost, true)? {
            return Ok(Err(why));
        }
        let code = frame.getattr("f_code")?;
        let stack = match counted(frame, innermost)? {
            Ok(stack) => stack,
            Err(why) => return Ok(Err(why)),
        };
        let standing = match handled::standing(frame, &stack)? {
            Ok(standing) => standing,
            Err(why) => return Ok(Err(unreachable_as(why))),
        };
        // the walk is outward, so the outermost handler is the last word
        handling = standing.before.or(handling);
        discarded.push(Discarded {
            at: frames::describe_where(frame)?,
            inside_a_block: bytecode::inside_a_block(&code, at(frame)?)?,
            discarding: handled::named(python, &standing.in_flight),
        });
        let (body, returns) = body_and_return(&code)?;
        let destination = if innermost {
            // the interpreter goes on from where this one is, so it is at the
            // return already, with the value for it to take
            Destination {
                at: returns.offset,
                returned_into_at: None,
                handed_none: returns.takes,
                emptied: Vec::new(),
                cells: Vec::new(),
            }
        } else {
            // handed one by the frame above. it stands at the start of its body
            // rather than at the return, because an exception that came out of
            // the frame above would be looked up where it **stands**, and
            // nothing covers that
            Destination {
                at: body.resume,
                returned_into_at: Some(returns.offset),
                handed_none: false,
                emptied: Vec::new(),
                cells: Vec::new(),
            }
        };
        moves.push(Move::to(frame, stack.len(), &destination)?);
    }

    let code = target.getattr("f_code")?;
    let stack = match counted(target, executing)? {
        Ok(stack) => stack,
        Err(why) => return Ok(Err(why)),
    };
    let standing = match handled::standing(target, &stack)? {
        Ok(standing) => standing,
        Err(why) => return Ok(Err(unreachable_as(why))),
    };
    handling = standing.before.or(handling);
    let (body, top) = body_and_top(&code)?;
    let slots = Slots::of(&code)?;
    let destination = if executing {
        Destination {
            at: top,
            returned_into_at: None,
            handed_none: false,
            emptied: slots.emptied,
            cells: slots.cells,
        }
    } else {
        // returned into at the instruction its first line begins with, which is
        // where the interpreter announces the line — see [`crate::unwinds`]
        Destination {
            at: body.resume,
            returned_into_at: Some(body.first),
            handed_none: false,
            emptied: slots.emptied,
            cells: slots.cells,
        }
    };
    let reset = Reset {
        // said again once it is there: this is where it is now
        frame: frames::describe_where(target)?,
        kept: slots.kept_names,
        inside_a_block: bytecode::inside_a_block(&code, at(target)?)?,
        emptied: slots.emptied_names,
        names_still_bound: !frames::optimized(&code)?,
        // a function stands at its `def` and its first line is announced when it
        // gets there, which [`have_its_line_announced`] sees to when that is the
        // same line. a module stands at the line itself, which is not announced
        // again
        unannounced: if top == body.first {
            crate::breakpoints::bound_at(code.as_ptr() as usize, first_line(&code, top)?)
        } else {
            Vec::new()
        },
        discarding: handled::named(python, &standing.in_flight),
    };
    moves.push(Move::to(target, stack.len(), &destination)?);
    Ok(Ok(Plan {
        moves,
        handled: handling,
        reset,
        discarded,
    }))
}

/// which of a frame's slots a call that had just started would have bound
struct Slots {
    kept_names: Vec<String>,
    emptied: Vec<usize>,
    emptied_names: Vec<String>,
    cells: Vec<interpframe::Cell>,
}

impl Slots {
    fn of(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        // the slots are the names of `co_varnames`, then the cells that are not
        // among those, then the free variables. a parameter is kept because
        // nothing else holds what the call bound it to, and a free variable is
        // kept because a fresh frame would be handed the very same cell by
        // `COPY_FREE_VARS` rather than make a new one. everything between them is
        // a local a fresh frame has not reached yet
        let parameters = bytecode::parameter_slots(code)?;
        let mut names: Vec<String> = code.getattr("co_varnames")?.extract()?;
        let captured: Vec<String> = code.getattr("co_cellvars")?.extract()?;
        let mut cells = Vec::with_capacity(captured.len());
        for name in captured {
            let slot = names
                .iter()
                .position(|had| *had == name)
                .unwrap_or_else(|| {
                    names.push(name);
                    names.len() - 1
                });
            cells.push(interpframe::Cell {
                slot,
                parameter: slot < parameters,
            });
        }
        let mut emptied_names = names.split_off(parameters);
        let mut emptied: Vec<usize> = (parameters..parameters + emptied_names.len()).collect();
        emptied.retain(|slot| cells.iter().all(|cell| cell.slot != *slot));
        // a comprehension's variable has a slot of its own beside the free variable of
        // the same name, which is the one the name is read from and is left bound
        let free: Vec<String> = code.getattr("co_freevars")?.extract()?;
        emptied_names.retain(|name| !free.contains(name));
        Ok(Self {
            emptied,
            kept_names: names,
            emptied_names,
            cells,
        })
    }
}

/// whether this frame could be run again where it stands, deciding nothing else
///
/// everything about the frame but how deep its stack is, which is [`counted`]'s
/// and is a question about where the frame **is** rather than about the frame.
/// `executing` is whether the thread is in it: one that is not is reached by
/// returning into it, which asks one thing more
pub(crate) fn resettable(
    frame: &Bound<'_, PyAny>,
    executing: bool,
) -> PyResult<Result<(), Unresettable>> {
    let code = frame.getattr("f_code")?;

    // in order of how fundamental each is, so that a frame with two reasons is
    // told the one that would still be true if the other were fixed
    if let Some(kind) = frames::suspendable(&code)? {
        return Ok(Err(Unresettable::Suspendable { kind }));
    }
    if let Some(name) = bytecode::rebinds_a_parameter(&code)? {
        return Ok(Err(Unresettable::RebindsAParameter { name }));
    }
    if let Some(name) = bytecode::loses_a_free_variable(&code)? {
        return Ok(Err(Unresettable::LosesAFreeVariable { name }));
    }
    if let Some(name) = lost_a_parameter(frame, &code)? {
        return Ok(Err(Unresettable::LostAParameter { name }));
    }
    if let Err(why) = interpframe::reachable(frame)? {
        return Ok(Err(unreachable_as(why)));
    }
    let Some(body) = bytecode::body(&code)? else {
        return Ok(Err(Unresettable::NoTopToReturnTo));
    };
    if bytecode::top(&code, &body)?.is_none() {
        return Ok(Err(Unresettable::NoTopToReturnTo));
    }
    if !executing && crate::unwinds::in_flight_here() {
        return Ok(Err(Unresettable::AlreadyUnwinding));
    }
    if !executing && !crate::unwinds::a_tool_id_is_free(frame.py())? {
        return Ok(Err(Unresettable::NoToolIdLeft));
    }
    Ok(Ok(()))
}

/// a parameter whose cell something has emptied, if there is one
///
/// a parameter a closure captures is kept in a cell, and that is the only place what
/// the call passed still exists. what the code itself does to it is read off the code,
/// see [`bytecode::rebinds_a_parameter`]. a cell can be emptied from anywhere that has
/// it — `del function.__closure__[0].cell_contents` — and no call begins that way. one
/// that something else was put in cannot be told from one that was left alone
fn lost_a_parameter(frame: &Bound<'_, PyAny>, code: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    let captured: Vec<String> = code.getattr("co_cellvars")?.extract()?;
    let mut names: Vec<String> = code.getattr("co_varnames")?.extract()?;
    names.truncate(bytecode::parameter_slots(code)?);
    names.retain(|name| captured.contains(name));
    if names.is_empty() {
        return Ok(None);
    }
    let bound = frame.getattr("f_locals")?;
    for name in names {
        if !bound.contains(&name)? {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// whether one frame above a target can be got out of its way
///
/// a stack is answered for **every** frame in one pass: whether the frames above
/// the one at depth `n` can all leave is whether the ones above `n - 1` could and
/// the one at `n - 1` can, so each frame is asked once rather than once per frame
/// below it. [`plan`] asks the same question of the same frames in the same
/// order, which is the point of there being one function that asks it
///
/// `at_a_line` is whether the thread is held in one. anywhere else no restart is
/// made at all, and how deep the innermost frame's stack is part way through an
/// instruction is not a question with an answer
pub(crate) fn leaves(
    frame: &Bound<'_, PyAny>,
    innermost: bool,
    at_a_line: bool,
) -> PyResult<Result<(), Unresettable>> {
    let code = frame.getattr("f_code")?;
    let function: String = code.getattr("co_qualname")?.extract()?;
    if let Some(kind) = frames::suspendable(&code)? {
        return Ok(Err(Unresettable::AFrameAboveIsSuspendable {
            function,
            kind,
        }));
    }
    if let Err(why) = interpframe::reachable(frame)? {
        return Ok(Err(unreachable_as(why)));
    }
    if let Err(why) = returns_to_its_caller(frame, &function)? {
        return Ok(Err(why));
    }
    let returns = bytecode::body(&code)?.and_then(|body| Some((body, body.returns?)));
    let Some((body, returns)) = returns else {
        return Ok(Err(Unresettable::AFrameAboveNeverReturns { function }));
    };
    if !innermost {
        if u16::try_from((returns.offset - body.resume) / 2).is_err() {
            return Ok(Err(Unresettable::AFrameAboveReturnsTooFarOn { function }));
        }
        // the frame above it hands it a value and `RETURN_CONST` leaves it where
        // it is. a release build frees it with the frame. a debug build asserts
        // that a frame returns with an empty stack, and ends the program
        if !returns.takes && a_debug_build(frame.py())? {
            return Ok(Err(Unresettable::AFrameAboveCannotTakeAValue { function }));
        }
    }
    if innermost && !at_a_line {
        return Ok(Ok(()));
    }
    Ok(counted(frame, innermost)?.map(|_| ()))
}

/// whether this interpreter was built with its own assertions on
///
/// asked by the function a debug build has and a release build does not, which is
/// how cpython's own tests ask it. `sys.abiflags` says it too, and 3.13 has none
/// on windows
fn a_debug_build(python: Python<'_>) -> PyResult<bool> {
    python.import("sys")?.hasattr("gettotalrefcount")
}

/// whether a forced return of this frame goes to the frame below it, rather than
/// into native code that called it
///
/// native code handed one carries on with it, and what it does next is the
/// program's to say: `sorted` calls its key again, and raises on a `None`. every
/// other question here is about the two python frames, and `f_back` names the
/// same one either way
fn returns_to_its_caller(
    frame: &Bound<'_, PyAny>,
    function: &str,
) -> PyResult<Result<(), Unresettable>> {
    let caller = frame.getattr("f_back")?;
    if caller.is_none() {
        // the outermost frame, which has nothing below it to be unwound to. a
        // stack asks this of every frame it passes, the last one included
        return Ok(Ok(()));
    }
    Ok(match interpframe::called_directly(frame, &caller)? {
        Ok(true) => Ok(()),
        Ok(false) => Err(Unresettable::AFrameAboveWasCalledThroughNative {
            function: function.to_string(),
        }),
        // the layout itself was read for the target already, so what is not
        // known is the link
        Err(interpframe::Unreachable::Uncalibrated) => {
            Err(Unresettable::AFrameAboveHasAnUnknownLink {
                function: function.to_string(),
            })
        }
        Err(why @ interpframe::Unreachable::NotItsOwnCode) => Err(unreachable_as(why)),
    })
}

/// what is live on a frame's stack, counted two ways that have to agree
///
/// by the interpreter's own stack pointer, and by walking the code to where the
/// frame is and taking off what the call it is suspended in has consumed. neither
/// is enough alone. the walk is bpd's mirror of cpython's, and the pointer says
/// how many slots there are and not what is in them — and a slot freed that the
/// interpreter still counts, or left that it does not, is the program crashing a
/// long way from here
pub(crate) fn counted(
    frame: &Bound<'_, PyAny>,
    executing: bool,
) -> PyResult<Result<Vec<Kind>, Unresettable>> {
    let code = frame.getattr("f_code")?;
    let function = || code.getattr("co_qualname")?.extract::<String>();
    let offset = at(frame)?;
    let mut stack = match stacks::asked(&code, offset)? {
        Ok(stack) => stack,
        Err(stacks::Disagrees { offset, why }) => {
            return Ok(Err(Unresettable::CodeDoesNotAddUp {
                function: function()?,
                offset,
                why: why.into(),
            }));
        }
    };
    let taken = if executing {
        Some(0)
    } else {
        bytecode::taken_by_the_call(&code, offset)?
    };
    let expected = taken.and_then(|taken| stack.len().checked_sub(taken));
    let depth = interpframe::depth(frame)?;
    match (expected, depth) {
        (Some(expected), Some(depth)) if expected == depth => {
            stack.truncate(depth);
            Ok(Ok(stack))
        }
        _ => {
            let said = |depth: Option<usize>| {
                depth.map(|depth| u32::try_from(depth).expect("a stack is not four billion deep"))
            };
            Ok(Err(Unresettable::StackMiscounted {
                function: function()?,
                offset,
                expected: said(expected),
                found: said(depth),
            }))
        }
    }
}

/// the line the instruction at `offset` carries, which is known to carry one
fn first_line(code: &Bound<'_, PyAny>, offset: u32) -> PyResult<u32> {
    Ok(bytecode::line_at(code, offset)?
        .unwrap_or_else(|| unreachable!("the top of a body carries a line, and {offset} does not")))
}

/// the offset a frame is at
fn at(frame: &Bound<'_, PyAny>) -> PyResult<u32> {
    frame.getattr("f_lasti")?.extract()
}

/// the body and the return of a frame [`leaves`] has answered for
fn body_and_return(code: &Bound<'_, PyAny>) -> PyResult<(bytecode::Body, bytecode::Return)> {
    let found = bytecode::body(code)?.and_then(|body| Some((body, body.returns?)));
    Ok(found.unwrap_or_else(|| unreachable!("`leaves` refuses a frame with nothing to return by")))
}

/// the body and the top of a frame [`resettable`] has answered for
fn body_and_top(code: &Bound<'_, PyAny>) -> PyResult<(bytecode::Body, u32)> {
    let Some(body) = bytecode::body(code)? else {
        unreachable!("`resettable` refuses a frame whose code has no start")
    };
    let Some(top) = bytecode::top(code, &body)? else {
        unreachable!("`resettable` refuses a frame whose code has no first line")
    };
    Ok((body, top))
}

/// what puts the target of an unwind at the top of its body once it has been
/// returned into, and takes the value it was handed off its stack
///
/// worked out before the thread is let go, because it is made inside a callback
/// and must not be able to fail there
pub(crate) struct Landing {
    settling: Move,
    /// where the frame is when it is made
    from: interpframe::Place,
}

impl Landing {
    /// work it out for a target that has not been moved yet
    pub(crate) fn of(target: &Bound<'_, PyAny>) -> PyResult<Self> {
        let (body, top) = body_and_top(&target.getattr("f_code")?)?;
        // one deep: the value the frame above it returned
        Ok(Self {
            settling: Move::to(target, 1, &Self::settled(target, top)?)?,
            from: Move::to(target, 1, &Self::settled(target, body.first)?)?.place(1),
        })
    }

    /// what the target is as it lands, at `at`
    ///
    /// its locals were emptied as it was sent on its way, and are emptied again. a
    /// frame can be written to by anything that gets hold of it, and something can on
    /// the way: a tool of the program's, or a client at the stop of a child it forked
    fn settled(target: &Bound<'_, PyAny>, at: u32) -> PyResult<Destination> {
        let slots = Slots::of(&target.getattr("f_code")?)?;
        Ok(Destination {
            at,
            returned_into_at: None,
            handed_none: false,
            emptied: slots.emptied,
            // a parameter has the cell it was given, and what is in it
            cells: slots
                .cells
                .into_iter()
                .filter(|cell| !cell.parameter)
                .collect(),
        })
    }

    /// for a target that was returned into and then moved, as its first line was
    /// announced to a tool before bpd's
    ///
    /// told from one an exception brought here by the stack: a move leaves what a
    /// frame was handed where it is, one more than its code has there, and an
    /// exception takes everything off. `None` for the second
    pub(crate) fn elsewhere(target: &Bound<'_, PyAny>) -> PyResult<Option<Self>> {
        let now = at(target)?;
        let expected = match stacks::asked(&target.getattr("f_code")?, now)? {
            Ok(stack) => stack.len(),
            Err(stacks::Disagrees { .. }) => return Ok(None),
        };
        // cpython moves a frame only to where there is no more on the stack than
        // there was, and a first line begins with nothing
        if expected != 0 || interpframe::depth(target)? != Some(1) {
            return Ok(None);
        }
        let settling = Move::to(
            target,
            1,
            &Destination {
                at: now,
                returned_into_at: None,
                handed_none: false,
                // the move bound every local that was not to `None`, because the code
                // there reads them without looking. taking one off again is a crash
                emptied: Vec::new(),
                cells: Vec::new(),
            },
        )?;
        Ok(Some(Self {
            from: settling.place(1),
            settling,
        }))
    }

    /// whether the frame is where this is made: returned into, with one value on
    /// its stack, and not gone on from there
    pub(crate) fn is_here(&self) -> bool {
        self.settling.now() == self.from
    }

    /// make it, and keep the value in `held`
    ///
    /// it is `None`, unless a tool of the program's replaced it
    pub(crate) fn make(self, python: Python<'_>, held: &mut Vec<Py<PyAny>>) {
        PUT_BACK.set(true);
        assert!(
            self.is_here(),
            "a frame that was sent to the top of its body and returned into is at \
             its first line, with the value it was returned and nothing else"
        );
        self.settling.make(python, held);
    }
}

/// the two places a frame of an unwind is at, for an exception to be raised in
#[derive(Clone, Copy)]
pub(crate) struct Sent {
    /// where it waits for the frame above it
    waiting: i64,
    /// where it goes on from
    goes_on: i64,
    /// whether it goes on into the program's own code, for the target
    into_the_program: bool,
}

impl Sent {
    /// for a frame above the target, which goes on to a return
    pub(crate) fn back(frame: &Bound<'_, PyAny>) -> PyResult<Self> {
        let (body, returns) = body_and_return(&frame.getattr("f_code")?)?;
        Ok(Self {
            waiting: body.resume.into(),
            goes_on: returns.offset.into(),
            into_the_program: false,
        })
    }

    /// for the target, which goes on to its first line
    pub(crate) fn to_its_top(target: &Bound<'_, PyAny>) -> PyResult<Self> {
        let (body, _) = body_and_top(&target.getattr("f_code")?)?;
        Ok(Self {
            waiting: body.resume.into(),
            goes_on: body.first.into(),
            into_the_program: true,
        })
    }

    /// whether a frame that is at `at` is where it was sent
    pub(crate) const fn holds(self, at: i64) -> bool {
        at == self.waiting || at == self.goes_on
    }

    /// whether `at` is the instruction it goes on from
    pub(crate) const fn goes_on_at(self, at: i64) -> bool {
        at == self.goes_on
    }

    /// whether an exception that was in the frame at `at` was raised on the way
    ///
    /// `from_a_call` is whether something the instruction ran raised it. the first
    /// instruction of the program's own can raise one by itself — a name that is not
    /// there — which it may have done and dealt with before any of this. one that
    /// comes out of a tool's callback has the callback under it. a tool that is not
    /// python has not, and is then not named rather than guessed at
    pub(crate) const fn was_in_it(self, at: i64, from_a_call: bool) -> bool {
        at == self.waiting || (at == self.goes_on && (from_a_call || !self.into_the_program))
    }
}

/// a layout that could not be reached, in the words the client is told
fn unreachable_as(why: interpframe::Unreachable) -> Unresettable {
    match why {
        interpframe::Unreachable::Uncalibrated => Unresettable::LayoutUnknown,
        interpframe::Unreachable::NotItsOwnCode => Unresettable::LayoutNotThisFrame,
    }
}
