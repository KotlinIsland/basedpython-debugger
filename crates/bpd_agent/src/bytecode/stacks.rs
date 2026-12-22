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
//! exception and `POP_EXCEPT` a saved one. here those are `assert!`s, so a code
//! object this walk read wrong stops the answer rather than steering it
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
}

impl Kind {
    /// whether cpython's move reads a slot of this kind as a saved exception
    ///
    /// all three are `Except` to `mark_stacks`, which is the whole of the
    /// defect this module exists for
    pub(crate) const fn is_an_exception(self) -> bool {
        matches!(self, Self::Raw | Self::Saved | Self::Handling)
    }

    /// whether the exception in a slot of this kind has not been caught
    pub(crate) const fn in_flight(self) -> bool {
        matches!(self, Self::Raw | Self::Handling)
    }
}

/// the kinds of the values on the stack when `offset` is about to run
///
/// `None` for an offset cpython's walk never reaches, which is one it refuses
/// to move to or from
pub(crate) fn at(code: &Bound<'_, PyAny>, offset: u32) -> PyResult<Option<Vec<Kind>>> {
    let kept = read(code)?;
    let stacks = match kept.stacks.get() {
        Some(stacks) => stacks,
        // worked out before the cell is asked, because working it out can
        // raise. another thread may fill it meanwhile, with the same answer
        None => {
            let worked_out = marked(code.py(), &kept.instructions, &exception_table(code)?)?;
            kept.stacks.get_or_init(|| worked_out)
        }
    };
    Ok(stacks.get(&offset).cloned())
}

