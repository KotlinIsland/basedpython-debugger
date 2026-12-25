# set next statement, and restart frame

two operations, and they are **not** the same act any more

- **set next statement** moves the frame a thread is executing to another line of
    the code it is running. one assignment to `frame.f_lineno`, and nothing is
    resumed: the thread is still held afterwards, at the line it moved to
- **restart frame** runs a frame again. it does that by forcing the frame to
    **return** and then rewinding its **caller** to the line the call was made
    from, so the interpreter builds a frame that has never run. it uses the jump
    primitive twice and it **resumes the thread**, because a caller has to
    actually execute a call for a frame to exist

everything down to [what a restart really is](#what-a-restart-really-is) is about
the jump, and is true of both — a restart is made of two of them

## it works from a `sys.monitoring` callback, with no trace function

this was written down as the open question of the milestone, on the grounds that
cpython permits assigning to `f_lineno` only from inside a trace function and
`bpd` does not install one. that is the `settrace` era's requirement and not this
one. measured on 3.13, 3.14 and 3.15, from a `LINE` callback with
`sys.gettrace()` returning `None` throughout:

- a forward jump takes effect
- a backward jump takes effect and the block genuinely re-executes — jumping from
    the third statement of a three-statement body to the first runs
    `A, B, A, B, C`
- an illegal one raises `ValueError` with a reason already in it

pydevd sets `f_trace` first, which is why reading it suggests otherwise

## where the program is afterwards is derived, never waited for

**no `LINE` event is delivered for the line a jump moves to.** in the run above
the events were `A, B, C, B, C`: the destination really is where the frame is and
it really does run, and the event for it is simply not sent

so the position in the answer is read **off the frame** after the assignment.
a debugger that waited to be told would report the line *after* the one it moved
to, or wait forever for an event that is not coming. that is the single most
likely way to get this feature wrong, and
`a_backward_jump_re_executes_the_lines_between_and_says_where_the_frame_is` is
what fails if it is ever "simplified" into waiting

the same fact has a second consequence, and it is reported rather than left to be
discovered: **a breakpoint on the line a jump moves to does not fire as the program
goes on from there**. it is not offered the instruction the jump lands on. the
breakpoint is still set and fires when the program next comes to the line, and the
answer names it — `unannounced` in MCP, an `output` event in DAP.
`a_breakpoint_on_the_line_a_jump_moves_to_is_named_as_one_that_will_not_fire`
pins both halves

a program can come back to the line before the statement is over. a call split over
source lines does when its arguments are on other lines, since its `CALL` is on the one
it begins on, and so does a `with` whose body is on other lines, whose `__exit__` is
called on its own line. a split condition does not, and neither does a call with only its
closing parenthesis on another line. where it does, the breakpoint fires then —
`a_breakpoint_on_a_split_statement_a_jump_goes_to_fires_when_the_program_comes_back_to_it`

## what a jump does to the frame besides moving it

cpython binds **every unbound local of the frame to `None`** as part of the jump,
and warns that it did — `RuntimeWarning: assigning None to 2 unbound locals`.
that is a change to the program's own state, made because the debugger was asked
to move, and nothing else in a session would ever mention it. the names are read
back **out of the frame** afterwards rather than predicted from the warning, and
reported as `bound_to_none`

a program whose warning filters make `RuntimeWarning` an error is a program where
that assignment **raises**, and cpython leaves the frame where it was. that comes
back as a refusal carrying the exception, like any other

## what a jump does not do

it does not run the cleanup of a block it leaves:

- jumping out of a `with` body does **not** call `__exit__`
- jumping out of a `try` does **not** run its `finally`

cpython accepts both — neither is a refusal it makes — so what is on the other
side of such a jump is a program with a context manager still open. `bpd` does
not pretend otherwise and does not undo it. the lines a jump skips were not
executed, and the effects they would have had did not happen

## a move out of a handler, and the exception it was handling

a jump, a restart's forced return and the caller's move back to its call are each
an assignment to `f_lineno`, and cpython's move pops the
frame's stack down to where it lands. it reads the stack's kinds off
`mark_stacks`, and a popped slot of the kind it calls an exception is written
into `tstate->exc_info` as the exception being handled. that is right for the
slot a handler's `PUSH_EXC_INFO` saved the previous exception in. it is wrong for
the exception a handler is **entered** with, before that push has run, and a
`with`'s handler carries the `with` line: cpython delivers its line event there,
before `PUSH_EXC_INFO`. a move made at that event left the discarded exception as
`sys.exception()` on every later line of the run, outside every handler —
measured for a jump, a reset and a rewind on 3.13, 3.14, 3.14t and 3.15

so `crates/bpd_agent/src/bytecode/stacks.rs` is `mark_stacks` again with its one
exception kind split into three — the exception a handler was entered with, the
slot `PUSH_EXC_INFO` saved the previous one in, and the one it pushed — and
`crates/bpd_agent/src/handled.rs` is the one place every move goes through. it
reads the kinds where the frame is before the move, and after it, when the
deepest exception slot the move popped held the exception a handler was entered
with, puts back what `sys.exception()` said before the move. what cpython does
right is left alone. `scripts/stack_kinds.py` is the same walk in python, and
swept over each interpreter's stdlib it finds the split consistent everywhere
cpython's own asserts are

the other half is what the move **threw away**. a frame inside a `finally` that
an exception is running holds that exception on its stack, and the `finally`
would re-raise it at its end; a frame at a `with`'s handler line holds the one
`__exit__` has not seen yet. a move out pops it with the rest, and the program
goes on as though nothing had been raised. so every answer that moves a frame
names each exception in flight it popped — `discarding` on a jump's `moved`, on a
reset, on an arranged rewind, and on each frame an unwind discards — with one
sentence, `discarding_told`, said by both front ends. an exception an `except`
already matched is not one of these: the handler caught it, and leaving the
handler early is not throwing anything away that was going anywhere

an `except*` keeps what its clauses raise in a list, and raises it when the last of
them has run. so a frame left from a later clause leaves those as well, and each is
named. the list is told apart by how an `except*` begins, an empty list over the
exception with a copy of the exception over it, which the sweep in
`scripts/stack_kinds.py` finds in front of every `PREP_RERAISE_STAR` and which
nothing a program writes compiles to

a frame run again where it stands is not moved by cpython, so nothing here is put
right after it — `handled.rs` reads the same kinds off its stack before anything
is written, and what `sys.exception()` is to answer is part of what is written.
with frames above it, the outermost handler any of them is inside decides

## which frame can move

**only the frame the thread is executing.** every frame below it is suspended in
a call

cpython does *not* refuse a move in one of those, which is the whole reason `bpd`
does. measured on 3.13, 3.14 and 3.15: assigning to a suspended frame's
`f_lineno` is accepted, and the frame then runs on with a value stack that no
longer matches where it is — a function jumped in this way returned a value it
never computed. so a request naming a deeper frame is refused, with that reason
and with the frame that can move

the refusal also answers the question DAP's `restartFrame` implies, because
somebody will ask it: making a deeper frame the executing one would mean
discarding the frames above it, and there is no mechanism for that.
`frame.clear()` answers `RuntimeError: cannot clear an executing frame`, and no
public C API pops a frame

what is left is making each intervening frame **return**, which is a different
operation and is described as one:
[resetting a frame that is not the one executing](#resetting-a-frame-that-is-not-the-one-executing)
is that operation, and it is how restart frame reaches a frame below the top. it
is not a jump into that frame: every frame in the chain is decided before the
first of them is touched, and none of them gets its `finally` and `except` blocks.
what a *jump* cannot do is any of it: it moves one frame and nothing else. pydevd
advertises `supportsRestartFrame: false` rather than answering either question

a django template frame cannot be moved either. it is synthesised over the
`Node.render_annotated` frame that renders it and the interpreter has no frame
for it, so there is no instruction pointer to move

## where a generator is made

the first instructions of a generator are not its body. the call runs them once, they
make the generator, and the body begins after them. the same is true of a coroutine, an
async generator and a generator expression

they carry the line the function begins on: its `def`, or its first decorator when it has
one. a move lands on the first instruction of a line, so a move to that line lands on what
makes the generator rather than on the body, and cpython does **not** refuse it. the frame
makes a second generator out of itself, and whatever was running the first is handed that.
measured on 3.13, 3.14, 3.14t and 3.15: `list` of the generator was empty, `asyncio.run`
returned a coroutine, and some of the programs ended in a segmentation fault

so a move that would land there is refused, as `Refusal::MakesItAgain`, before anything
moves. `a_jump_to_where_the_call_made_a_generator_is_refused_and_the_generator_goes_on`
holds each of the kinds to it. the `def` line of a decorated one has no code, so a move to
it goes to the first line of the body, and is made

a line can begin in both places, and cpython picks between its beginnings by what is on the
frame's stack. in `def it(a): yield (a,` with the rest of the tuple on the next line, the
first line is come back to with the tuple half built, the move goes to where the generator
was made, and it is refused. a generator expression on 3.15 has the line of its first `for`
in both places, the move goes to the body, and it is made —
`a_jump_to_the_first_for_of_a_generator_expression_goes_to_the_body`. bpd works out the same
choice from the same walk of the stack, and checks where the frame is once it has moved.
cpython tells 21 values apart and loses count after that. bpd does not follow it there, so
in code that needs more, a move to a line that begins before the body is refused as one it
did not work out, `Refusal::MayMakeItAgain`, although cpython may have gone to the body or
refused it — `a_goto_bpd_cannot_work_out_is_refused_as_one_it_did_not`

a function that is none of these begins at its body, and
[can be moved to its `def`](#a-function-on-one-line)

a restart that moves the **caller** makes the same assignment. it reads every instruction
that would run again and permits only the ones it knows, and the one that makes a
generator is not among them, so a caller whose call is on the line of its own `def` is
refused — `a_caller_whose_line_makes_a_generator_is_not_rewound_to_it`. from a stop that
is not a line cpython refuses every move, and its own words are what comes back

## the two mechanisms, and which one is tried first

a restart can be done two ways and they have almost nothing in common.
**running the frame again where it stands** never touches the caller.
**rewinding the caller to the call** never touches the frame's locals. one keeps
the frame's identity, the other keeps the caller's line unexecuted, and no single
answer is right for both — so the request carries which is wanted:

| `again`                | what it does                                |
| ---------------------- | ------------------------------------------- |
| `either` (the default) | the reset, falling back to the rewind       |
| `in_place`             | the reset, or the reason it cannot be done  |
| `through_the_caller`   | the rewind, or the reason it cannot be done |

a refusal names the ways that were **tried**, and only those. a user who asked to
rewind the caller is not told about a parameter the frame writes over, because
that was never what stood in their way

the reset is what `either` prefers, because of what it does *not* do. the rewind
re-executes the caller's whole line, so every question about whether a restart is
safe is a question about that line — and most of the refusals below exist only
because of it. reset the frame instead and the caller stays suspended in its
`CALL`, so the line is never re-entered and none of those questions arise:

| the caller's line             | rewound                               | reset in place                  |
| ----------------------------- | ------------------------------------- | ------------------------------- |
| `x = f(f2())`                 | refused — `f2` would run twice        | restarted, `f2` runs once       |
| `x = f(obj.attr)`             | refused — a property would run twice  | restarted, the getter runs once |
| `sorted(items, key=f)`        | refused — `sorted` called it          | restarted                       |
| `x = f(a)` inside a `finally` | refused — bpd cannot say which copy   | restarted                       |
| `f()` as the last statement   | refused — nothing runs after the call | restarted                       |

what the reset costs instead is a much smaller list, and it is about the frame
rather than about its caller — see `Unresettable`. the one that matters most:

- a frame that **writes over one of its own parameters** cannot be reset. the
    `CALL` moved the caller's operands into the parameter slots, so those slots are
    the only place what the call passed still exists, and a frame that has written
    over one has lost it. this is the case the rewind still serves, because
    rewinding re-evaluates the arguments. a parameter that a closure captures is
    held in a cell, which a function written inside this one can write with
    `nonlocal`, so those are read for it too

### it is written, not asked for

assigning to `f_lineno` is how a debugger moves a frame, and it is what a reset
used to do. it is the wrong operation for this in four ways: cpython makes it only
for the frame that is executing, only while a tool is being told of a line, only
off a stack of at most 21 values, and it **binds every unbound local** to `None`
on the way, with a warning through the program's own machinery

that last is the one that would be a lie. a frame sent back to the top of its body
has to start with what a call binds and nothing else:

```py
def f(arg):
    if arg == "never":
        cond = 1
    print(cond)  # a fresh call raises UnboundLocalError
```

so what a move is, is written to the interpreter's own frame:

- where it goes on from — `instr_ptr`
- where it goes on from **when what it called returns** — `return_offset`, counted
    from `instr_ptr`
- how deep its stack is — `stacktop` on 3.13 and `stackpointer` since
- every slot a call would not have bound, emptied: the locals that are not
    parameters, and everything on the operand stack

`crates/bpd_agent/src/inplace.rs` reads and decides all of it first, for every
frame there is, and then makes stores that cannot fail. a refusal is therefore
always a refusal of the whole, with nothing moved. what the frames let go of is
kept until the last store is made, because dropping it can run a finaliser

**nothing is let go of that has not been counted twice.** freeing a slot the
interpreter still counts, or leaving one it does not, is a crash a long way from
here. so the depth of a frame's stack is read from the interpreter's own field,
and worked out by walking the code to where the frame is and taking off what the
call it is suspended in has consumed. a frame the two disagree about is
`StackMiscounted`, and code whose instructions do not agree with each other —
which takes something that rewrites bytecode — is `CodeDoesNotAddUp`

### why the layout is measured rather than written down

all of that is `_PyInterpreterFrame`, which is internal and moves.
`localsplus` is word 9 on 3.13, which has an `int stacktop`, and word 10 on 3.14
and 3.15, which have a `_PyStackRef *stackpointer` instead. `f_frame` is word 3
of `PyFrameObject` under the gil and word 5 without it, because a free-threaded
`PyObject_HEAD` is four words rather than two

that is a per-version, per-build table, and this project does not hand-maintain
one: a table is right until an interpreter it was not written for loads it, and
then it is silently wrong about somebody's memory

so nothing is declared. every field is found by **matching a value bpd already
knows**, against a probe it compiles itself — a generator, because a suspended
generator keeps its locals and its frame data lives *inside the generator
object*, so every read the calibration makes is bounded by an object bpd is
holding and has asked the size of. the probe's three locals are the signature:
one owned reference, one immortal, and one the interpreter never binds at all

|              | `f_frame` | `localsplus` | `PyStackRef_NULL` |
| ------------ | --------- | ------------ | ----------------- |
| 3.13         | 3         | 9            | `0`               |
| 3.14, 3.15   | 3         | 10           | `1`               |
| 3.14t, 3.15t | 5         | 10           | `1`               |

**one match or none.** two candidates is not a tie to be broken by preferring the
lower — it is bpd not knowing which word is the field, and the next thing it
would do with that is write. a build that does not match uniquely is one the
reset refuses on

the position and the depth are found the same way, by where they **change**. the
same probe is suspended at five places in its code with three depths, and the
field is the one place in the header that holds the right value at all of them:

|      | `instr_ptr` | stack depth            | `return_offset` |
| ---- | ----------- | ---------------------- | --------------- |
| 3.13 | word 7      | `stacktop`, `int` 16   | `uint16_t` 34   |
| 3.14 | word 7      | `stackpointer`, word 8 | `uint16_t` 36   |
| 3.15 | word 7      | `stackpointer`, word 8 | `uint16_t` 38   |

`return_offset` is written by a call rather than by a suspension, so it is read in
a frame that is in the middle of one: a `CALL`, a `CALL_FUNCTION_EX` and a `SEND`,
which each go on a different way further. **only a call that was made directly
counts.** once any tool is told of calls — `sys.setprofile`, `cProfile` — cpython
takes `f(*args)` out to native code, which writes nothing there, and a field with
something left in it from before is not evidence.
`a_frame_is_reached_in_a_program_that_is_told_of_its_calls` runs under both

which slots own what they hold needs no table and is argued rather than measured:
a pointer to a `PyObject` is at least eight-aligned, so its low two bits are
clear, and every tagged form cpython puts in a slot sets one of them —
`Py_TAG_REFCNT` and `Py_TAG_DEFERRED` are both `1`, `Py_INT_TAG` is `3`,
`Py_TAG_INVALID` is `2`. so a slot owns a reference exactly when `bits & 3 == 0`,
and a tagged slot is left alone, which is what `PyStackRef_CLOSE` does with one

### a frame that makes cells of its own

a name a nested function captures lives in a cell, and a call makes a new one for
each: `MAKE_CELL` sits before the `RESUME` a frame is put back at, so going back
there does not run it. a closure the first pass made can have got out — into a
list, a callback, a thread — and a second pass sharing its cell would write where
that closure reads, which no call ever does

so a reset does what the call would have. every slot of `co_cellvars` is given a
new cell, empty for a local and holding the argument for a parameter, and the old
one stays with whatever still holds it.
`a_closure_that_got_out_keeps_the_cell_it_was_made_with` has one that did

what the call passed is in that cell and nowhere else, so a parameter that the body or
anything inside it writes is `RebindsAParameter`, as one with no cell is. which
instructions are the parameter's and which are a comprehension's variable of the same
name is followed along the paths through the code: cpython puts the end of an `async`
comprehension after the rest of the function. a cell can also be reached from outside
the code. one that was **emptied** through `cell_contents` is `LostAParameter`, and one
that something else was put in looks like any other, so the reset says that a parameter
holds what it held rather than what was passed

**free** variables are left alone. a fresh frame is handed the very same cells by
`COPY_FREE_VARS` rather than making new ones, so keeping those slots is exactly
right

a comprehension is compiled into the function it is in, and its variables borrow the
slots of names it shares with it. for a local or a cell the function's own is put
back when the comprehension ends, so a frame can be run again from the middle of one.
for a **free** variable it is not: where something in the comprehension captures its
variable, cpython makes the new cell in the slot the enclosing function's was in and
leaves it there. the function reads the comprehension's from then on, and one run
again would read it from its first line. that is `LosesAFreeVariable`

### it leaves no block

putting a frame back at its first line lets go of what was on its stack, which is
**not** running a block's cleanup: a `with` the frame was inside gets no
`__exit__` and a `try` gets no `finally`, and the body then enters that block again
from the top — measured, two `__enter__` against one `__exit__`

what letting go **does** do is finalise what the frame was the last holder of, and
a `@contextlib.contextmanager` is a suspended generator. it is closed then, and
closing one raises `GeneratorExit` at its `yield`, which runs its `finally`. so its
cleanup has run after all, where a class with an `__exit__` has had none

`Reset::inside_a_block` says when a frame was in a block, and both front ends print
it with both halves of that. it is read from the exception table, which has entries
no `with` and no `try` asked for: an inlined comprehension has one to put back the
names it shadowed, and so do a generator, an `await` and an `async for`. those are
told apart by what their handler opens with, and looked past

### what the reset does not claim

**the frame object is the same object.** a fresh call makes a new frame and this
does not, so `id(frame)` is unchanged and anything the program holds it by still
holds it. both front ends say so on every reset, because a client that believed
it had a new frame would be wrong about the program

### resetting a frame that is not the one executing

a frame goes on when what it called returns, so the frames above it have to
return. each is sent to a `RETURN` of its own, and that one instruction is all of
it that runs:

```
outer:3  middle:3  deepest:3   held here, `outer` is asked for
outer:3  middle:3              `deepest` returns
outer:3                        `middle` returns
outer:1                        `outer` is at its first line, and this is the stop
outer:3  middle:3  deepest:3   and on, into frames the interpreter built
```

**nothing of the program runs on the way.** the rest of the line each frame was
called from does not, because the frame has been sent somewhere else: `middle` goes
on at its own return when `deepest` comes back, and not at whatever followed the
call. so it does not matter where in its body the frame made the call, or what
the line does with the answer. `return helper()`, a body that is only `helper()`,
`self.x = helper()` and a call with thirty values already on the stack are all the
same case. `crates/bpd_engine/tests/unwinds.rs` holds each of them to the program's
own account of what it ran

that makes it the one reset that **lets the thread go**: returning is the
interpreter running. so it answers `Restarted::Unwinding` and the reset itself
arrives later, as `StopReason::FrameReset`

a frame being discarded can be inside a `with` or a `try` of its own, and it does
not leave that either. `Discarded::inside_a_block` says which of them were, and
both front ends name them — it is worse than the same fact about the frame being
reset, because a discarded frame is not coming back

everything the frames held is let go of **at the landing**, before the stop, and
not as each returns. so a finaliser cannot be somewhere the thread is held half way,
and a breakpoint in one is not hit. a [catchpoint](catchpoints.md) one reaches is
reported as missed

#### the landing

the frame below a return is handed what it returned, so the target arrives with one
value on its stack. it has to come off before the first line runs, which makes the
landing something that may not be missed

it is a `LINE` callback on a `sys.monitoring` **tool id of its own**, claimed for as
long as the unwind takes and given back as it was found. bpd's own id will not do:
on a free-threaded build a `DISABLE` another thread decided on can be applied after
this one armed the line, and a detach takes the id away. a `DISABLE` takes off only
the tool that answered it, and nothing answers it on this one. `PY_START` is armed
beside it with a callback that does nothing, because cpython announces the line
after an instrumented `RESUME` even when it is the line the frame was on — which in
a function written on one line it always is

the highest free id is the one taken. cpython tells the tools of an event from the
highest down and stops at the first that raises, so the higher this one is the
fewer there are that could keep it from being told

there are six ids, and one of them is bpd's own. when something holds all of them the request
is `NoToolIdLeft`, and the stack says so before anybody asks

cpython loses events when a second tool joins a code object: whichever tool had
`INSTRUCTION` there is told of no instruction of it any more, on 3.13, 3.14 and 3.15.
that is an attribute breakpoint of bpd's own, and any tool of the program's that counts
instructions. asking the interpreter to offer its events again puts it right, so that is
done as soon as the id is armed —
`the_instructions_another_tool_is_told_of_are_not_lost_to_a_second_tool` and
`an_attribute_breakpoint_is_hit_in_the_frames_that_were_run_again`

while an unwind is in flight, every other callback of bpd's on that thread answers
nothing. what they would be told of is a frame returning a value the program did
not compute. a catchpoint reached then — by another tool, as it is told of a return
— does not hold the thread either, because the frames are half way and there is no
program there to look at. it is reported as `Missed::WhileRestarting`

bpd's own id is told of the same line straight afterwards, or not at all when nothing
was armed there, and must not take it for the program getting there a second time. so
the landing leaves a note of the line it was held at, and the note is good until this
thread runs an instruction of the code or begins it again. bpd's own id has
`INSTRUCTION` on the code for that long:
armed as the line is announced, it is told of the very instruction the line begins
with, whether or not it was told of the line, which
`the_interpreter_tells_of_an_instruction_armed_as_its_line_is_announced` measures.
it has `LINE` for as long, because cpython 3.13 leaves that first event out when
`LINE` comes off in the line's own event, which giving the landing's id back would do.
when that instruction raises it is the only one the frame runs, and the note would be
taken for the next call's line.
`a_line_whose_first_instruction_raises_is_over_when_it_has` is what pins it

it has `PY_START` too, for the tool that is told of the line after the landing's was
and raises from it. bpd's own is told of nothing then, and the frame may run nothing
more. whatever gets to that line next is another frame, which begins —
`a_line_another_tool_raised_from_at_the_landing_is_hit_the_next_time`

a note belongs to a session. a detach at the landing leaves none, and neither does a
fork evaluated there leave one in the child, where bpd has given its id up

nothing about the line itself would do instead. the next call can have the same frame
at the same address, and a loop comes round to the same line of the same frame.
`a_breakpoint_set_at_the_landing_is_hit_by_the_next_call` and
`a_loop_comes_round_to_the_line_it_landed_on` are the two

the frame is not held either: a frame something holds keeps its locals when it
returns, and what they hold would be finalised when bpd let go rather than when the
program did. `a_frame_that_was_run_again_lets_go_of_its_locals_as_it_returns` pins that

a trace function can **move** the frame as it is told of that line, which is before
bpd is. the frame has still been returned into, so it is a landing like any other: what
it was handed comes off its stack, and the stop says the line it was moved to

the frames above are another matter. each is sent to a return, which can be on a line
of its own, and a trace function told of that line could send the frame back into its
body. so `f_trace_lines` is taken off them first, and a `sys.settrace` function is told
of no line of theirs. a `sys.monitoring` tool cannot be kept from it. a frame one of
those moves **runs on as the program**, and bpd treats it as the program: it answers
breakpoints, steps and pauses on that thread again, and the target is run again when
the frame returns. it is the program's from the moment it is moved. a breakpoint on the
line it was moved from is not hit, because the program never got there, and one on its
return is hit when it gets back to it. so the landing's id has `LINE` on the code of the
frames above too, and is told when the line of a return is announced a second time —
`a_moved_frame_that_reaches_its_own_return_is_the_programs`. two threads can be on their
way out of the same functions, and each id minds only the thread that claimed it

until then another unwind on the thread is `AlreadyUnwinding`, and the target's own line
is where it was sent rather than where it made the call. a local something gives the
target on the way is taken off it again as it lands, so that what the stop says is
unbound is —
`a_local_given_to_the_frame_on_the_way_is_not_bound_when_it_lands`. when
such a frame raises instead, `RestartAbandoned` says `AnotherToolMovedAFrame`

#### a function on one line

its body is on the line of its `def`, and cpython announces a line the frame was on
already only after a `RESUME` nothing has specialised. so as a thread is let go with
a frame that was put back standing there, bpd has the interpreter offer its events
again, which instruments that `RESUME`, and a breakpoint on the line is hit.
`a_breakpoint_on_a_function_of_one_line_is_hit_when_it_is_run_again` holds both kinds
of reset to it

a jump to that line, in a function that is not a
[generator](#where-a-generator-is-made), goes to the same place, and a breakpoint on it
[keeps the start instrumented](breakpoints.md#a-line-the-frame-starts-on). so the
line is still ahead of the frame, and the answer does not say that its breakpoints
will not fire —
`a_jump_to_the_line_a_function_starts_on_is_told_of_the_line`

#### a module's first line

a function is put back at its `RESUME`, which carries the line of the `def`, and its
first line is announced when it gets there. a module's `RESUME` carries line 0,
which is not a line of the file, so a module is put back at its first line itself

the interpreter does not announce that line as the module goes on from it, which is
the same fact
[a jump](#where-the-program-is-afterwards-is-derived-never-waited-for) meets and is
answered the same way: `Reset::unannounced` names the breakpoints on it that will not
fire then, and both front ends say so

#### the other tools of a program

they are told of each return, as they would be of any other: a `sys.monitoring`
tool with `PY_RETURN` set and a `sys.settrace` function both see the frames above
return `None` — or, on 3.13, the constant of a function that returns one, which
there is part of the instruction. a profiler that keeps a stack stays balanced for
it

one that **raises** as it is told has raised into the program, and the frame is not
run again. the frames above stand where no handler of their code covers them, so the
exception leaves them all. what happens then depends on where it was raised:

- **out of the target**, when nothing there covers it. the thread is held in the
    target's `PY_UNWIND`, with the exception in flight
- **into a handler**, in a frame below the target or in the target itself: a body
    whose first statement is in a `try` has a first line that is covered, and the
    first line is one of the things a tool is told of. the thread is held in the
    `EXCEPTION_HANDLED`, before the handler has run. that is every entry of an
    exception table — an `except` that may not match, a `finally`, a `with` — so it
    is said to be on its way into a handler, and never to have been caught
- **nowhere bpd is told of**, when the tool raises from being told of the exception
    too. the thread is held at the first thing bpd is told of afterwards, in whatever
    frame that is. what is there is still to be decided: a breakpoint on that line
    is hit after it, and a step from it goes to the next one

each is `RestartAbandoned`, with `AnotherToolRaised` naming the exception and saying
whether it reached a handler. an exception is named only when its traceback goes
through a frame of the unwind **where the frame had been sent**. one that does not is
the program's own — raised since, or caught by one of these frames before any of this
and raised again — and then bpd says that it cannot tell what the tool raised. `PY_UNWIND` and
`EXCEPTION_HANDLED` are armed for the whole program while an unwind is in flight,
because cpython takes neither for one code object

a step from any of these goes where the exception does. bpd's own id has `PY_UNWIND`
for as long as an unwind is in flight, because cpython reads which tools an event is
for before it tells the first of them, and the event the step has to hear of is the
one the thread was held in

a tool that ends the whole **thread** by raising from everything leaves none to hold,
and no stop comes of it. the answer to the request says so. the id is given back, and
what the frames held is let go of as the thread ends, on that thread, so whatever joins
it finds it done. on the main thread it is let go of as the program exits, while there is
still an interpreter for a finaliser to run in —
`what_an_unwind_held_is_finalised_when_a_tool_ends_the_program`

a tool that **forks** as it is told takes the unwind with it, and the frame lands in
the child as well. a child that is [debugged](subprocesses.md) is held at the line that
forked first, like any other. its frames are where the restart sent them and not where
the program was, so the stop names the function its parent was restarting. a fork made
by any *other* thread takes only the claimed ids, which the child gives back

#### what refuses a chain

- a frame above that is a generator or a coroutine, whose return is a
    `StopIteration` in whatever drives it
- one that **never returns**. a function that only loops or raises has no `RETURN`
    to be sent to — `AFrameAboveNeverReturns`
- one with no return within 65535 code units of its start, which is as far as
    sixteen bits of `return_offset` reach
- on a **debug build of 3.13**, one that returns only constants. `RETURN_CONST`
    leaves the value it was handed on the stack, and that build asserts a frame
    returns with an empty one
- one that native code called, which is the next section

#### native code between two frames

`f_back` steps over native code, so a frame `sorted` called as its `key` has the
frame that called `sorted` as its `f_back`. every other question here is asked of
the two python frames and none of them sees what is between

a forced return there goes into the native code, which carries on. measured on
3.14, held in the first `key` of `sorted([2, 1], key=key)`:

| what `key` was forced to return | what happened                                                             |
| ------------------------------- | ------------------------------------------------------------------------- |
| its argument                    | `sorted` called `key` again, so the program ran during the unwind         |
| `None`                          | the same, and then `sorted` raised `TypeError` and the program died of it |

so every frame above the target has to have been called by the next one down
**directly**, read off the interpreter's own `previous` link the way
[not called directly](#the-other-four-refusals) is, and one that was not is
`AFrameAboveWasCalledThroughNative`. it is decided with the rest of the chain, so
nothing has moved, and the stack says `restartable: false` for every frame below
it. the frame native code called can still be run again itself, because that
never returns into anything

**this refuses the caller of a class whose `__init__` is held too**, and that one
used to work: `None` is what an `__init__` returns anyway. it is given up because
the frame cannot say which case it is. `list(map(C, items))` enters an `__init__`
from native code with the same `f_back` as `C()` does, and there `map` goes on to
build the next object

`an_unwind_never_forces_a_return_into_native_code` is the acceptance, and it
checks what the program ran rather than what `bpd` said

## what a restart really is

**the frame it names does not move.** it is moved to the point in its own code
where a return's value is loaded, so the loads and the return are all that runs
and it **returns** — and then the caller is rewound to the line the call was made
from, so the caller makes the call again and the interpreter builds a frame that
has never run

```
caller:9  →  f:3 f:4 f:5   the call, and the frame forced out at f:5
caller:10 →                the caller's next line, where the rewind is made
caller:9  →  f:3 f:4 f:5 f:6   the call again, into a frame with fresh locals
caller:10                  and on, with the answer the program would have had
```

two things fall out of that, and they are the whole reason it replaced a jump to
the frame's own first line:

- **the locals are the ones a call binds.** a function that adds 100 to its
    parameter and is restarted gets the parameter the *call* passes, not the
    value it had already written.
    `a_restarted_frame_runs_again_with_locals_the_call_bound_and_not_the_ones_it_had`
    asserts on what the program itself recorded, because bpd reporting a fresh
    frame and the frame being fresh are different claims
- and **the cleanup still does not run.** forcing the frame out is an
    `f_lineno` jump, so [what a jump does not do](#what-a-jump-does-not-do)
    applies to it unchanged. measured on 3.13 and 3.14 with a plain class
    context manager: two `__enter__` and **one** `__exit__`; with a bare
    `try/finally`: the body twice and the `finally` once. so a context manager
    the frame had open is still open, and the restarted call opens a second one

    this page, the commit that introduced the mechanism, and four other places
    claimed the opposite, on a measurement that used a
    `@contextlib.contextmanager` fixture — whose `finally` runs when the
    generator is **collected** rather than when the block is left, which is not
    the jump doing it. `a_context_manager_open_across_a_restart_is_not_exited`
    is the plain class version and pins what the jump really does

    but the collection is not unrelated either, and saying so was the next thing
    to get wrong. the forced-out frame **dies**, and anything it was the last
    holder of is finalised right then — a `__del__`, or the `GeneratorExit`
    thrown into a suspended generator, which runs its `finally` and the
    `__exit__` of any `with` inside it. a `@contextlib.contextmanager` is that
    shape, so its cleanup does run, at a point the program never reached. the
    jump runs no **block** cleanup; the death runs whatever a finaliser does,
    and `Restarting::told()` says so rather than enumerating it

it **resumes the thread**. the answer says what was arranged, and where it got to
arrives as a stop of its own: `restarted` at the first line of the fresh frame,
or `restart_abandoned` carrying which of its reasons it was. that list is
`non_exhaustive` and this sentence deliberately does not enumerate it — an
earlier version named one of three causes, and a client reading it as a complete
set would be reading a false one. a third thing can also happen: another stop
takes the restart off, and neither arrives

what it still does **not** do is undo anything. side effects the old frame
performed are performed, and the frames it called are gone

## what the tail writes where the callee can see it

`disturbed` and the read guard both reason about names **on the caller's line**.
Neither sees state the *callee* reads that the tail writes and the line never
reads back:

```python
G = 1


def reads_it():
    return G + 0


def caller():
    global G
    got, G = reads_it(), 99  # the restarted call reads 99, not 1
```

so a tail `STORE_GLOBAL` or `STORE_DEREF` is refused as `tail_writes_shared_state`
— 143 of 7401 permitted call sites on 3.13 and 150 of 7520 on 3.14. bpd would
have to read the callee's code, and everything it calls, to do better.

### what this costs, and why it is paid

A **module body**'s namespace *is* its globals, so a top-level `kept = f(1)`
writes a global too, through `STORE_NAME` — and if `f` reads `kept`, the
restarted call reads what bpd stored. Same hazard, so it is refused the same
way, which `Namespaces::locals_are_globals` decides: true of a module body and
of nothing else, because a function's locals are slots and a class body's
namespace is its own.

| what the tail writes                              | 3.13        | 3.14        |
| ------------------------------------------------- | ----------- | ----------- |
| a global or a cell, of all permitted sites        | 143 of 7401 | 150 of 7520 |
| any name, of permitted sites in a **module body** | 520 of 1128 | 537 of 1156 |

The second row wants the module-body denominator rather than the global one. An
earlier version of this page used the global one and concluded "very nearly every
module-level restart" — asserted rather than measured, and wrong by about a
factor of two: **608 module-level sites on 3.13 and 619 on 3.14 still restart**,
a majority.

The module-body case is refused rather than excused because the alternative was
to refuse `got, G = f(), 99` and allow `kept = f(1)` on the grounds that the
second is *unlikely* to be read — treating the two on likelihood rather than on
kind, which this project does not take as a justification.

**What still restarts from a module body:** any line that stores nothing *after*
the call — a bare call statement, one whose result is discarded, a decorator, and
`f(w := 3)`, whose store lands before the call. Pinned by
`a_module_body_call_that_stores_nothing_still_restarts`.

**What is not covered, and is a real limit rather than a safe one.** The refusal
is about *where* the tail writes, not about whether the callee reads it. bpd
does not read the callee's code, so:

- a restart is refused for a global the callee never touches — an over-refusal,
    fail-closed, and the message says bpd does not read the callee to find out
- a class body's `STORE_NAME` is allowed, and it is genuinely not the globals —
    but a callee reading the *class* namespace through a closure over it is not
    something this analysis models
- nothing here reaches state written through an attribute or a subscript;
    `STORE_ATTR` and `STORE_SUBSCR` are off the allow list entirely, so a line
    carrying one is refused before this question is asked

Closing the first of those would need the callee's `co_names`, and everything it
transitively calls, which is why it is not attempted.

## which of the caller's names the forced return lands in

the answer is a **walk**, not a list of the stores after the call. the call
leaves one value on the stack and the analysis follows the rest of the line to
see which stores consume that value — because naming every store is right for
`x = f()` and wrong for ordinary lines beside it:

- `a = f(); b = spare` fuses into `STORE_FAST_LOAD_FAST ('a', 'spare')`, whose
    two names are different operations: it **writes** `a` and **reads** `spare`
- `a, b = f(), spare` stores in the opposite order to the one it is written in,
    so the name that gets the call's value is not the first
- `box = [f(), spare]` puts the value in a container, and the container is
    reachable by the name stored right after it

the stack is modelled from the call's own value down. what the caller pushed
before the call is not modelled and does not need to be — none of it came from
the call, so a pop reaching past that floor consumes a value the program
computed itself. the one shape with no answer is a `SWAP` that would put the
call's value below the floor, and that is `span_not_understood`, which says it
is a gap in `bpd` rather than something to change about the program. no
permitted call site in either stdlib has a `SWAP` after the call.

## the exit and the caller's tail are asked different questions

both are spans of allow-listed instructions, and they do **not** get the same
answer about a checked load. `frame_lineno_set_impl` walks `co_nlocalsplus` and
fills every NULL slot with `None`, so a jump to an exit binds every unbound
local on the way — `LOAD_FAST_CHECK` cannot raise there. it leaves cells alone,
which is why an unbound **cell** still can.

the caller's tail is the other way round. it runs *before* anything moves the
caller: the forced return lands, the rest of the line runs with it, and only then
does the line event fire that the rewind is made from. so a slot holding nothing
still holds nothing when `LOAD_FAST_CHECK` reads it, and it raises
`UnboundLocalError` out of the tail.

`bpd_agent::bytecode::Moved` is that difference, as a type rather than a thing to
remember at a call site. before it existed, `packed = (f(1), spare)` with `spare`
bound only on a branch was answered `Arranged` and then abandoned as
`CallerLeft` — a restart that was never possible, discovered by attempting it.

## the unit is the caller's line, not the call

the rewind sets `f_lineno`, which lands at the **first instruction of the line**.
so the whole of the caller's line runs a second time, and everything on it besides
the one call is a thing that would run twice

that is why most of this feature is refusals, and every one of them is decided
off the bytecode **before the frame is touched**. `bpd` either refused, or it has
read the instructions and knows what running them again does — there is no case
where it finds out halfway

| the caller's line    | what is on it | why it is refused                                                                           |
| -------------------- | ------------- | ------------------------------------------------------------------------------------------- |
| `x = f(obj.attr)`    | `LOAD_ATTR`   | a property is code of the program                                                           |
| `x = f(d[k])`        | `BINARY_OP`   | so is `__getitem__`                                                                         |
| `x = f(k + 1)`       | `BINARY_OP`   | so is `__add__`                                                                             |
| `if f(k):`           | `TO_BOOL`     | so is `__bool__`                                                                            |
| `obj.slot = f(k)`    | `STORE_ATTR`  | a setter, handed the forced return's value                                                  |
| `[f(), f()]`         | two `CALL`s   | the completed sibling call re-runs                                                          |
| `[f(n) for n in ns]` | two `CALL`s   | PEP 709 inlines a comprehension into the caller's own frame, so the whole construct re-runs |
| `x = f(k)`           | nothing else  | **permitted**                                                                               |

**the unit is a span, not a range and not a line.** `co_lines` yields a range per
contiguous run of instructions, and neither one range nor all of them is what
runs again:

- one **range** misses the other branch of a conditional expression, whose
    ranges each look like a single clean call on their own
- every **range of the line** over-includes the second copy cpython makes of a
    `finally` body — which counted one call as two — and *under*-includes a call
    split over source lines, whose argument is attributed to the **argument's**
    line rather than the call's, so `got = f(\n    obj.attr\n)` hid its
    `LOAD_ATTR` entirely

what the interpreter really runs is the span from the **jump destination** to the
end of the contiguous run the call is in. before the call is what re-executes;
after it is what runs with the value of a return the program never made, and then
again after the restart

**the destination is cpython's to choose, and bpd checks it rather than
predicting it.** `marklines` marks every `co_lines` range start as a candidate,
and `frame_setlineno` picks the candidate whose stack is compatible with where
the frame is now — so a jump made from inside a block can land on a later copy.
measured on 3.13, 3.14 and 3.14t: jumping to `with cm:` from inside its body
lands at offset 32, while the lowest offset of that line is 2

an earlier version of this page called the lowest offset a measured fact. it was
measured only from *outside* the blocks, which is the one position where it
happens to hold. the lowest offset is still what the analysis starts from — it
has to start somewhere — but it is a guess, and both places it is used check it:

- the **exit** is not guessed at all, and is not a line: it is one offset, made
    the only destination cpython has to choose between — see
    [reaching an offset](#reaching-an-offset-f_lineno-cannot-name). an earlier
    version jumped speculatively and put the frame back when the landing turned
    out unusable — and the put-back landed on a *different copy* of the same
    line, so a frame stopped on the exception copy of a `finally` came back on
    the normal copy while the answer said `NoCleanExit`, which says nothing
    moved. the debuggee then died
- the **caller** cannot be jumped before the callee is forced out, so its guess is
    carried and compared with the landing at the moment of the rewind. a mismatch
    abandons the restart, with `restart_abandoned` saying which offset was read
    and which was reached, rather than resuming into a span nobody checked

the same allow list governs the **exit**, where it is a forward walk: from the
destination, every instruction up to the first return must be a load. accepting a
line because *some* range of it was loads and a return let
`return (side_effect(99) if total else None)` through — the jump landed on the
call, and the debugger made a call of the program's before restarting anything

that figure, and the one about what lies past the end of a caller's span, come
from `scripts/restart_shapes.py` — which prints what it counted, whole
instruction runs rather than first opcodes, against whichever interpreter invokes
it. a structural claim quoted in a doc and re-derivable by nobody is the thing
this page has spent several rounds removing, and two sets of figures were wrong
here before the script existed

the list of what may share the span is an **allow list**, and that is deliberate.
a list of the dangerous opcodes fails open — an opcode a future interpreter adds
is one nobody wrote down — and 3.13 and 3.14 already spell half of these
differently: `LOAD_FAST` became `LOAD_FAST_BORROW`, `BINARY_SUBSCR` was folded
into `BINARY_OP`, and `RETURN_CONST` became a `LOAD_CONST` and a `RETURN_VALUE`.
so what is permitted is loads, stack shuffles, `BUILD_TUPLE`/`BUILD_LIST`, and a
store into the names the caller's line binds — and anything else refuses, naming the opcode

the instructions are read through `dis.get_instructions`, on the request path and
never on the event path — and that request is usually a stack, which says of
every frame whether a restart would be taken up; see
[which frames are offered a restart](#which-frames-are-offered-a-restart).
decoding `co_code` against a table of opcode numbers would be one more thing
hand-maintained against an interpreter that renumbers them every release

## reaching an offset `f_lineno` cannot name

`frame.f_lineno` is the only supported way to move a running frame, and it will
only land on a **mark**. `marklines` walks `co_linetable` and marks each range
start whose line differs from the last; `frame_lineno_set_impl` then chooses
among the marks carrying the line that was asked for.

that is the *whole* of what made an exit rare. cpython fuses a function's
implicit `return None` onto the **last statement's** line:

```
def f():
    a = 1
    print(a)                line 5: [LOAD_GLOBAL, LOAD_FAST_BORROW, CALL,
                                     POP_TOP, LOAD_CONST, RETURN_VALUE]
```

the last two instructions are a perfectly clean exit. they are just not at a
range start, so no line number names them — and the start of line 5 does name a
`print`. that is an ordinary function, and it used to be refused.

everything else `frame_lineno_set_impl` does is already general over offsets, and
is exactly what this needs: `mark_stacks`, the stack-compatibility check, the
unwind that decrefs what it pops and hands an `Except` entry back to
`tstate->exc_info`, and binding unbound locals to `None`. so the offset is made a
mark. for the length of one assignment the code object's line table is replaced
by one carrying a line number the code object does not otherwise have, starting
at the offset wanted:

```
the real table, byte for byte, up to the offset │ sentinel │ sentinel │ …
```

and then it is put back. the prefix is **byte-identical** — every offset the
frame can actually be at keeps the line it really has, and only the epilogue it
is about to be moved into reads differently.

two things fall out of it:

- the sentinel is the only line in the table, so cpython has exactly **one**
    candidate. the choice between marks — the thing the old rule's "every range
    start must walk clean" existed to be safe against — is gone
- `compatible_stack(from, to)` returns true for **any** `from` when `to` is the
    empty stack, so a depth-zero target is reachable from anywhere in the
    function. no `incompatible stacks`, and no `can't jump into the body of a for
    loop` to route around

`scripts/restart_shapes.py` measures what it buys, against the interpreter's own
stdlib: code objects with a clean exit go from 20.4% to 65.7% on 3.13, 17.2% to
55.2% on 3.14, and 17.4% to 55.4% on 3.15.

### the offset has to be at abstract stack depth zero

the move unwinds the frame's stack **down** to the target's depth and no further.
a target at depth one would have the frame return whatever the unwind happened to
leave on top — an intermediate value of the program, returned as if the function
had computed it, silently.

depth is counted backwards from the return, because that is the one point in a
code object whose depth cpython states: `mark_stacks` holds
`pop_value(next_stack) == EMPTY_STACK` at `RETURN_VALUE`, so exactly one value is
on the stack there, and `RETURN_CONST` carries its own and takes none. each step
back is `dis.stack_effect`, which is `PyCompile_OpcodeStackEffect` — the same
function `mark_stacks` itself falls back to for everything it does not
special-case. a run that never reaches zero is not offered.

### what can be observed while the table is swapped

`PyCode_Addr2Line` reads the line data monitoring cached, **not** the line table,
for any code object instrumented for `LINE` — and a frame `bpd` can restart is in
one. so `frame.f_lineno` and every traceback answer the real line throughout,
measured on 3.13, 3.14 and 3.14t. what does read differently is `co_lines()`,
`co_positions()` and `dis` over that one code object's tail, until the table is
put back.

the cached line data cannot be corrupted by the window either: `initialize_lines`
runs once, when `LINE` is first enabled on a code object, and the result is freed
only in `code_dealloc` — so a code object already instrumented will not re-read
the table at all.

the swapped-in bytes are **never freed**. a thread that read the pointer out of
the field before it was put back may still be reading the bytes behind it, and on
a free-threaded build nothing serialises the two. they are tens of bytes and
there is one per forced exit.

### the `unsafe` this takes

`unsafe_code` is denied for the whole workspace and allowed in the modules that
need it, each with its reason. `bpd_agent::linetable` is one, for two reads and four writes of a single word.
`pyo3-ffi` does not declare `PyCodeObject`; hand-writing the layout is the
per-version table this project refuses everywhere else; and doing the same poke
through `ctypes` would only move it out of the lint's sight.

what makes it reviewable is that the slot is not believed, it is **checked**. it
is found by comparing the code object's own words against the address of its own
`co_linetable` — calibrated once against a probe `bpd` compiles itself, and
compared again immediately before every write. swept over both stdlibs it is the
same word for every code object, and unique for all but one of 31927 on 3.14. a
slot that does not check is `exit_not_addressable`, and not a write.

the table `bpd` builds is checked too, and by cpython: with it in place and the
frame still where it was, `co_lines()` has to read back exactly one range,
starting at the exit, carrying the sentinel. if it does not, the table goes back
and nothing moved.

### what this does not reach

the caller half. a rewind can only be made from a `LINE` event, and the same
doctoring **cannot** manufacture one: `initialize_lines` runs once per code
object and every caller `bpd` could restart in is already instrumented. tried and
measured — the table is in place, `set_events` is cycled, `restart_events()` is
called, and no event fires. so
[nothing runs after the call](#the-other-four-refusals) stands.

## the other four refusals

**no clean exit.** a frame is forced out by moving it to the point where a
return's value is loaded, so that the loads and the return are all that runs.
what has no such point is a function **every** return of which returns an
expression:

```
def size(path):
    return path.stat().st_size     [ …, CALL, LOAD_ATTR, RETURN_VALUE ]
```

there is no sequence anywhere in that code object which produces a value and
returns without running the program, so no mechanism reaches it — not this one
and not a different one. a function that falls off its end, or that returns a
name or a constant anywhere, has one. `scripts/restart_shapes.py` counts what is
left: 34.3% of code objects on 3.13, 44.8% on 3.14 and 44.6% on 3.15, the two
later figures inflated by the PEP 649 `__annotate__` functions those releases
compile — 5141 and 5332 of them, each returning a dict display, and none of them
a frame anybody restarts

a function with several returns offers all of them, highest offset first — the
epilogue, which is where the implicit `return None` lives. a refused assignment
moves nothing and binds nothing, measured on 3.13, 3.14 and 3.14t, so trying
costs nothing

**nothing runs after the call.** the rewind can only be made from a `LINE` event:
cpython answers `can only jump from a 'line' trace event` to anything else, so
`PY_RETURN` cannot drive it. if the call line's own instruction range holds the
`RETURN`, execution never enters another line of the caller and there is nowhere
to move it from

```
def c(): f()                   no line event follows — refused
def c(): f(); print(...)       a line event follows
def c(): r = f(); return r     a line event follows
```

**not called directly.** this was written down as unreachable, on the grounds
that a caller suspended in a C call gets no line event while it runs. it was
reachable, and it is the case that restricts JVMTI's `PopFrame` too. `f_back`
steps over native code, so a frame `sorted` called as its `key` has the frame
that called `sorted` as its `f_back`, and the rewind was arranged against it.
the forced return went into `sorted` rather than into that line — with `None`,
the local cpython binds — `sorted` raised `TypeError` comparing it, the restart
was abandoned as `caller_left`, and the program died of an exception bpd had
caused. measured on 3.14, and
`a_frame_called_through_native_code_is_refused_a_rewind_rather_than_returning_into_it`
failed on it before the check

it is refused now, `NotCalledDirectly`, read off the interpreter's own
`previous` link — see [retry](restarts.md#what-is-decided-before-anything-is-let-go),
which asks the same question for a different reason. it is asked **after** the
caller's line is read, which names a frame no `CALL` entered — a property
getter — more exactly. the reset still takes up a frame `sorted` called: it moves
only the frame, and `sorted` is suspended in its call and never re-entered

**no caller.** the outermost frame of the program has nothing above it but bpd's
own bootstrap, and a restart is the caller making the call again

## the three refusals about names rather than shapes

the rules above are about the **shape** of a line. three refusals are about what
the frame holds, and they are the ones that closed this feature's most subtle
defects — a forced exit that raises into the program rather than returning is a
false `Arranged` that looks like a clean one

- **a namespace that is not a plain dict.** `LOAD_GLOBAL`'s fast path needs the
    globals **and** the builtins to be exact dicts, because a miss in one falls
    through to the other; off that path it is `PyObject_GetItem`, which runs the
    mapping's `__getitem__` or `__missing__`. `LOAD_NAME` and `STORE_NAME` are
    the same question about a module or class body, where `__prepare__` can put
    any mapping there. `NamespaceIsNotADict`
- **a read the frame holds nothing for.** `LOAD_DEREF` on an empty cell and
    `LOAD_GLOBAL` on a name in neither globals nor builtins both **raise**.
    cpython binds a frame's unbound *locals* to `None` when it moves and leaves
    both of those alone — measured, and the note here used to say otherwise.
    `ExitWouldRaise`, naming the name
- **a caller stopped where its own line table has no line.** there is nothing to
    rewind to, and picking a nearby line would be picking which statement runs
    again. `CallerHasNoLine`

the first two are produced **twice** — once about a line the frame would be
forced out through, once about the caller's call line — and they carry which,
because for a while they shared one message written for the caller. a user
refused because of a `LOAD_GLOBAL` on the frame's own `return` was told the
caller's line stored into a `__prepare__` namespace, which was wrong in every
particular

## what the line calls, asked twice and then watched

running the caller's line again loads what it calls again, and a name can hold
something else by then: a function that rebinds its own global, a `finally` the
retry's exception passes, a `__del__` the forced return sets off. a frame the
second pass built would then be a different call, and the stop calling it
`restarted` would be false

**before anything is let go**, the span up to the call is followed on a symbolic
stack — every instruction in it is on `BESIDE_THE_CALL`, so that is exact — to
the load the callable came from. a callable from no load on the line is
`CalleeNotNamed`. the name is then read the way its opcode reads it, without
running the program's code: a fast local or a cell through the frame's own
slots, `LOAD_GLOBAL` through the globals and then the builtins, `LOAD_NAME`
through the locals first, and a namespace that is not an exact dict is
`CalleeNotNamed` too, because reading it could run its `__missing__`. what it
holds has to be an exact function, or an exact bound method of one, running the
frame's own code — anything else is `CallsSomethingElse`, naming the name and
what it holds: another function, nothing, or an object of another type

**at the move**, after the program has run, it is asked again, against the
**object** found the first time: another function object running the same code
has its own defaults, cells and globals, so it is a different call. the span up
to the call is asked again too, because the namespace checks are about what the
program has bound. a line that no longer holds up is
`no_longer_restartable`, and **the caller is not moved**, so nothing runs a
second time

**while the line runs again** nothing can be asked in advance: the second pass
itself runs code — a store on the line drops an object whose `__del__` rebinds
the name. so the restart watches, and a fresh frame counts as the call only if
it is begun by the caller **at its call instruction** — `f_back` is the caller
and the caller's `f_lasti` is the call — called directly, running the frame's
code. a frame begun anywhere else, a finaliser's included, is not the call and
is let run. what can happen instead:

| the second pass                                 | `why`                   | held                                     |
| ----------------------------------------------- | ----------------------- | ---------------------------------------- |
| began another python frame at the call          | `called_something_else` | where that frame begins                  |
| raised in the caller before the frame was begun | `call_raised`           | in the caller, with it in flight         |
| went past the call, or returned, beginning none | `not_called_again`      | at the caller's next line, or its return |

a raise in the caller while the restart waits for its frame is the line's own:
cpython raises `RAISE` again in every frame an exception propagates into, but the
fresh frame was never built, so there is none it could have come up from. it is
held as `call_raised` **before** an exception breakpoint sees it, because the
exception was raised by a pass over the line the program would not have made.
the caller's next line, or its return, with no frame begun, means what the call
made was native code, which begins no frame to see it by

## the frames restart frame refuses, and what was measured

a **generator, coroutine or async generator** frame, all three, and for one
reason rather than three: `f_back` of such a frame is **whoever resumed it**,
which need not be what produced it — and the whole mechanism is "make the
caller's line build the frame again". measured on 3.13, 3.14 and 3.14t:

| shape                        | what happened                                                                                                                                              |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| a generator forced out       | `next(it)` raised `StopIteration`, which left the caller instead of reaching a line event, and the program died                                            |
| a coroutine driven by a task | `f_back` was `asyncio.events.Handle._run`, and rewinding *that* answered `InvalidStateError: __step(): already done` — the event loop was what got rewound |
| a coroutine awaited in place | it restarted correctly                                                                                                                                     |

the third is refused with the other two, and that is the finding worth writing
down: nothing in the frame distinguishes it from the task case. both are a
coroutine frame whose `f_back` is a python frame, and a debugger that permitted
the one it could not tell apart from the other would be guessing

the generator case is the one that makes the refusal load bearing. the caller's
line `second = next(it)` is `LOAD_GLOBAL, LOAD_FAST, CALL, STORE_FAST` — it passes
every other test this feature makes, so without the refusal by kind nothing would
have caught it

set next statement to a line of the body is the operation that works there, and
the refusal names it. a backward jump inside a generator body re-executes it and
the generator goes on yielding

## what a restart changes that nothing else would say

the forced return is a **real** return with a real value, so the rest of the
caller's line runs with it before the rewind. `got = f(x)` really does store it in
`got`. that is a value the program never computed, sitting in a live frame, and it
is on the answer as `disturbed` — it is overwritten when the restarted call
returns for real, and until then it is what the caller holds

the exit jump binds the forced-out frame's unbound locals to `None`, like any
other jump, and that is `bound_to_none`. it is reported even though the frame is
about to die, because the frame is live at the moment the answer is made and a
client reading its locals then reads these

## the half that cannot be decided in advance

whether cpython accepts a move **to** the call line from wherever the caller got
to. everything else is read off bytecode first; this is cpython's answer and it
gives it at the time

so it is reported rather than swallowed. the thread is held where the refusal
happened, with reason `restart_abandoned`, and its `why` says what became of the
line. other ways to reach it are an exception leaving the caller before it
reaches a line, the rewind landing somewhere other than the line it asked for,
and the four in [what the line calls](#what-the-line-calls-asked-twice-and-then-watched)
— `Abandoned` is `non_exhaustive`, and this is not a closed set. no sentence is
added around `why` by either front end: whether the call was made again, made to
something else or not made at all differs between them, and one fixed sentence
said the call was **not** made again on stops where it was

no ordinary shape reaches a refusal there. every block shape was measured on
3.13, 3.14 and 3.14t — a call in a `for` body, a `while` body, a `try`, a
`try/finally`, a `with`, an `if`, a nested `for`, and each of those as the
**last** statement of its block — and cpython accepted the rewind in all of
them, including from a loop header back into its body

## a restart something else holds the thread during

the client was told the restart was arranged. if a breakpoint, an exception, a
pause or a fork holds the thread before the restart is done, it is taken off
there — the client may step, jump or ask for another restart at that stop, and
an operation left armed under any of them would be carried out against a
program it no longer describes. **the stop that took it off says so**:
`taken_off` on `bpd_core::Stop`, naming the stop that arranged it, the frame,
and what the program does instead, which is not the same at every point:

| how far it had got                         | `midway`        | what the program does instead                                                                |
| ------------------------------------------ | --------------- | -------------------------------------------------------------------------------------------- |
| a retry's exception had not been discarded | `propagating`   | the exception goes on, and the caller's handler runs as written                              |
| the frame had been made to return          | `returned`      | the caller goes on from the call with the value the forced return loaded, and is not rewound |
| the caller had been moved back to the call | `calling_again` | the call is made again, and runs on without the stop at its first line                       |

DAP carries it as a console line sent **before** the `stopped` event, because
`stopped` has no field for it and a client reading the stack on that event has to
have been told already. MCP carries it on the stop as `taken_off`, with the
sentence as its `note`. it is a field on the stop rather than a `Told` of its
own, because it is a fact about why that stop's thread is not doing what it was
told it would — and a report sent beside the stop is one a client can read in
the wrong order

what reaches the first two is ordinary. a forced return frees the frame's
locals, so a `__del__` with a breakpoint in it holds the thread while the frame
has returned and its caller is not yet rewound —
`a_rewind_a_breakpoint_holds_before_it_is_done_is_taken_off_and_the_stop_says_so`.
a retry's is any `finally` — see
[restarts at an exception stop](restarts.md#something-else-holding-the-thread-on-the-way).
both failed before the field existed: the stop carried nothing, and the
client was left waiting for a `restarted` stop that was never coming

an unwind is not in the table. its frames are written before the thread is let go
and nothing of the program runs until the last of them has landed, so there is
nothing for a stop to be made in —
`an_unwind_cannot_be_held_on_its_way_and_so_is_never_taken_off`

`calling_again` has no test that reaches it. between the rewind and the fresh
frame's first line the caller runs the prefix of its line, which was checked to
be loads, and the frame runs its `RESUME` — so the only program code that can
run there is what the interpreter's eval breaker runs at that `RESUME`: a signal
handler, or a finaliser the garbage collector reaches. both are real and neither
is something a test can place on one instruction

a **stopped world** does not take it off. parking is not a stop of the parked
thread's: nothing is asked of a parked thread, and it goes on from the same line
when the world is let go, so what it was carrying out is still true of it

## the caller's move, and its unbound locals

the rewind moves the caller back to the call, and that move is an assignment to
`f_lineno` like any other: cpython binds every unbound local of the caller to
`None` and warns about it into the program's stderr. it used to be left that
way, so a caller's local assigned after the call read `None` rather than raising
`UnboundLocalError` when the line ran again, and the program's own
`warnings.showwarning` was handed `assigning None to 1 unbound local` about a
move it never made — measured, and
`a_rewind_leaves_the_callers_unbound_locals_unbound` failed on both. the line runs
again from its start and was checked against those names as the program left
them, so they are bound first, which keeps cpython quiet, and emptied again
after the move through the calibrated layout — the same move a
[retry](restarts.md#the-two-things-the-move-does-besides-moving-put-back) makes.
`bound_to_none` in the answer is about the **restarted** frame's own move to its
exit, which is reported rather than undone: that frame is about to return, and
the names are gone with it

## stepping and breakpoints across a jump

these are about **set next statement**. a restart resumes the thread itself, so
nothing else can be armed on it while one is in flight, and the line the rewind is
made on does not run at all — a breakpoint there is not passed over, it is a
breakpoint on a line the program did not execute

the line the caller is rewound **to** does run, and a breakpoint on it is passed over
until the call is made. the interpreter does not announce the instruction a move lands
on, but it can announce that line again on the way: when it is the line the caller
starts on, since the caller is then sent to its `RESUME` with the line still ahead of
it, and when the call is split over source lines, since the `CALL` comes back to the
line it began on. the lines of the forced exit are the same case, where a `return (` is
split and the `RETURN_VALUE` comes back to it. a stop on any of them would take the
restart off, and the answer has already named the breakpoint in `unannounced`, so it is
passed over and is not counted as a hit. a breakpoint on another line of a split call is
on a line the program reaches: it fires, and the stop says what it took off.
`a_breakpoint_on_the_line_a_rewind_goes_to_is_passed_over_however_it_is_announced`
and `a_breakpoint_on_a_split_return_does_not_take_the_restart_off_on_the_way_out` hold
it for a rewind, and
`a_breakpoint_on_the_line_a_retry_goes_back_to_is_passed_over_when_the_call_is_split`
for a [retry](restarts.md)

- a **step** cannot be armed while a jump is being made: the thread is either
    held, and can be moved, or stepping, and is not held. a step asked for after
    a move is armed from where the frame is **now**, so it executes the
    destination and lands on the line after it —
    `a_step_after_a_jump_runs_the_destination_and_lands_on_the_line_after_it`
- a **breakpoint on a line the jump skipped** does not fire, because the line was
    not executed. that is what was asked for
- a **breakpoint on a line the jump goes back over** fires normally when the line
    runs again
- a **breakpoint on the destination** is the one exception, described above: the
    instruction the frame lands on is not announced, and the answer says so

## what cpython refuses, in its own words

a refusal is cpython's and is passed through with its reason intact rather than
being rewritten into something vaguer or caught into a `false`:

| what was asked                 | what comes back                                         |
| ------------------------------ | ------------------------------------------------------- |
| into the body of a `for`       | `can't jump into the body of a for loop`                |
| a line outside the code object | `line 1 comes before the current code block`            |
| from the entry stop            | `can't jump from the 'call' trace event of a new frame` |
| from an exception stop         | `can only jump from a 'line' trace event`               |

the last two are worth stating, because they are stops `bpd` produces routinely:
the entry stop is reported from `PY_START`, a step out lands in an
`INSTRUCTION`, and a raised or uncaught exception is reported from `RAISE` or
`PY_UNWIND`, and cpython permits a move from none of them. it asks about the
**thread**, so no frame of such a stop moves, and a restart asked there is
refused by `bpd` before anything is tried, naming the event and cpython's
sentence. at an exception stop a frame can instead be **retried** through its
caller — see [restarts at an exception stop](restarts.md)

## reaching it

|                    | DAP                        | MCP                  |
| ------------------ | -------------------------- | -------------------- |
| set next statement | `gotoTargets`, then `goto` | `set_next_statement` |
| restart frame      | `restartFrame`             | `restart_frame`      |

DAP's `goto` carries a **target id** rather than a line, and `gotoTargets` is
where one comes from. that round trip is the protocol's mechanics rather than a
capability of the core, and it earns its keep: a target is minted only when the
location the client asked about is in the file a held thread is **executing**. a
line number means nothing without its file, and cpython would take the same
number against whatever file the frame happens to be running

offering a target is not a claim that the move will happen — whether a line can
be reached from where the frame is is answered when the move is made, by cpython or by
[bpd where cpython would take a move it should not](#where-a-generator-is-made), and
the target's label says so

**`goto`** is answered and then followed by a `stopped` event with reason
`goto`, because the thread was never resumed and the client has to re-read the
stack to see where it is. that event repeats what the stop was announced with
about the other threads rather than recomputing it: nothing about them changed,
and a second event saying otherwise would contradict the first

**`restartFrame`** is answered and then followed by a `stopped` event with
reason `restart`, which is DAP's own name for exactly this — but *when* it goes
out is the tag's to say, and getting that wrong is a client left pointing at a
line the frame has already left:

| what the restart did       | when the `stopped` event goes out                                                                                       |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| reset where it stood       | straight after the response — this is a `goto` in every way that matters, the thread never moved and only the frame did |
| rewound through the caller | when the restarted call lands, because the thread was let go                                                            |
| unwound the frames above   | when the reset lands, for the same reason                                                                               |
| refused                    | never — it is an error response, and nothing moved                                                                      |

sending one from the adapter for either of the two that let the thread go would
have the client read a stack while the program ran past it. a rewind cpython
refused arrives as a stop too, deliberately **not** with reason `restart`: a
client that rendered it as one would say a frame is running again when it
returned and did not come back

what neither protocol has a field for is what really runs again. DAP gets it on
the console and, for a client that asked, as a `bpd/restarting` event; MCP gets it
in the answer's `notes`. both are written from the same values in the same place,
so neither can drift from the other

## which frames are offered a restart

every python frame of a stack carries whether restart frame would take it up —
`restartable` on `bpd_core::FrameKind::Python`, sent to DAP as `canRestart` and
to MCP as `restartable`. DAP reads a frame that says nothing as one that **can**
be restarted, and intellij greys its reset frame action out only on an explicit
`false`, so before this every frame of every stack was offered, and taking the
offer up on a frame bpd was never going to restart was a refusal. a template
frame is always `false`

which rule decides it is the stop's: at a stop held in an event cpython moves
nothing from, every frame is `false`, and at an exception stop a frame is
offered exactly when it can be [retried](restarts.md#retry). at a line it is
decided by `decide` in `crates/bpd_agent/src/frames.rs`, which is the
function restart frame itself decides with, asked as `again: either` would ask
it — so the two cannot drift. `false` is said only where the restart would
certainly refuse. what nothing can decide in advance is whether cpython accepts
the move to an exit, and a frame where that is the open question is offered: a
restart is never hidden from someone it would have worked for. a frame whose
analysis raised — a program that has put `None` in `sys.modules["dis"]` — is
offered too, and the restart says why it cannot be done.
`every_frame_of_a_stack_is_restartable_exactly_when_the_restart_takes_it_up` asks
the restart of every frame of two stacks, each on a run of its own, and requires
the two answers to agree

the frames above the one at depth `n` are asked about once, as the walk down the
stack passes them, rather than once per frame below — and once one of them
cannot be forced out, nothing below it is read at all, because nothing below it
can be reached

### what it costs a stop

it reads every frame's bytecode at every stack bpd describes, which a restart
alone never did. so `dis` is imported into the debuggee at the first stack
rather than at the first restart — 13 modules on 3.13 and 15 on 3.14, about
2 ms, once — and `WHAT_READING_THE_BYTECODE_COSTS` says so. the import
is held under the same suppression a restart holds, so no breakpoint fires
inside it

the instructions of a code object are read **once** and kept, under a weak
reference to the code object, for as long as it lives: `dis` is slow, and
re-reading them at every stop is what made this expensive. measured on 3.14 with
a debug agent, against the same build answering nothing, at a stop whose stack
is 65 frames with every frame needing to be read — sixty of recursion under a
function of 1500 statements:

|                                            | nothing decided | read every time | kept   |
| ------------------------------------------ | --------------- | --------------- | ------ |
| a stack, asked again at the same stop      | 0.7 ms          | 121 ms          | 2.7 ms |
| the first stack of the next stop           | —               | —               | 2.8 ms |
| a 77-frame stack through `json` and `copy` | 0.8 ms          | 1.9 ms          | 0.9 ms |

the first stack that meets a code object pays for reading it: 27 ms for the
1500-statement function, once — the stack the table's first row comes from took
28 ms the first time it was asked for. the line table is **not** kept, because
bpd swaps a code object's `co_linetable` for the length of a forced exit and a
reading taken in that window would be kept wrong; only what is a function of the
instructions is. and a frame read for its own exit no longer reads its unbound
locals, which are bound by the move and never consulted there — one lookup
through the locals proxy per local, each searching the names, was 5 ms of that
function's answer
