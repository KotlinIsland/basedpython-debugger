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

every way `bpd` restarts anything is a move made by assigning `frame.f_lineno`,
and `frame_lineno_set_impl` decides whether to allow one by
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

| what happened                                                    | `why`               | the thread is held                             |
| ---------------------------------------------------------------- | ------------------- | ---------------------------------------------- |
| something on the way caught it, and the frame returned           | `caught`            | in the frame's `PY_RETURN`                     |
| the frame was left by a different exception                      | `another_exception` | in the frame's `PY_UNWIND`, with it in flight  |
| cpython refused the move from the handler                        | `refused`           | at the handler's line, the exception in flight |
| the line event came somewhere the handler was not read to put it | `handler_elsewhere` | at that line, the exception in flight          |
| the exception left the caller with no line event                 | `caller_left`       | in the caller's `PY_UNWIND`                    |
| the move landed off the offset the line was read from            | `landed_elsewhere`  | where it landed                                |

`refused` is reachable by ordinary code: a call inside a `for` inside a `try`
has its handler outside the loop, and cpython answers `can't jump into the body
of a for loop`. nothing decides that ahead of time — it needs cpython's own
stack marking — so the stack offers the frame and the retry is abandoned with
cpython's words, and the handler then runs as written. a different exception is
held rather than discarded because the retry was asked for against the one in
flight then, and discarding one nobody has seen would be deciding about it for
them. the last three have no test that reaches them, and the argument for each
is the same as a rewind's: the handler walk and the direct-call check exclude
them, and they are kept because the argument rests on measurements of cpython
rather than on promises it makes

the known gap is the rewind's too: a breakpoint, an exception stop, a pause or a
stopped world holding the thread while the exception propagates takes the retry
off, and neither stop arrives. a `finally` with a breakpoint in a frame the
exception passes through is the ordinary way to meet it

### the two things the move does besides moving, put back

- **the handled exception.** a `with`'s exit handler delivers its line event
    **before** its `PUSH_EXC_INFO`, and the move then pops the raw exception as
    though it were a saved one — so the exception being discarded becomes what
    `sys.exception()` answers for the rest of the run, outside every handler. the
    value `sys.exception()` had when the exception left the frame is recorded then
    and put back with `PyErr_SetHandledException` after the move. measured, and
    pinned in a bare interpreter by
    `the_interpreter_leaves_the_discarded_exception_handled_after_a_jump_out_of_a_with`
    — if cpython stops doing it, the put back is a no-op rather than the thing
    holding the line
- **the caller's unbound locals.** cpython binds every unbound local of a moved
    frame to `None` and warns about it into the program's stderr. the line runs
    again from its start and was checked against those names as the program left
    them, so they are bound first, which keeps cpython quiet, and emptied again
    after the move through the calibrated layout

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

| test                                                                                    | what it pins                                                    |
| --------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| `a_frame_held_at_a_raise_is_retried_and_its_cleanup_runs_once_for_the_call_that_raised` | `try/finally`, the answer's fields, the landing, cleanup counts |
| `a_retry_from_inside_a_with_leaves_the_handled_exception_as_it_was`                     | the put back, the caller's `with` exited once                   |
| `a_retry_discards_the_exception_before_the_callers_except_sees_it`                      | `try/except`, the `except` body never runs                      |
| `a_frame_further_down_is_retried_through_the_frames_the_exception_leaves`               | depth one, `NoHandlerAroundTheCall` above it                    |
| `a_call_inside_an_except_body_is_refused_because_its_handler_runs_before_any_line`      | `HandlerRunsBeforeItsLine` naming `POP_EXCEPT`                  |
| `a_with_written_on_the_calls_own_line_is_refused_for_the_enter_it_runs_again`           | the prefix is what is checked                                   |
| `a_frame_called_through_native_code_is_refused_rather_than_retried_as_another_call`     | `NotCalledDirectly` for `sorted`'s `key`                        |
| `a_retry_whose_exception_is_caught_on_the_way_says_so_where_the_frame_returns`          | `caught`                                                        |
| `a_retry_that_meets_a_different_exception_holds_it_rather_than_discarding_it`           | `another_exception`                                             |
| `a_rewind_cpython_refuses_from_the_handler_is_abandoned_with_its_words`                 | `refused`, `for` inside `try`                                   |
| `running_a_frame_again_where_it_stands_is_refused_at_a_raise_with_cpythons_words`       | `in_place` at a raise                                           |
| `a_stop_no_frame_can_be_moved_from_offers_no_restart_and_refuses_every_one`             | the entry stop and a step out's landing                         |
| `the_interpreter_leaves_the_discarded_exception_handled_after_a_jump_out_of_a_with`     | the cpython behaviour the put back answers                      |