/// `mark_stacks`, with the exception kind split — see the module note
///
/// a `panic!` where cpython has an `assert`, with the same condition: a stack
/// that disagrees with itself at a join, or a handler instruction that does
/// not find what its handler pushed, is this mirror being wrong about the
/// interpreter, and a move decided off a wrong mirror is the defect this exists
/// to remove
fn marked(
    python: Python<'_>,
    read: &[Instruction],
    table: &[Handler],
) -> PyResult<HashMap<u32, Vec<Kind>>> {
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
            let following = read.get(index + 1).map(|next| next.offset);
            for (to, flowed) in step(&dis, one, stack, following)? {
                match stacks.get(&to) {
                    Some(had) => assert_eq!(
                        *had, flowed,
                        "cpython's walk holds the stack the same at every join, \
                         and {to} is reached from {} with another",
                        one.offset
                    ),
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
            if let Some(entered) = entered(handler, read, &index_of, &stacks) {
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
    following: Option<u32>,
) -> PyResult<Vec<(u32, Vec<Kind>)>> {
    let target = || {
        one.jump_target
            .unwrap_or_else(|| unreachable!("`dis` gives every jump `{}` a target", one.opname))
    };
    Ok(match one.opname.as_str() {
        "POP_JUMP_IF_FALSE" | "POP_JUMP_IF_TRUE" | "POP_JUMP_IF_NONE" | "POP_JUMP_IF_NOT_NONE" => {
            pop(&mut stack, one);
            vec![(target(), stack.clone()), (after(following, one), stack)]
        }
        "SEND" => vec![(target(), stack.clone()), (after(following, one), stack)],
        "JUMP_FORWARD" | "JUMP_BACKWARD" | "JUMP_BACKWARD_NO_INTERRUPT" => {
            vec![(target(), stack)]
        }
        "FOR_ITER" => {
            stack.push(Kind::Object);
            vec![(target(), stack.clone()), (after(following, one), stack)]
        }
        "RERAISE" => {
            assert!(
                stack.last().is_some_and(|top| top.is_an_exception()),
                "`RERAISE` at {} raises an exception off the top of the stack, and \
                 found {stack:?}",
                one.offset
            );
            Vec::new()
        }
        "RETURN_VALUE" | "RETURN_CONST" | "RAISE_VARARGS" => Vec::new(),
        _ => vec![(after(following, one), falls(dis, one, stack)?)],
    })
}

/// the stack an instruction that only falls through leaves
fn falls(dis: &Bound<'_, PyAny>, one: &Instruction, mut stack: Vec<Kind>) -> PyResult<Vec<Kind>> {
    match one.opname.as_str() {
        "GET_ITER" | "GET_AITER" => {
            // one iterator on 3.13 and 3.14 and two on 3.15, for `GET_ITER`:
            // cpython's walk pops one and pushes what the opcode leaves, and the
            // opcode's own stack effect is what says how many that is
            let effect = effect_of(dis, one)?;
            pop(&mut stack, one);
            for _ in 0..=effect {
                stack.push(Kind::Iterator);
            }
        }
        "END_ASYNC_FOR" => {
            pop(&mut stack, one);
            pop(&mut stack, one);
        }
        "PUSH_EXC_INFO" => {
            let top = stack
                .last_mut()
                .unwrap_or_else(|| panic!("`PUSH_EXC_INFO` at {} has an empty stack", one.offset));
            assert_eq!(
                *top,
                Kind::Raw,
                "`PUSH_EXC_INFO` at {} begins a handler, so the raised exception is \
                 on top",
                one.offset
            );
            *top = Kind::Saved;
            stack.push(Kind::Handling);
        }
        "POP_EXCEPT" => {
            assert_eq!(
                stack.last(),
                Some(&Kind::Saved),
                "`POP_EXCEPT` at {} restores what `PUSH_EXC_INFO` saved",
                one.offset
            );
            pop(&mut stack, one);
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
                pop(&mut stack, one);
                stack.push(Kind::Object);
                stack.push(Kind::Null);
            }
        }
        "SWAP" => {
            let depth = deep(&stack, one);
            let top = stack.len() - 1;
            stack.swap(top, top + 1 - depth);
        }
        "COPY" => {
            let depth = deep(&stack, one);
            stack.push(stack[stack.len() - depth]);
        }
        _ => {
            let effect = effect_of(dis, one)?;
            if effect < 0 {
                for _ in effect..0 {
                    pop(&mut stack, one);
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
) -> Option<Vec<Kind>> {
    let opens = index_of.get(&handler.start).copied().unwrap_or_else(|| {
        panic!(
            "an exception table range opens on an instruction, and {} is not one",
            handler.start
        )
    });
    let from = if read[opens].opname == "PUSH_EXC_INFO" {
        read.get(opens + 1).map(|next| next.offset)
    } else {
        Some(handler.start)
    };
    let start = stacks.get(&from?)?;
    let depth = usize::try_from(handler.depth).expect("a stack depth fits in usize");
    assert!(
        depth <= start.len(),
        "a handler keeps no more of the stack than the range it covers has, and \
         the one at {} keeps {depth} of {start:?}",
        handler.target
    );
    let mut entered = start[..depth].to_vec();
    if handler.lasti {
        entered.push(Kind::Lasti);
    }
    entered.push(Kind::Raw);
    Some(entered)
}

/// the instruction control falls through to
fn after(following: Option<u32>, one: &Instruction) -> u32 {
    following.unwrap_or_else(|| {
        panic!(
            "`{}` at {} falls through, so an instruction follows it",
            one.opname, one.offset
        )
    })
}

/// take the top slot off, where cpython's walk does
fn pop(stack: &mut Vec<Kind>, one: &Instruction) {
    assert!(
        stack.pop().is_some(),
        "`{}` at {} takes a value off a stack that has none",
        one.opname,
        one.offset
    );
}

/// how far down a `SWAP` or a `COPY` reaches, checked against the stack
fn deep(stack: &[Kind], one: &Instruction) -> usize {
    let depth = usize::try_from(one.arg.unwrap_or(0)).expect("an oparg fits in usize");
    assert!(
        depth >= 1 && depth <= stack.len(),
        "`{}` at {} reaches {depth} down a stack of {}",
        one.opname,
        one.offset,
        stack.len()
    );
    depth
}

/// the opcode's net stack effect, the fall back cpython's walk uses
fn effect_of(dis: &Bound<'_, PyAny>, one: &Instruction) -> PyResult<i32> {
    dis.call_method1("stack_effect", (one.opcode, one.arg))?
        .extract()
}
