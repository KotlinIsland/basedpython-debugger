# restarts at an exception stop

a lisp or smalltalk debugger stopped at an error offers **restarts**: ways to go
on other than letting the error unwind — retry a frame, return a value from one,
use a value in place of the expression that failed. this page is what `bpd` can
make true of those on cpython, what it built, and what it refuses and why. the
mechanics restart frame shares with the rest are in
[set next statement, and restart frame](jumps.md)

the short of it: **a frame can be retried**, at roughly one call site in ten,
and nothing else on the list can be done honestly. what decides all of it is a
single rule of cpython's

## the rule: cpython asks the thread, not the frame

a restart through the caller is a move made by assigning `frame.f_lineno`, and
`frame_lineno_set_impl` decides whether to allow one by
`tstate->what_event` — the event the **thread** is in. a move is permitted from
`PY_RESUME`, `JUMP`, `BRANCH`, `LINE` and `PY_YIELD` and from nothing else.
measured from `sys.monitoring` callbacks on 3.13, 3.14, 3.14t and 3.15:

| event the thread is held in          | what cpython says                                       |
| ------------------------------------ | ------------------------------------------------------- |
| `PY_START` — the entry stop          | `can't jump from the 'call' trace event of a new frame` |
| `INSTRUCTION` — a step out's landing | `can only jump from a 'line' trace event`               |
| `PY_RETURN`                          | `can only jump from a 'line' trace event`               |
| `RAISE`, the raising frame           | `can only jump from a 'line' trace event`               |
| `RAISE`, a suspended frame below it  | `can only jump from a 'line' trace event`               |
| `PY_UNWIND`                          | `can only jump from a 'line' trace event`               |
| `EXCEPTION_HANDLED`                  | `can only jump from a 'line' trace event`               |
| no callback at all — a fork's stop   | `f_lineno can only be set in a trace function`          |

