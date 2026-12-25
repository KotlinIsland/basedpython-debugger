# stepping, pausing, and exceptions

**a step steps one thread.** every other thread in the program keeps running
while it happens, which is the same model a stop has — see [threads](threads.md)

this page is about the three ways execution is controlled from a stop — step
over, step in, step out — plus the pause that reaches a program with nothing
held, and the two exception breakpoints. none of it has a command line surface
yet: it reaches a user through the adapters, which are not built

## a step follows a frame, not a code object

the thing a step is "in" is a **frame**, and a code object is not one. that
distinction is the whole of the correctness here, because every way of getting
it wrong looks right in a test that calls a function once:

| what re-enters a code object                    | what a step following the code object does                  |
| ----------------------------------------------- | ----------------------------------------------------------- |
| a recursive call                                | lands one level down, in a frame the user never asked about |
| a second generator built from the same function | lands in the other generator                                |
| a coroutine awaited from two places             | lands in the wrong one                                      |

so a step holds the frame object itself and compares identity. it holds a
**strong** reference to it, which is load bearing rather than tidy: cpython
hands the address of a frame it has freed straight back to the next one.
`the_interpreter_hands_a_freed_frames_address_to_the_next_one` measures exactly
that — two coroutines awaited one after another from the same function get the
same `id()` — so a step comparing addresses would read the second as the first
and be confidently wrong

## what leaves a frame, and what does not

`PY_RETURN` and `PY_UNWIND` **finish** a frame. `PY_YIELD` does not: it hands
control away, and the frame is resumed later still holding its locals and still
being where the step is

that is a decision, and it is the one that makes stepping through modern python
bearable:

- a step over an `await` lands on the **next line of the same coroutine**, not
    somewhere inside the event loop
- a step over a `yield` lands on the next line of the **same generator**, not in
    whatever consumed it
- a step out of a generator runs it to its **end**, because a generator that has
    yielded is not a generator that has returned

`a_step_over_a_yield_lands_on_the_next_line_of_the_same_generator` is the
acceptance, and it does not take the agent's word for which generator it landed
in: a second generator of the same function runs both of its first lines while
the first is suspended, and the test reads `tag` out of the frame it landed in

## where a finished frame puts the step

when a frame really is finished, the step moves to its caller. **where** in the
caller depends on how the frame ended, and the two ways are genuinely different
events rather than one wearing two names

a **return** hands control straight back to the caller, at the instruction after
the call. that is where the step lands, and it is reported at the caller's
current line — the line the call was written on. so stepping out of `helper` in
`doubled = helper(4)` stops on that line with `doubled` not yet bound, which is
the only moment the value the call returned can be looked at

an **unwind** does not hand control back. the caller is still propagating, and
where it comes to rest is the first line of whichever handler catches — a line,
and not one that can be worked out from the frame being left. so a return lands
on the next instruction and an unwind on the next line, and
`a_step_over_a_call_that_raises_lands_where_the_caller_catches_it` is the
acceptance for the second

### why the return case cannot wait for a line

cpython covers the call, the pop of its result and — when the call is the
caller's last statement — the caller's own return with **one** line table entry.
returning into `main` here produces no further line event in it at all:

```py
def f():
    print(1)


def main():
    f()
```

so a step out that waited for the caller's next line was waiting for something
that would never arrive. it followed `main` out too, and `<module>` after it,
and the program ran to completion — the one outcome a step must never produce,
because the state it was asked to show is gone and cannot be got back. it is
`a_step_out_lands_in_the_caller_when_the_call_was_its_last_statement`, which
makes three step outs through three tail-position frames and requires all three
to land

the landing therefore comes from an `INSTRUCTION` event on the caller. that is
the most expensive event `sys.monitoring` has — every instruction of the code
object, on every thread running it — so it is armed **at the return** and taken
off by the landing itself, a window one instruction wide

this is the shape a user meets first, because it does not need a step out to
reach it: `print(1)` is a builtin with no frame to enter, so a step **in** on it
is a step over, and the frame then ends. `a_step_in_on_a_builtin_at_the_end_of_a_frame_lands_where_the_call_was_made`
and `a_step_over_the_last_line_of_a_frame_lands_where_the_call_was_made` are the
same landing reached by the other two kinds

