//! what each slot of a frame's stack holds, the way cpython's own move reads it
//!
//! `frame.f_lineno = line` decides what it may do off `mark_stacks` in
//! `Objects/frameobject.c`: a walk of the code object giving every instruction
//! the kinds of the values on the stack there — an iterator, an exception, an
//! object, a `NULL`, a pushed offset. the move pops the stack down to where it
//! is going, and a popped **exception** slot is not closed like the rest: it is
//! written into `tstate->exc_info` as the exception being handled, because a
//! handler's `PUSH_EXC_INFO` saved the one it replaced there
//!
//! that is exactly right after `PUSH_EXC_INFO` has run, and wrong before. a
//! handler is entered with the raised exception on top of the stack, in the
//! slot `mark_stacks` already calls an exception — and a `with`'s handler
//! carries the `with` line, so cpython delivers a line event there, **before**
//! `PUSH_EXC_INFO`. a move made at that event pops the raised exception as
//! though it were a saved one, and the program is left handling an exception
//! nothing caught — measured on 3.13, 3.14, 3.14t and 3.15
//!
//! so this is `mark_stacks` again, with its one exception kind split into the
//! three things a slot of that kind can hold. it is a mirror rather than a
//! model: every case is cpython's own, the default is cpython's own fall back
//! to the opcode's net stack effect, and the one change is the split.
//! `scripts/stack_kinds.py` is the same walk in python, case for case, and
//! swept over every code object of the 3.13, 3.14, 3.14t and 3.15 standard
//! libraries it finds the split consistent wherever cpython's own asserts are:
//! the stacks agree at every join, `PUSH_EXC_INFO` always finds a raw
//! exception and `POP_EXCEPT` a saved one. here each of those is checked, and a
//! code object that breaks one is a [`Disagrees`] rather than an answer. a move
//! panics on it, because a move decided off a wrong walk is the defect this
//! exists to remove. a restart **refuses** on it, because every stack bpd
//! describes asks whether its frames can be restarted, and a program running
//! bytecode it rewrote itself must not die of being looked at
//!
//! `mark_stacks` is the same on 3.13, 3.14 and 3.15 but for two things this
//! covers without a branch: 3.15's `GET_ITER` leaves two iterator slots, which
//! the net stack effect says, and 3.13's `RETURN_CONST` ends a block as
//! `RETURN_VALUE` does

use std::collections::HashMap;

use pyo3::prelude::*;

use super::{Handler, Instruction, exception_table, read};

/// what one slot of a frame's stack holds, as far as a move out of it cares
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// a value of the program's
    Object,
    /// the `NULL` a call is set up with
    Null,
    /// the offset a handler is entered with, to re-raise from
    Lasti,
    /// what `for` and `async for` iterate
    Iterator,
    /// the exception a handler is entered with, before `PUSH_EXC_INFO`
    ///
    /// **in flight**: nothing has caught it, and `sys.exception()` does not
    /// say it yet
    Raw,
    /// the slot `PUSH_EXC_INFO` turns the raw one into, holding the exception
    /// that was being handled before the handler began
    ///
    /// what cpython's move puts back into `tstate->exc_info` when it pops it,
    /// which is what `POP_EXCEPT` does on the way out of a handler too
    Saved,
    /// the exception `PUSH_EXC_INFO` pushes, which is the one `sys.exception()`
    /// says while the handler runs
    ///
    /// **in flight** for as long as it is on the stack: a `finally` re-raises
    /// it at its end and an `except` has not matched it yet. an `except` that
    /// matched has popped it — the exception is caught, and is only in
    /// `exc_info` from then on
    Handling,
    /// the list an `except*` keeps what its clauses raise in
    ///
    /// **in flight**, every exception in it: they are raised together when the last
    /// clause has run
    Collected,
}

