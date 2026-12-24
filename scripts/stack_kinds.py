"""measure the claim `crates/bpd_agent/src/bytecode/stacks.rs` rests on

cpython's `mark_stacks` gives every slot of a frame's stack a kind, and one of
those kinds is "an exception". its move out of a handler writes every popped
slot of that kind into `tstate->exc_info` as the exception being handled. the
agent splits the kind three ways — the exception a handler is **entered** with,
before `PUSH_EXC_INFO` (raw); the slot `PUSH_EXC_INFO` saves the previous one in
(saved); the one it pushes (handling) — because only the saved one is right to
restore, and a `with`'s handler delivers its line event while the slot on top is
still raw

the split is only sound if it is consistent wherever cpython's own walk is. this
is the same walk in python, case for case, swept over the interpreter's own
stdlib, checking what cpython asserts and what the split adds:

- the stacks agree at every join
- `PUSH_EXC_INFO` finds a raw exception on top
- `POP_EXCEPT` finds a saved one
- `RERAISE` finds an exception of some kind
- the list an `except*` keeps what its clauses raise in, which only an empty list
  over the exception with a copy of the exception over it is taken for, is what
  every `PREP_RERAISE_STAR` finds

    uv run --no-project --python 3.13 python scripts/stack_kinds.py
    uv run --no-project --python 3.14 python scripts/stack_kinds.py

it prints the code objects it walked, how many broke an invariant (the first few
by name), and the opcodes a line event can be delivered at with a raw exception
on top — which is the set of places the agent's put back is for
"""

from __future__ import annotations

import dis
import os
import sys
import sysconfig
import types
import warnings

OBJECT, NULL, LASTI, ITERATOR = "O", "N", "L", "I"
RAW, SAVED, HANDLING, COLLECTED = "R", "S", "H", "C"
EXCEPTIONS = {RAW, SAVED, HANDLING}

# `Include/internal/pycore_intrinsics.h`, the same on every version here
PREP_RERAISE_STAR = 1