when there is no caller `bpd` would report — the frame above the program's own
module is the `-c` the interpreter was entered through — the step has nowhere to
land. it is **given up**, and what the program does next is what the client is
told: `a_step_out_of_the_outermost_frame_lets_the_program_finish` gets
`Exited`, not a stop that never came

### a return asked for from the line it is on

a step out is armed while the thread is held inside the `LINE` event of the line
it is on, and that line is often the one that returns. cpython swaps the first
instruction of a line for `INSTRUMENTED_LINE` and keeps the one it replaced
beside it, and when the event is over it runs the one it **kept**. taking `LINE`
off a code object leaves that copy as it was, and `PY_RETURN` asked for
afterwards is written over the instruction rather than the copy. so the return
runs uninstrumented and nobody is told of it

the stop that a step makes takes the step's events off, and the step out then
asks for `PY_RETURN` alone — exactly those two calls. it takes a line whose first
instruction is its return. on 3.13 that is every `return 1`, and a `pass` that
ends a function, because `RETURN_CONST` is one instruction. 3.14 removed it, and
there it is a `return (` with its value on the next line. the step then never
landed, and the program ran to completion

so a return is never asked for on its own: `events::watch_locally` asks for
`LINE` with it first, which makes the copy again from what is instrumented now,
and then takes `LINE` off. what is asked for only grows and then loses a line
nobody wanted, so no other thread can miss an event in between.
`a_step_out_from_the_line_the_frame_returns_on_lands_whatever_it_returns` has a
function of each shape

## line 0 is not a line, and a step goes through it

no file has a line 0. the interpreter reports one for an instruction its line
table gives no line, and `by run`'s runner does it on purpose: it compiles each
staged module as its `.by` and gives every line the transpiler wrote on its own
line 0 of the `.by`. measured against `by` 3df22464: a step into
`origin = Point(0.0, 0.0)` landed on `_LazyFrom.__getattr__ main.by:0`,
`_lazy_from_value main.by:0` and `_LazyFrom.__getattr__ main.by:0` again before
it reached the dataclass `__init__` the line called