impl Kind {
    /// whether cpython's move reads a slot of this kind as a saved exception
    ///
    /// all three are `Except` to `mark_stacks`, which is the whole of the
    /// defect this module exists for
    pub(crate) const fn is_an_exception(self) -> bool {
        matches!(self, Self::Raw | Self::Saved | Self::Handling)
    }
}

/// the slots of a stack that hold what nothing has caught, topmost first
///
/// of the [`Kind::Handling`] ones, the topmost of each handler. an `except*` keeps
/// the group it was entered with under what is left of it, and only what is left
/// has not been caught. everywhere else a handler has the one, or a copy of it
pub(crate) fn uncaught(stack: &[Kind]) -> Vec<usize> {
    let mut slots = Vec::new();
    let mut found_this_handlers = false;
    for (index, kind) in stack.iter().enumerate().rev() {
        match kind {
            Kind::Raw | Kind::Collected => slots.push(index),
            Kind::Handling => {
                if !found_this_handlers {
                    slots.push(index);
                }
                found_this_handlers = true;
            }
            Kind::Saved => found_this_handlers = false,
            Kind::Object | Kind::Null | Kind::Lasti | Kind::Iterator => {}
        }
    }
    slots
}

/// the walk of one code object, or why there is none
pub(super) type Walked = Result<HashMap<u32, Vec<Kind>>, Disagrees>;

/// a code object the walk could not make one answer of
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disagrees {
    /// the instruction it did not hold together at
    pub(crate) offset: u32,
    /// what was wrong there
    pub(crate) why: String,
}

/// why a walk stopped: the interpreter raised, or the code did not add up
enum Stopped {
    Raised(PyErr),
    Disagrees(Disagrees),
}

impl From<PyErr> for Stopped {
    fn from(error: PyErr) -> Self {
        Self::Raised(error)
    }
}

/// the refusal at one instruction
fn disagrees(one: &Instruction, why: impl std::fmt::Display) -> Stopped {
    Stopped::Disagrees(Disagrees {
        offset: one.offset,
        why: format!("`{}` {why}", one.opname),
    })
}

/// the kinds of the values on the stack when `offset` is about to run
///
/// `None` for an offset cpython's walk never reaches, which is one it refuses
/// to move to or from
///
/// # panics
///
/// when the walk does not agree with itself, which no compiler's output does.
/// [`asked`] is the same question for a caller that can refuse instead
pub(crate) fn at(code: &Bound<'_, PyAny>, offset: u32) -> PyResult<Option<Vec<Kind>>> {
    walked(code, |stacks| match stacks {
        Ok(stacks) => stacks.get(&offset).cloned(),
        Err(Disagrees { offset, why }) => {
            panic!("cpython's walk holds together, and this one does not at {offset}: {why}")
        }
    })
}

/// [`at`], for a caller that refuses when there is no answer
///
/// an offset the walk never reaches is one more way of there being none: the
/// caller is asking about a frame that is there
pub(crate) fn asked(
    code: &Bound<'_, PyAny>,
    offset: u32,
) -> PyResult<Result<Vec<Kind>, Disagrees>> {
    walked(code, |stacks| match stacks {
        Ok(stacks) => stacks.get(&offset).cloned().ok_or_else(|| Disagrees {
            offset,
            why: "no path through the code reaches it".to_string(),
        }),
        Err(disagrees) => Err(disagrees.clone()),
    })
}

/// how many slots of a stack cpython's move tells apart: three bits each, in 64
pub(crate) const TOLD_APART: usize = 21;

/// a stack as cpython's move compares one: three bits a slot, the deepest highest
///
/// the numbers are cpython's own `Kind`
fn number(stack: &[Kind]) -> u64 {
    assert!(
        stack.len() <= TOLD_APART,
        "a line's beginning is worked out only in code whose stack cpython's move can hold"
    );
    stack.iter().fold(0, |number, kind| {
        (number << 3)
            | match kind {
                Kind::Iterator => 1,
                Kind::Raw | Kind::Saved | Kind::Handling => 2,
                Kind::Object | Kind::Collected => 3,
                Kind::Null => 4,
                Kind::Lasti => 5,
            }
    })
}