TERMINATES = {"RETURN_VALUE", "RETURN_CONST", "RAISE_VARARGS", "RERAISE"}
CONDITIONAL = {
    "POP_JUMP_IF_FALSE",
    "POP_JUMP_IF_TRUE",
    "POP_JUMP_IF_NONE",
    "POP_JUMP_IF_NOT_NONE",
}
UNCONDITIONAL = {"JUMP_FORWARD", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT"}


class Broken(Exception):
    """an invariant the split has to keep did not hold"""


def mark(
    code: types.CodeType,
) -> tuple[list[dis.Instruction], dict[int, tuple[str, ...]]]:
    instructions = list(dis.get_instructions(code))
    index_of = {one.offset: index for index, one in enumerate(instructions)}
    stacks: dict[int, tuple[str, ...]] = {instructions[0].offset: ()}
    table = dis._parse_exception_table(code)

    def put(offset: int, stack: tuple[str, ...]) -> bool:
        had = stacks.get(offset)
        if had is not None and had != stack:
            raise Broken(f"the join at {offset} has {had} and {stack}")
        stacks[offset] = stack
        return had is None

    def jump(one: dis.Instruction, stack: tuple[str, ...]) -> bool:
        return put(one.jump_target, stack) and one.jump_target < one.offset

    todo = True
    while todo:
        todo = False
        for index, one in enumerate(instructions):
            stack = stacks.get(one.offset)
            if stack is None:
                continue
            following = (
                instructions[index + 1].offset
                if index + 1 < len(instructions)
                else None
            )
            name, arg = one.opname, one.arg
            if name in CONDITIONAL:
                stack = stack[:-1]
                todo |= jump(one, stack)
                put(following, stack)
            elif name == "SEND":
                todo |= jump(one, stack)
                put(following, stack)
            elif name in UNCONDITIONAL:
                todo |= jump(one, stack)
            elif name in ("GET_ITER", "GET_AITER"):
                effect = dis.stack_effect(one.opcode, arg)
                put(following, stack[:-1] + (ITERATOR,) * (1 + effect))
            elif name == "FOR_ITER":
                stack = (*stack, OBJECT)
                put(following, stack)
                todo |= jump(one, stack)
            elif name == "END_ASYNC_FOR":
                put(following, stack[:-2])
            elif name == "PUSH_EXC_INFO":
                if not stack or stack[-1] != RAW:
                    raise Broken(f"`PUSH_EXC_INFO` at {one.offset} has {stack}")
                put(following, (*stack[:-1], SAVED, HANDLING))
            elif (
                name == "BUILD_LIST"
                and arg == 0
                and stack[-1:] == (HANDLING,)
                and (instructions[index + 1].opname, instructions[index + 1].arg)
                == ("COPY", 2)
            ):
                put(following, (*stack, COLLECTED))
            elif name == "CALL_INTRINSIC_2" and arg == PREP_RERAISE_STAR:
                if stack[-2:] != (HANDLING, COLLECTED):
                    raise Broken(f"`PREP_RERAISE_STAR` at {one.offset} has {stack}")
                put(following, stack[:-1])
            elif name == "POP_EXCEPT":
                if not stack or stack[-1] != SAVED:
                    raise Broken(f"`POP_EXCEPT` at {one.offset} has {stack}")
                put(following, stack[:-1])
            elif name in TERMINATES:
                if name == "RERAISE" and (not stack or stack[-1] not in EXCEPTIONS):
                    raise Broken(f"`RERAISE` at {one.offset} has {stack}")
            elif name == "PUSH_NULL":
                put(following, (*stack, NULL))
            elif name == "LOAD_GLOBAL":
                put(following, stack + ((OBJECT, NULL) if arg & 1 else (OBJECT,)))
            elif name == "LOAD_ATTR":
                put(following, (*stack[:-1], OBJECT, NULL) if arg & 1 else stack)
            elif name == "SWAP":
                listed = list(stack)
                listed[-1], listed[-arg] = listed[-arg], listed[-1]
                put(following, tuple(listed))
            elif name == "COPY":
                put(following, (*stack, stack[-arg]))
            else:
                effect = dis.stack_effect(one.opcode, arg)
                put(
                    following,
                    stack[:effect] if effect < 0 else stack + (OBJECT,) * effect,
                )
        for entry in table:
            if entry.target in stacks:
                continue
            # `PUSH_EXC_INFO` cannot raise, so a range that opens on one reaches
            # its handler from the instructions after it, where the slot it
            # turned from raw into saved is saved
            opens = index_of[entry.start]
            if instructions[opens].opname == "PUSH_EXC_INFO":
                start = stacks.get(instructions[opens + 1].offset)
            else:
                start = stacks.get(entry.start)
            if start is None:
                continue
            todo = True
            stacks[entry.target] = (
                start[: entry.depth] + ((LASTI,) if entry.lasti else ()) + (RAW,)
            )
    return instructions, stacks


def codes(code: types.CodeType):
    yield code
    for const in code.co_consts:
        if isinstance(const, types.CodeType):
            yield from codes(const)


def main() -> None:
    root = sysconfig.get_paths()["stdlib"]
    walked = broken = 0
    raw_at_a_line: dict[str, int] = {}
    for directory, _, files in os.walk(root):
        if "site-packages" in directory:
            continue
        for file in files:
            if not file.endswith(".py"):
                continue
            path = os.path.join(directory, file)
            try:
                with open(path, encoding="utf-8") as handle:
                    source = handle.read()
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore")
                    # detached from this script's own future flags, which would
                    # otherwise change the bytecode — see `restart_shapes.py`
                    top = compile(source, path, "exec", dont_inherit=True)
            except (SyntaxError, UnicodeDecodeError, ValueError):
                continue
            for code in codes(top):
                walked += 1
                try:
                    instructions, stacks = mark(code)
                except Broken as error:
                    broken += 1
                    if broken <= 5:
                        print("broken:", path, code.co_qualname, error)
                    continue
                starts = {
                    start for start, _, line in code.co_lines() if line is not None
                }
                for one in instructions:
                    stack = stacks.get(one.offset)
                    if stack and stack[-1] == RAW and one.offset in starts:
                        raw_at_a_line[one.opname] = raw_at_a_line.get(one.opname, 0) + 1
    build = (
        "free-threaded" if sysconfig.get_config_var("Py_GIL_DISABLED") else "default"
    )
    print(f"python {sys.version.split()[0]} ({build})")
    print(f"code objects walked: {walked}, broke an invariant: {broken}")
    print(f"a line event with a raw exception on top, by opcode: {raw_at_a_line}")


if __name__ == "__main__":
    main()