a reset [where the frame stands](jumps.md#it-is-written-not-asked-for) assigns
nothing and is under the same rule for a reason of its own: after a `LINE` callback
the interpreter goes on from where the frame says it is, and after a `PY_RETURN`, a
`RAISE` or a `PY_UNWIND` it finishes what it was doing whatever the frame says

so at an exception stop **no frame of the stack can be moved**, whichever is
asked about. before this, the stack offered `restartable: true` — DAP's
`canRestart` — on frames at the entry stop, at a step out's landing and at every
exception stop, and the restart then failed. that is the defect `restartable`
exists to remove, and it is gone: each callback that can hold a thread records
which event it is (`crates/bpd_agent/src/held.rs`), the stop reads it, and the
stack and the restart both decide by it

at a stop with nothing in flight the refusal is `Blocked::NotAtALine`, naming
the event and cpython's sentence. it is said **after** the frame's own reasons,
in the order every restart refusal keeps — a frame with two is told the one that
would still be true if the other were fixed, and stepping to a line fixes this
one

## retry

the exception stop cannot move anything, but the exception produces line events
on its way down. measured: **a frame gets a `LINE` event while an exception
passes through it exactly when it has a handler covering where it is** — a
`finally`, the `except` line before the match, the `with` line before
`__exit__`. a frame with neither gets a `RAISE` and a `PY_UNWIND` and nothing
else. in that line event the frame is the executing one, and a move is allowed

so retrying frame `f` is: let the exception go, let it propagate as the
program's own unwinding, and at the line event cpython delivers in the handler
of `f`'s caller — before the handler has run anything — move the caller back to
the line of the call. the exception is discarded by the move, the call is made
again, and the fresh frame lands as a `restarted` stop exactly as a
[rewind](jumps.md#what-a-restart-really-is) does

it is `restartFrame` / `restart_frame` asked at an exception stop with `again`
of `either` or `through_the_caller`, and the answer is `Restarted::Retrying`.
`in_place` is refused there with `NotAtALine`: running a frame again where it
stands is a move made while the thread is held

what this buys over a restart from a line is the **cleanup**. nothing is forced
to return, so no frame returns a value the program never computed. measured on
all four builds, against a callee with a `with` and a `try/finally` of its own:
both ran once for the call that raised and once again for the retried call, the
caller's own `with` stayed open across the retry and was exited once at the end,
and the caller's `except` body never ran. `retries.rs` asserts each of those on
what the program itself recorded

### what is decided before anything is let go

all of it off the bytecode and the frames, in `retryable` in
`crates/bpd_agent/src/frames.rs` — the same function the stack asks, so a frame
offered a retry is a frame the retry takes up:

1. the frame is not a generator, coroutine or async generator — `Suspendable`,
    for the reason it is refused everywhere
1. it has a caller that is not `bpd`'s bootstrap — `NoCaller`
1. it was **called by the caller directly** — `NotCalledDirectly`. `f_back`
    steps over native code, so a frame `sorted` called as its `key`, or an
    `__init__` the class call ran, has the caller as its `f_back` — and running
    the caller's line again runs the whole native call again, whose first fresh
    frame is a different call: the key of the first element rather than of the
    one that raised. the interpreter's own `previous` link says which: it is the
    caller's data on a direct call and a frame cpython pushed for the native call
    otherwise. the field is calibrated like the rest of
    [the frame's layout](jumps.md#why-the-layout-is-measured-rather-than-written-down),
    against a probe of one python function calling another, and a build it does
    not match is `LinkUnknown`
1. the caller is stopped at a call, on a line run that is not a copy — the same
    `NotEnteredByACall` and `CopiedLine` a rewind asks
1. only what **runs again** is checked. the call raised, so the rest of its line
    never ran and the retried call runs it once. what runs twice is the line from
    its start **up to** the call: a call that finished before it is
    `FinishedCallsBeforeIt`, an instruction off the allow list is
    `SomethingElseOnTheLine`, and the namespace checks are asked of that prefix.
    a `with` written on the call's own line is refused here — its `__enter__` is
    on the line
1. the line still calls the frame's function — `CalleeNotNamed` and
    `CallsSomethingElse`, read without running the program's code, and asked
    again at the move: see
    [what the line calls](jumps.md#what-the-line-calls-asked-twice-and-then-watched)
1. an exception-table entry covers the call — `NoHandlerAroundTheCall`
1. the handler reaches a line before it runs anything — `HandlerRunsBeforeItsLine`.
    the walk from the handler's first instruction to the first one on another
    line may pass only `PUSH_EXC_INFO`, stack shuffles and loads of a local or a
    constant. this predicts the instruction cpython delivers the line event at,
    and was measured against it in 16 shapes on all four builds with no
    disagreement. a call inside an `except` body meets it: the handler around it
    is the cleanup that ends the `except`, `POP_EXCEPT` on no line

how often a call has a handler around it with a line event before program code,
over each interpreter's stdlib minus its tests, every `CALL`, `CALL_KW` and
`CALL_FUNCTION_EX`:

|      | calls | covered by a handler | with a line event first |
| ---- | ----- | -------------------- | ----------------------- |
| 3.13 | 60023 | 9979 (16.6%)         | 5709 (9.5%)             |
| 3.14 | 63036 | 10699 (17.0%)        | 6100 (9.7%)             |
| 3.15 | 67179 | 11490 (17.1%)        | 6595 (9.8%)             |

that is the honest size of this feature: about one call site in ten. the rest
of the stack says `restartable: false` at an exception stop, and asking says why

### what is decided as it happens

each is a `restart_abandoned` stop naming which, and in each the program has
gone on exactly as it would have without a debugger:

| what happened                                                    | `why`                   | the thread is held                                                       |
| ---------------------------------------------------------------- | ----------------------- | ------------------------------------------------------------------------ |
| something on the way caught it, and the frame returned           | `caught`                | in the frame's `PY_RETURN`                                               |
| the frame was left by a different exception                      | `another_exception`     | in the frame's `PY_UNWIND`, with it in flight                            |
| cpython refused the move from the handler                        | `refused`               | at the handler's line, the exception in flight                           |
| the line event came somewhere the handler was not read to put it | `handler_elsewhere`     | at that line, the exception in flight                                    |
| the exception left the caller with no line event                 | `caller_left`           | in the caller's `PY_UNWIND`                                              |
| the move landed off the offset the line was read from            | `landed_elsewhere`      | where it landed                                                          |
| asked again at the move, the line no longer calls the function   | `no_longer_restartable` | at the handler's line, the exception in flight, the caller **not** moved |
| the second pass began another python frame at the call           | `called_something_else` | where that frame begins                                                  |
| the second pass raised in the caller before the frame was begun  | `call_raised`           | in the caller, with it in flight                                         |
| the second pass went past the call, or returned, beginning none  | `not_called_again`      | at the caller's next line, or its return                                 |

`refused` is reachable by ordinary code: a call inside a `for` inside a `try`
has its handler outside the loop, and cpython answers `can't jump into the body
of a for loop`. nothing decides that ahead of time — it needs cpython's own
stack marking — so the stack offers the frame and the retry is abandoned with
cpython's words, and the handler then runs as written. a different exception is
held rather than discarded because the retry was asked for against the one in
flight then, and discarding one nobody has seen would be deciding about it for
them. the last four rows are the line's callee changing after it was checked —
[what the line calls](jumps.md#what-the-line-calls-asked-twice-and-then-watched)
says how each is told apart. `caught`, `another_exception` and those four are
each reached by a test with an ordinary program. `handler_elsewhere`,
`caller_left` and `landed_elsewhere` are not reached by any program, and why is
specific to each:

- **`handler_elsewhere`.** once the exception has left the retried frame, the
    caller is suspended at nothing: cpython jumps it straight to the handler, and
    every instruction from there to the one the walk predicts is from the list the
    walk allows — `PUSH_EXC_INFO`, stack shuffles, loads of a local or a constant
    — none of which runs code, jumps or ends a line. so the first instruction of
    the caller that can deliver a `LINE` is the predicted one, and a line event
    anywhere else would mean an instruction ran that the walk did not read. the
    check is there for the walk being wrong about a shape, which is bpd's defect
    rather than the program's, and its sentence asks for the shape
- **`caller_left`.** a retry is offered only when a handler covers the call and
    reaches a line before running anything, so the exception arriving in the
    caller is followed by that line event. leaving the caller without one would
    need cpython to skip a line event its own line table and handler say it
    delivers
- **`landed_elsewhere`**, for the reason a rewind's is unreachable. cpython
    moves a frame only to a place whose operand stack is no deeper than where it
    is — measured: out of a `with` works, back into one answers `incompatible
    stacks` — and a line event is at a block boundary, so a range that starts
    in the middle of an expression is never chosen. what is left is the copies
    cpython makes of a `finally` body, and those are refused up front as
    `CopiedLine`

they are kept because each argument rests on measurements of cpython rather than
on promises it makes

### something else holding the thread on the way

the frames an exception leaves run their own cleanup, which is program code,
and a breakpoint in a `finally` is ordinary. so is an exception stop raised
from one, a pause, a data breakpoint on something the cleanup writes and a
catchpoint on something it does, such as opening a file. any of them holds the thread before the exception has
reached the caller, and the retry cannot outlive the hold: at that stop the
client may step, jump or ask for another restart, and a retry left armed under
any of them would be carried out against a program it no longer describes. so it
is taken off there — and **the stop that took it off says so**, in
`taken_off` on the stop: which restart, the stop that arranged it, and what the
program does instead, which for a retry is that the exception goes on
propagating and the caller's handler runs as written

DAP has no field on `stopped` for it, so it is a console line sent before the
`stopped` event — `stop 7: the retry of`flaky`arranged at stop 5 was taken
off, …` — so that a client reading the stack on that event has already been
told. MCP carries it on the stop as `taken_off`, with the same sentence as its
`note`. both come from `bpd_core::TakenOff`

a **stopped world** is the one hold that does not take it off. parking is not
a stop of the parked thread's: nothing is asked of a parked thread, and it goes
on from the same line when the world is let go, so a retry it was carrying out
is still true of it and is carried out then. it used to be taken off there, with
no stop of that thread's to say so on

`a_retry_a_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so` and
`a_retry_on_a_thread_a_stopped_world_parks_is_carried_out_when_the_world_goes`
are the two, and both failed before this: the first stop carried nothing, and
the parked retry never landed

every hold reaches the thread through `left_armed_here` in the agent, and what
that took off is a value the compiler will not let a hold drop: the stop that
holds the thread has to be given it. a data breakpoint's stop and a catch are
holds like a breakpoint's, and
`a_retry_a_data_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so`
and `a_retry_a_catchpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so`
pin each — both failed, carrying nothing, before their stops were given what
was taken off

### the two things the move does besides moving, put back

- **the handled exception.** a `with`'s exit handler delivers its line event
    **before** its `PUSH_EXC_INFO`, and the move then pops the raw exception as
    though it were a saved one — so the exception being discarded becomes what
    `sys.exception()` answers for the rest of the run, outside every handler. the
    retry's move is put right the way every move out of a handler is, by
    `crates/bpd_agent/src/handled.rs`: what the frame's stack holds is read
    before the move, and what `sys.exception()` said is put back with
    `PyErr_SetHandledException` when the deepest slot the move popped was the
    exception a handler was entered with — see
    [jumps](jumps.md#a-move-out-of-a-handler-and-the-exception-it-was-handling).
    measured, and pinned in a bare interpreter by
    `the_interpreter_leaves_the_discarded_exception_handled_after_a_jump_out_of_a_with`
    — if cpython stops doing it, the put back is a no-op rather than the thing
    holding the line. the only exception in flight the retry's move pops is the
    one it was asked to discard, and the agent asserts that rather than saying it
- **the caller's unbound locals.** cpython binds every unbound local of a moved
    frame to `None` and warns about it into the program's stderr. the line runs
    again from its start and was checked against those names as the program left
    them, so they are bound first, which keeps cpython quiet, and emptied again
    after the move through the calibrated layout. the rewind makes the same move
    and does the same — see [jumps](jumps.md#the-callers-move-and-its-unbound-locals)

### what a retry does not undo

anything the call that raised did before it raised: a global it wrote, an
argument it mutated, a file it opened. the retried call runs against them. the
answer says so in `notes`, and it is the same limit every restart has

## return a value — possible, not built

measured at the caller's handler line event: move the caller past the call's
tail to the next statement and write the name the tail would have stored. with
the handled exception put back, `r = boom()` in a `try/finally`, in a `with` and
as the last statement of a `try/except` all behave as a real return of the
value would. `r = boom() + 1` has a tail that is the program's own code —
`__add__` — and nothing to stand in for. so it is reachable on the same one call
site in ten, narrowed again to tails that only store into a local or discard

it is not built. it needs a value evaluated at the stop and carried across the
propagation, a request field in both front ends, a forward move made by offset
— the statement after a call that ends a `try` is a `finally` with two copies,
and from the handler cpython can pick the exception copy — and refusals of its
own. a half of it would be a feature that compiles and lies, so it is written
down here instead

## use a value in place of the raising expression — impossible

measured: a `RAISE` callback's return value is ignored and the exception
propagates. returning `DISABLE` on 3.13 and 3.14 **replaces the program's
exception** with `ValueError: Cannot disable RAISE events. Callback removed.`,
and on 3.15 it is ignored. raising from the callback replaces the program's
exception with no `__context__`. after the callback the interpreter looks the
raising instruction's offset up in the exception table and jumps to the handler
or leaves the frame: **the instruction never completes and nothing resumes it**.
there is no moment at which a value could stand in for what the expression would
have produced, and no restart offers one

## uncaught

`bpd`'s uncaught stop is the `PY_UNWIND` of the outermost frame it reports. by
then the frames the exception came through have already gone — what is left of
them is the traceback, whose frames' locals are readable and which are not
executing. the one live frame is the outermost, whose caller is the bootstrap,
so nothing there can be retried: it falls out of the rule as `NoCaller`, with no
case of its own

stopping **before** the outermost frame unwinds means deciding at the raise that
nothing will catch it, and that is decided by code that has not run yet —
`except get_types():`, an `__exit__` that answers true, a `finally` that
returns, a C caller like `hasattr` swallowing it. it is not built, and it cannot
be without guessing

## offering restarts

the list a lisp debugger prints at an error belongs on the **stack**, per frame,
and it was already there: `restartable`, DAP's `canRestart`. at an exception stop
it says whether that frame can be retried, and at a stop nothing can move from
it is `false` on every frame. why a frame is not offered is what the restart
answers when asked, which costs nothing — it refuses before touching anything

it is not a new request and not a list on the stop, deliberately. use a value is
impossible at **every** exception stop for one reason, so a list carrying it
would be a caveat repeated at every stop; return a value is not built, so a list
offering it would offer a hollow feature; and what is left is per frame, which
is the stack's shape and `restartFrame`'s. so a retry is restart frame asked at
an exception stop and both front ends reach it as they reach restart frame —
nothing was added to `parity.rs` because no capability was

## the tests

`crates/bpd_engine/tests/retries.rs`, each case a run of its own:

| test                                                                                       | what it pins                                                    |
| ------------------------------------------------------------------------------------------ | --------------------------------------------------------------- |
| `a_frame_held_at_a_raise_is_retried_and_its_cleanup_runs_once_for_the_call_that_raised`    | `try/finally`, the answer's fields, the landing, cleanup counts |
| `a_retry_from_inside_a_with_leaves_the_handled_exception_as_it_was`                        | the put back, the caller's `with` exited once                   |
| `a_retry_discards_the_exception_before_the_callers_except_sees_it`                         | `try/except`, the `except` body never runs                      |
| `a_frame_further_down_is_retried_through_the_frames_the_exception_leaves`                  | depth one, `NoHandlerAroundTheCall` above it                    |
| `a_call_inside_an_except_body_is_refused_because_its_handler_runs_before_any_line`         | `HandlerRunsBeforeItsLine` naming `POP_EXCEPT`                  |
| `a_with_written_on_the_calls_own_line_is_refused_for_the_enter_it_runs_again`              | the prefix is what is checked                                   |
| `a_frame_called_through_native_code_is_refused_rather_than_retried_as_another_call`        | `NotCalledDirectly` for `sorted`'s `key`                        |
| `a_retry_whose_exception_is_caught_on_the_way_says_so_where_the_frame_returns`             | `caught`                                                        |
| `a_retry_that_meets_a_different_exception_holds_it_rather_than_discarding_it`              | `another_exception`                                             |
| `a_rewind_cpython_refuses_from_the_handler_is_abandoned_with_its_words`                    | `refused`, `for` inside `try`                                   |
| `running_a_frame_again_where_it_stands_is_refused_at_a_raise_with_cpythons_words`          | `in_place` at a raise                                           |
| `a_stop_no_frame_can_be_moved_from_offers_no_restart_and_refuses_every_one`                | the entry stop and a step out's landing                         |
| `the_interpreter_leaves_the_discarded_exception_handled_after_a_jump_out_of_a_with`        | the cpython behaviour the put back answers                      |
| `a_retry_a_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so`                  | `taken_off` on the stop, and the exception goes on              |
| `a_breakpoint_on_the_line_a_retry_goes_back_to_is_passed_over_when_the_call_is_split`      | named in `unannounced`, and the retry lands                     |
| `a_retry_on_a_thread_a_stopped_world_parks_is_carried_out_when_the_world_goes`             | parking leaves the retry armed                                  |
| `a_retry_a_data_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so`             | a write in the `finally`: `taken_off` on its stop               |
| `a_retry_a_catchpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so`                  | an `open` in the `finally`: `taken_off` on the catch            |
| `a_callee_that_rebound_its_own_name_before_it_raised_is_refused_a_retry`                   | `CallsSomethingElse` up front, and the stack offers no retry    |
| `a_callee_that_rebinds_its_name_on_the_way_out_abandons_the_retry_before_the_move`         | `no_longer_restartable`, the caller not moved                   |
| `a_callee_that_deletes_its_name_on_the_way_out_abandons_the_retry_rather_than_raising`     | `no_longer_restartable` holding nothing, no `NameError` made    |
| `a_call_that_no_longer_binds_when_it_runs_again_is_said_to_have_raised`                    | `call_raised`, before the exception breakpoint                  |
| `a_finaliser_running_the_retried_function_on_the_line_is_not_taken_for_the_call`           | only a frame begun at the call instruction is the call          |
| `a_finaliser_that_rebinds_the_name_on_the_line_ends_the_retry_where_the_other_call_begins` | `called_something_else`                                         |
| `a_finaliser_that_rebinds_the_name_to_native_code_ends_the_retry_when_the_caller_goes_on`  | `not_called_again`                                              |