/// `compatible_stack` in `Objects/frameobject.c`
fn compatible(mut from: u64, mut to: u64) -> bool {
    while from > to {
        from >>= 3;
    }
    while from != 0 {
        let fits = match to & 7 {
            0 => false,
            3 => from & 7 != 4,
            4 => true,
            kind => from & 7 == kind,
        };
        if !fits {
            return false;
        }
        from >>= 3;
        to >>= 3;
    }
    to == 0
}

/// which of a line's beginnings cpython's move takes a frame held at `lasti` to
///
/// the compatible one with the greatest stack, and the first of those that tie. `None`
/// when it takes it to none of them, and says why itself
///
/// # panics
///
/// for code that needs a stack of more than [`TOLD_APART`], where cpython's own walk loses
/// count
pub(crate) fn lands_at(
    code: &Bound<'_, PyAny>,
    lasti: u32,
    beginnings: &[u32],
) -> PyResult<Option<u32>> {
    let Some(from) = at(code, lasti)? else {
        return Ok(None);
    };
    let from = number(&from);
    let mut best: Option<(u64, u32)> = None;
    for begins in beginnings {
        let Some(to) = at(code, *begins)? else {
            continue;
        };
        let to = number(&to);
        if compatible(from, to) && best.is_none_or(|(had, _)| to > had) {
            best = Some((to, *begins));
        }
    }
    Ok(best.map(|(_, begins)| begins))
}

/// read something off the walk of a code object, made once for as long as it
/// lives
fn walked<T>(code: &Bound<'_, PyAny>, reading: impl FnOnce(&Walked) -> T) -> PyResult<T> {
    let kept = read(code)?;
    let stacks = match kept.stacks.get() {
        Some(stacks) => stacks,
        // worked out before the cell is asked, because working it out can
        // raise. another thread may fill it meanwhile, with the same answer
        None => {
            let worked_out = match marked(code.py(), &kept.instructions, &exception_table(code)?) {
                Ok(stacks) => Ok(stacks),
                Err(Stopped::Disagrees(disagrees)) => Err(disagrees),
                Err(Stopped::Raised(error)) => return Err(error),
            };
            kept.stacks.get_or_init(|| worked_out)
        }
    };
    Ok(reading(stacks))
}

/// `mark_stacks`, with the exception kind split — see the module note
///
/// [`Disagrees`] where cpython has an `assert`, with the same condition: a stack
/// that disagrees with itself at a join, or a handler instruction that does not
/// find what its handler pushed
fn marked(
    python: Python<'_>,
    read: &[Instruction],
    table: &[Handler],
) -> Result<HashMap<u32, Vec<Kind>>, Stopped> {
    let dis = crate::stdlib::dis(python)?;
    let index_of: HashMap<u32, usize> = read
        .iter()
        .enumerate()
        .map(|(index, one)| (one.offset, index))
        .collect();
    let mut stacks: HashMap<u32, Vec<Kind>> = HashMap::new();
    let Some(first) = read.first() else {
        return Ok(stacks);
    };
    stacks.insert(first.offset, Vec::new());

    let mut todo = true;
    while todo {
        todo = false;
        for (index, one) in read.iter().enumerate() {
            let Some(stack) = stacks.get(&one.offset).cloned() else {
                continue;
            };
            for (to, flowed) in step(&dis, one, stack, read.get(index + 1))? {
                match stacks.get(&to) {
                    Some(had) if *had == flowed => {}
                    Some(had) => {
                        return Err(disagrees(
                            one,
                            format_args!(
                                "reaches {to} with {flowed:?} on the stack, and \
                                 another path reaches it with {had:?}"
                            ),
                        ));
                    }
                    None => {
                        // a backward edge reaches an instruction this pass has
                        // already gone past, which is the one thing that needs
                        // another pass — cpython's own rule
                        todo |= to < one.offset;
                        stacks.insert(to, flowed);
                    }
                }
            }
        }

        for handler in table {
            if stacks.contains_key(&handler.target) {
                continue;
            }
            if let Some(entered) = entered(handler, read, &index_of, &stacks)? {
                stacks.insert(handler.target, entered);
                todo = true;
            }
        }
    }
    Ok(stacks)
}