**since `by` f566374c the runtime's helpers are not there any more.** a `by run`
tree writes them to `_by_runtime.py`, at real lines, and the modules import
them; measured on the same 400-step crawl, no landing and no frame is at line 0.
they are `by`'s code rather than the program's, and the map names them in
`BY_CODE`, which is what [just my code](#just-my-code) counts as a library's —
so with it on a step goes through them, and with it off it lands in
`_by_runtime.py` at the helper's own line. what `by` still gives line 0 is a
helper pasted into a `by repl` input, and the rule below is for that and for any
other code whose table gives an instruction no line

so a step never lands at line 0, and goes through code that has none the way
gdb's `step` goes through a function without line information:

- a frame a step takes up at no line — entered, or returned into — is one it
    **passes through**. cpython may offer it no line event at all, so this is
    decided as the step takes the frame up rather than at a line that may never
    come
- a step in that is passing through still enters the next frame that is called,
    so a step into a call through a helper lands in the function the helper
    calls
- a step in that comes back out of a frame it passed through, having entered
    nothing, is still a step in from where it started. it goes on to the next
    line, or into the next call, and not back onto the line it was asked about —
    re-arming a frame part way through a line can offer that line again, and it
    is not a landing
- a step out or over keeps its own landing: back through the helper to the
    instruction after the call that was made from a line

the launcher's code is passed through the same way — see
[launching](launching.md#a-launcher-is-a-script-whose-frames-are-not-the-programs) —
and so is a pause, which waits for a line that is one

a frame at no line is still **reported** where it is, because the frames on
either side of it are the program's. what it is not given is a line: DAP gets
the file's name and no path, so an editor does not open the file at its top,
with `origin` saying why, and MCP gets `line: null` with the same sentence as
`no_line`. it is `bpd_core::NO_LINE`, written once

## smart step into

`Request::StepInTargets` answers the calls a held frame's line is still to make:
every `CALL`, `CALL_KW` and `CALL_FUNCTION_EX` of the line at or after where the
frame is, in the order the line makes them, each named by what it calls as the
source spells it — the call's position spans the whole call expression, and
what is called is that span up to its argument list. a step in with a `target`
then goes into **that** call: a frame entered while it waits is a landing only
when its caller is the held frame stopped at that call's offset, so every other
call of the line — and whatever it calls — runs through. once the call's frame
is entered the step is an ordinary step in, which is what goes through a library
or the launcher on the way. a call into a builtin enters no python frame, and
the step lands where a step over would. a call the line never makes — the right
of an `or` whose left was true — leaves the target with the frame: once the
step follows another frame it is a step in from there, because that frame's
code has other calls at that offset

what is offered is held to what the step can do:

- only the **executing** frame has calls to offer. a deeper frame is suspended
    in a call it already made, and its calls are refused by name
    (`Refusal::NotTheSteppedFrame`) rather than offered as targets no step can
    reach
- a target is checked against the calls the line makes **before** the thread is
    let go, and one that is not among them is refused with the offsets that are
    (`Error::NoSuchStepTarget`). the thread stays held where it was
- a label is the source's text at the call's columns, so the source is proved
    the way a frame's [source](breakpoints.md) is — compiled, and the frame's
    own code object found in what comes out; a `.by` checked against its digest
    too. a file edited since it was compiled has other text at those columns,
    and its calls are refused (`Refusal::CallsUnnamed`) with what failed the
    proof. the label is cut at the bracket the call ends in, read the way the
    tokenizer reads it: `print("(")` is `print`
- columns are **utf-16 code units counting from one**, DAP's unit for a column,
    and only for a call on one line. `naïve = compute(x)` puts `compute` at 9,
    where its byte offset would have said 10

a module `by run` compiled as its `.by` is named in the `.by`'s own words. the
map carries `COLUMNS` — which byte columns of each generated line are text the
`.by` spells — and the runner gives each location the author's columns, a
qualifier like `_by_lazy.` left out, or the `.by` line with no columns for code
the transpiler wrote. so the frame's own positions are read, the label is the
`.by` text, the target carries `.by` columns, and a call with no columns is the
transpiler's and is not offered. measured on `byproj`:

| line                                     | offered                   |
| ---------------------------------------- | ------------------------- |
| `origin = Point(0.0, 0.0)`               | `Point`, columns 14–29    |
| `labels = [classify(s) for s in shapes]` | `classify`, columns 15–26 |

the generated python behind those lines calls `_by_lazy.Point`, `_soundness_iter`
and `_by_lazy.classify`: the first and last are the author's names read through
the lazy-import holder, and `_soundness_iter` is a call the author never wrote

DAP: `supportsStepInTargetsRequest`, `stepInTargets` answering `{id, label,
line, column?, endColumn?}`, and `stepIn` with `targetId`. MCP: `step_in_targets`
answering `{offset, label, line, columns}`, and `step_in` with `target`

## comprehensions are not something to step into

since cpython 3.12 and PEP 709, list, dict and set comprehensions are **inlined**
into the function that contains them. there is no code object to step into and
no `<listcomp>` frame to land in, so stepping through one walks the enclosing
function's own lines. generator expressions and lambdas still have code objects
of their own

## what it costs

| step | what is armed                                                          |
| ---- | ---------------------------------------------------------------------- |
| over | `LINE` and `PY_RETURN` on the code object of the frame, locally        |
| in   | the above, plus `PY_START`, `PY_RESUME` and `PY_THROW` for the program |
| out  | `PY_RETURN` on the code object of the frame, locally                   |

plus `PY_UNWIND` for the program, for all three

two of those are not where the architecture doc said they would be, and the
reason is measured rather than assumed:

- **`PY_UNWIND` cannot be a local event.** `set_local_events` refuses it, along
    with `RAISE`, `RERAISE`, `EXCEPTION_HANDLED` and `PY_THROW`. so a step that
    needs to know its frame was left by an exception arms it for the whole
    program
- **`PY_START` is global because that is the only way it exists.** there is no
    local event for "some frame, somewhere, was entered", which is exactly what
    a step in is waiting for

### a step restarts the process's events

arming a step calls `sys.monitoring.restart_events()`

a line of the frame being stepped in may have run before and returned `DISABLE`,
which is precisely what a breakpoint in that function makes happen: the lines
around it disable themselves on the first pass. PEP 669 has no per-location
undo, so a step that did not restart everything would silently not be offered
the line it was waiting for and would land somewhere else —
`a_step_is_offered_a_line_an_earlier_pass_disabled` fails with `Exited` when the
restart is taken out, because the step never lands at all

there **is** a cheaper instrument and it is deliberately not used. taking a code
object's local events to zero and setting them again re-enables every location
in it, which `clearing_a_code_objects_local_events_undoes_its_disables` measures
in a bare interpreter. on a free-threaded build another thread can execute that
code object between the two calls and miss a breakpoint, and a missed breakpoint
is not a price this project pays for a faster step

a step that begins to wait for a frame to be **entered** part way through
restarts them again. nothing waited for one until then, so every function called
on the way answered `DISABLE` for its start. a step out through a library is the
one that does it: it lands in the program's code that the library calls next, and
that may be a function the program called while the step was still leaving it —
`with_just_my_code_a_step_out_lands_in_a_callback_the_program_called_on_the_way`.
a restart waits for its fresh frame the same way, once the caller is rewound, and
a finaliser may have called the same function before that —
`a_rewind_lands_in_a_function_that_was_called_while_its_frame_was_forced_out`.
both go through `armed::wait_for_a_frame`

### nothing disables a line while anything is stepping

`DISABLE` is **process wide**. a line reported on one thread and disabled there
is a line a step being made on another thread would never be offered again, so
while any step is armed anywhere the line callback stops answering `DISABLE` at
all. `a_step_is_offered_a_line_another_thread_would_have_disabled` holds a step
open — the call it steps over waits for a file — while a second thread runs the
same function throughout, and requires the step to land where it said

the same rule applies to `PY_START` while a step in is in flight, for the same
reason: a code object the interpreter has been told never to report again is one
a step in would never be offered, and a step in that was never offered the frame
it entered behaves exactly like a step over.
`a_step_in_enters_a_function_another_thread_called_while_it_was_on_its_way` waits for
the other thread in the arguments of the call that is stepped into

and to the `PY_START` of any code object a step is waiting for a line of, whichever
kind of step it is, because the line a frame starts on is reported only while its start
is instrumented — see [breakpoints](breakpoints.md#a-line-the-frame-starts-on). only
that code object, so a step over a long call does not pay for the start of every
function the call runs

## a breakpoint wins over a step

a breakpoint reached while a step is in flight reports itself as a breakpoint
and the step is taken off. the thread is held exactly where the step was going
to put it, so nothing is lost, and a breakpoint reported as a step landing would
be a breakpoint the client never saw fire

## pausing

`pause` is the one request that exists to hold a thread of a program with
**nothing held** — what is about the process is answered while it runs, see
[threads](threads.md) — and it is the one that cannot say in advance which
thread it will get

nothing in cpython suspends a thread. what there is, is an event: `LINE` armed
for the whole program, plus `restart_events()`, so that a thread going round a
loop inside a code object whose lines are already disabled is reachable at all.
the first thread to arrive is held as an ordinary stop, with frames and scopes
and everything else, and the pause disarms itself as it is taken

which thread that turns out to be belongs to the operating system, so the
acknowledgement says which threads were **running python** when the pause was
armed. an empty list is the useful answer: every thread is parked in a C call,
where no monitoring event exists, and nothing is going to arrive until one of
them comes back

the arming happens on a rust thread of the agent's own. the connection's reader
must not do it — taking the GIL there would stop it routing anything else for as
long as some thread holds the GIL in a C call, and a resume that could not be
delivered is the debugger hanging

## exception breakpoints

two settings, and they answer different questions because cpython only lets them
be different questions

### raised

stop where an exception is raised, caught or not. the frame that raised it is
the one held, so the stack is the whole of the program at the moment it went
wrong

**cpython raises the event again in every frame the exception propagates into**,
with the same exception object, as it looks for a handler. one `raise` two calls
deep produces three `RAISE` events, which
`the_interpreter_raises_an_exception_event_in_every_frame_it_passes_through`
measures in a bare interpreter. what `bpd` reports is where the exception is
**raised**, so one `raise` is one stop

the same object can be raised more than once. a program that keeps an exception
and raises it in a loop raises it every time round, and a debugger that
remembered the object rather than the raise would report the first and miss the
rest — `a_raise_statement_raising_an_object_the_thread_has_raised_before_is_a_new_raise`
is that program. so the event is read together with the instruction it names:
the object a thread was last stopped for arriving at a `RAISE_VARARGS` is a
`raise` statement and a new stop, and arriving anywhere else is the exception
propagating into the call that ran the frame it came out of. a bare `raise` is a
`RERAISE` event, which is not an exception being raised and is not listened for.
the opcode number is read from the interpreter the agent is built for, in the
agent's build script, rather than imported from `dis` inside the program

the exception a thread last reported is held by a strong reference for as long
as it is the last one. a pointer would be cheaper and wrong, for the same reason
a step does not compare frame addresses

what that cannot tell apart, stated rather than discovered: **C code raising a
kept object again**. asyncio's task is written in C — it keeps what a coroutine
raised and raises the same object into the coroutine awaiting it, and that
arrival is one `RAISE` event at the `await`, with no `raise` statement to point
at. it is reported as the exception propagating, which is to say not reported
again. `an_object_c_code_raises_again_is_reported_as_the_same_exception_propagating`
pins it

### just my code

measured in the IDE: "on raise" stopped six times inside
`<frozen importlib._bootstrap>` and `zipimport` before any line of the program
had run, and under `by run` forty times before its first import was done —
every `KeyError` the import system raises at itself and catches. what made it
usable for a person is what debugpy calls `justMyCode`, and it is a session
setting here (`Request::JustMyCode`), on by default in DAP as it is in debugpy
and off for an agent unless it asks

with it on, a raise in a library's code is not a stop where it was raised. it is
a stop where it first **arrives** in the program's own code — cpython raises the
event again in that frame, and the library's raise is left unrecorded so that
event is the new one — and one a library catches never arrives at all. a step in
goes through a library's code the way it goes through code at no line, landing
in the first function of the program's the library calls, and a step over or out
that comes back into a library's code lands in whichever function of the
program's comes first, which may be a callback rather than the caller

a library is the interpreter's answer, read in the debuggee without importing
anything: a `co_filename` that is not a file (a frozen module, `<string>`), or a
file under the directory `os` was loaded from or a site-packages directory
`site` reports. in a basedpython build it is also every file the map names in
`BY_CODE` — `by`'s runner, runtime, plugins and the map itself — compared by
the filesystem's identity, because the map spells them `/var/folders/…` where
the interpreter compiles `/private/var/folders/…`. the answer names the
directories and those files, and MCP hands them to the agent that asked

DAP does not say them. from c7d5cb3 it did, once in every session with the
filter on — the default — and that line was above every program's output,
because the console it goes on is the program's: the intellij platform prints
every `output` category into it, `telemetry` included, and vs code's debug
console is where bpd's capture of the program's stdout lands too. debugpy says
nothing about the filter when a session starts — only, once, that a step in
skipped a frame because of it — and a client's settings page already shows it.
what DAP does say is the filter **not** taking,
`` the debuggee did not take `justMyCode` `` on the console, because then the
client's setting is not true

the one code that is not a file and is the program's is a `-c` command: cpython
compiles it under `<string>`, the name `dataclasses` gives the methods it writes
too. bpd compiles the command itself, so it knows that code **by identity**, the
way it knows a launcher's, and it is the program's whatever its name says. what
a frozen dataclass's `__setattr__` raises stops where it arrives in the command,
and the command's own raise stops where it is

### a rule per class

PyCharm's exception breakpoint is a class, "on raise", "on termination" and
"ignore library files", and the two filters cannot say any of that. so
`Request::SetExceptionBreakpoints` carries `bpd_core::ExceptionClass` rules
beside them, and a rule decides for its class **in place of** the filters:

- the class is matched against the exception's whole method resolution order,
    so a rule for `LookupError` decides for a `KeyError` — `except LookupError:`'s
    rule — and when more than one matches, the nearest class's decides, so a
    `KeyError` rule overrides a `LookupError` one
- a rule with neither `raised` nor `uncaught` leaves its class out of a filter
    that is on, which is how a program that raises and catches `StopIteration`
    all day stays debuggable with "raised" on
- `libraries` off is "ignore library files": a library raising one is not a stop
    there, and the stop is where it first arrives in the program's own code, by
    the same mechanism just-my-code uses. it is the rule's own, whatever the
    session's just-my-code is; an exception no rule names takes the filter's,
    which is just-my-code

DAP carries rules two ways. as `exceptionOptions`: the last segment of an
option's path is the class (vs code writes `Python Exceptions` above it),
`always` stops at the raise, `unhandled` where it leaves the program, and
`never` at neither. `userUnhandled` is refused by name, because bpd stops where
an exception leaves the program and not where it leaves the program's code. an
option has no field for one class's library choice, and `breakpointModes`
attach to filters rather than options, so an option ignores library files
exactly when `justMyCode` is on. and as rules of their own, `exceptionClasses`
in the launch and `bpd/setExceptionClasses` after it, which carry `libraries`
and which no IDE's DAP layer sends — each way in replaces only its own half, and
where both name a class the rule decides. [DAP](dap.md#and-a-rule-per-class-has-a-way-in-of-its-own)
has the whole of it. MCP carries `libraries` on each rule of
`set_exception_breakpoints`

### what a rule's name finds

a rule decides for a class **by the name the class gives itself** — its
`__module__` and `__qualname__`, read through `type`'s own descriptors so a
metaclass is not asked — so a rule is armed whatever its name turns out to be.
what can be known when it is set is whether the program already has that class,
and every answer says, per rule:

| found              | what it means                                                                                                                                |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `class`            | an exception class of the program's, which gives itself this name                                                                            |
| `unresolved`       | nothing imported now has the name: the module is not imported yet, or the class is one no module holds. `why` says what was looked in        |
| `not_an_exception` | the name is something else — a function, a class not derived from `BaseException`                                                            |
| `renamed`          | an alias, like `os.error` for `OSError`: `named` is what the class calls itself, and the rule needs that name, because it never decides here |

it is read out of `sys.modules` and the namespaces under it, every split of the
name into a module and a qualified name tried with the longest module first, so
`json.decoder.JSONDecodeError` is found in `json.decoder` and
`__main__.Outer.Inner` through `Outer`'s own namespace. nothing is imported to
answer, because importing a module to check a name is running the program's code
for it, and no `__getattr__` of the program's is run.
`what_a_rules_name_finds_is_read_off_the_program_without_importing_or_running_anything`
in `crates/bpd_engine/tests/libraries.rs` checks each answer and that a module
it did not find is still not imported

### uncaught

whether an exception will be caught is decided by what happens **after** it is
raised. a debugger that answered at the raise would be scanning exception tables
and predicting, and a wrong prediction here says "nothing will catch this" about
something a library catches a frame later

so it is answered where it is known: at the `PY_UNWIND` that takes the exception
out of a frame with no caller `bpd` would report. the cost of knowing rather than
guessing is that the frames it came through have already been popped — what is
left of them is the exception's own traceback, which is what the stop carries

`an_exception_caught_inside_a_library_is_not_an_uncaught_one` is the acceptance:
a `KeyError` raised and caught inside a library produces no stop, and the
`ValueError` that escapes `__main__` does

two things it does not claim:

- **an exception that escapes a `threading.Thread`'s target is not uncaught.**
    `threading` catches it in `_bootstrap_inner` and hands it to
    `threading.excepthook`, so it never unwinds out of the thread's outermost
    frame and there is no moment at which it is leaving the program.
    `an_exception_a_worker_thread_lets_escape_is_caught_by_threading_itself`
    measures that in a bare interpreter, so the limit is pinned rather than
    papered over. `raised` is what sees it
- **`SystemExit` is an exception and is reported as one.** `sys.exit()` raises,
    and it leaves the program. there is no list of types this quietly skips,
    because a debugger with a list of exceptions it does not mention is a
    debugger that is silent about the one you are looking for

the agent's own `SystemExit` — the one it raises out of its bootstrap frame to
report an exception the program did not catch — is **not** reported, because
that would be `bpd` stopping the program for a decision `bpd` had just made. it
is excluded as a frame in its own right rather than as a caller, which is the
same rule that keeps the bootstrap out of every stack

## how it is tested

`crates/bpd_engine/tests/stepping.rs` and
`crates/bpd_engine/tests/exceptions.rs`, against a real interpreter

nothing in either takes the agent's word for where the program got to. every
call a step might or might not enter writes a marker file as it goes, and each
landing is checked against which markers exist: a step over asserts the callee's
marker **is** there and a step in asserts it is **not**, which is the same claim
from both sides