/// where one instruction sends the stack it runs with, and what it is there
fn step(
    dis: &Bound<'_, PyAny>,
    one: &Instruction,
    mut stack: Vec<Kind>,
    next: Option<&Instruction>,
) -> Result<Vec<(u32, Vec<Kind>)>, Stopped> {
    let target = || {
        one.jump_target
            .unwrap_or_else(|| unreachable!("`dis` gives every jump `{}` a target", one.opname))
    };
    let after = || {
        next.map(|next| next.offset)
            .ok_or_else(|| disagrees(one, "falls through, and no instruction follows it"))
    };
    Ok(match one.opname.as_str() {
        "POP_JUMP_IF_FALSE" | "POP_JUMP_IF_TRUE" | "POP_JUMP_IF_NONE" | "POP_JUMP_IF_NOT_NONE" => {
            pop(&mut stack, one)?;
            vec![(target(), stack.clone()), (after()?, stack)]
        }
        "SEND" => vec![(target(), stack.clone()), (after()?, stack)],
        "JUMP_FORWARD" | "JUMP_BACKWARD" | "JUMP_BACKWARD_NO_INTERRUPT" => {
            vec![(target(), stack)]
        }
        "FOR_ITER" => {
            stack.push(Kind::Object);
            vec![(target(), stack.clone()), (after()?, stack)]
        }
        "RERAISE" => {
            if !stack.last().is_some_and(|top| top.is_an_exception()) {
                return Err(disagrees(
                    one,
                    format_args!("raises an exception off the top of {stack:?}"),
                ));
            }
            Vec::new()
        }
        "RETURN_VALUE" | "RETURN_CONST" | "RAISE_VARARGS" => Vec::new(),
        // how an `except*` begins, and nothing a program writes does: an empty list
        // over the exception, and then a copy of the exception over that
        "BUILD_LIST"
            if one.arg == Some(0)
                && stack.last() == Some(&Kind::Handling)
                && next.is_some_and(|next| next.opname == "COPY" && next.arg == Some(2)) =>
        {
            stack.push(Kind::Collected);
            vec![(after()?, stack)]
        }
        _ => vec![(after()?, falls(dis, one, stack)?)],
    })
}

/// the stack an instruction that only falls through leaves
fn falls(
    dis: &Bound<'_, PyAny>,
    one: &Instruction,
    mut stack: Vec<Kind>,
) -> Result<Vec<Kind>, Stopped> {
    match one.opname.as_str() {
        "GET_ITER" | "GET_AITER" => {
            // one iterator on 3.13 and 3.14 and two on 3.15, for `GET_ITER`:
            // cpython's walk pops one and pushes what the opcode leaves, and the
            // opcode's own stack effect is what says how many that is
            let effect = effect_of(dis, one)?;
            pop(&mut stack, one)?;
            for _ in 0..=effect {
                stack.push(Kind::Iterator);
            }
        }
        "END_ASYNC_FOR" => {
            pop(&mut stack, one)?;
            pop(&mut stack, one)?;
        }
        "PUSH_EXC_INFO" => {
            let Some(top) = stack.last_mut().filter(|top| **top == Kind::Raw) else {
                return Err(disagrees(
                    one,
                    "begins a handler, and the raised exception is not on top",
                ));
            };
            *top = Kind::Saved;
            stack.push(Kind::Handling);
        }
        "POP_EXCEPT" => {
            if stack.last() != Some(&Kind::Saved) {
                return Err(disagrees(
                    one,
                    format_args!("restores what a handler saved, off the top of {stack:?}"),
                ));
            }
            pop(&mut stack, one)?;
        }
        "PUSH_NULL" => stack.push(Kind::Null),
        "LOAD_GLOBAL" => {
            stack.push(Kind::Object);
            if one.arg.unwrap_or(0) & 1 == 1 {
                stack.push(Kind::Null);
            }
        }
        "LOAD_ATTR" => {
            if one.arg.unwrap_or(0) & 1 == 1 {
                pop(&mut stack, one)?;
                stack.push(Kind::Object);
                stack.push(Kind::Null);
            }
        }
        "SWAP" => {
            let depth = deep(&stack, one)?;
            let top = stack.len() - 1;
            stack.swap(top, top + 1 - depth);
        }
        "COPY" => {
            let depth = deep(&stack, one)?;
            stack.push(stack[stack.len() - depth]);
        }
        _ => {
            let effect = effect_of(dis, one)?;
            if effect < 0 {
                for _ in effect..0 {
                    pop(&mut stack, one)?;
                }
            } else {
                for _ in 0..effect {
                    stack.push(Kind::Object);
                }
            }
        }
    }
    Ok(stack)
}

/// the stack a handler is entered with, once the range it covers has one
///
/// a range that opens on its own handler's `PUSH_EXC_INFO` reaches the next
/// handler only from the instructions after it, because `PUSH_EXC_INFO` cannot
/// raise — and after it the slot it turned from raw into saved holds the saved
/// exception. cpython reads the range's first instruction, where its one kind
/// is the same either side of the push
fn entered(
    handler: &Handler,
    read: &[Instruction],
    index_of: &HashMap<u32, usize>,
    stacks: &HashMap<u32, Vec<Kind>>,
) -> Result<Option<Vec<Kind>>, Stopped> {
    let wrong = |why: String| {
        Stopped::Disagrees(Disagrees {
            offset: handler.target,
            why,
        })
    };
    let Some(opens) = index_of.get(&handler.start).copied() else {
        return Err(wrong(format!(
            "it handles a range that opens at {}, which is not an instruction",
            handler.start
        )));
    };
    let from = if read[opens].opname == "PUSH_EXC_INFO" {
        read.get(opens + 1).map(|next| next.offset)
    } else {
        Some(handler.start)
    };
    let Some(start) = from.and_then(|from| stacks.get(&from)) else {
        return Ok(None);
    };
    let depth = usize::try_from(handler.depth).expect("a stack depth fits in usize");
    if depth > start.len() {
        return Err(wrong(format!(
            "it keeps {depth} values of a range that has {start:?}"
        )));
    }
    let mut entered = start[..depth].to_vec();
    if handler.lasti {
        entered.push(Kind::Lasti);
    }
    entered.push(Kind::Raw);
    Ok(Some(entered))
}

/// take the top slot off, where cpython's walk does
fn pop(stack: &mut Vec<Kind>, one: &Instruction) -> Result<(), Stopped> {
    match stack.pop() {
        Some(_) => Ok(()),
        None => Err(disagrees(one, "takes a value off a stack that has none")),
    }
}

/// how far down a `SWAP` or a `COPY` reaches, checked against the stack
fn deep(stack: &[Kind], one: &Instruction) -> Result<usize, Stopped> {
    let depth = usize::try_from(one.arg.unwrap_or(0)).expect("an oparg fits in usize");
    if depth >= 1 && depth <= stack.len() {
        return Ok(depth);
    }
    Err(disagrees(
        one,
        format_args!("reaches {depth} down a stack of {}", stack.len()),
    ))
}

/// the opcode's net stack effect, the fall back cpython's walk uses
pub(super) fn effect_of(dis: &Bound<'_, PyAny>, one: &Instruction) -> PyResult<i32> {
    dis.call_method1("stack_effect", (one.opcode, one.arg))?
        .extract()
}
