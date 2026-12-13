# catchpoints

a catchpoint stops the program when it **does** something — opens a file,
connects a socket, starts a process, imports a module, `exec`s a string — rather
than when it reaches a line. gdb's `catch syscall`, `catch fork` and
`catch exec`, said in the words cpython already has for it: a
[PEP 578](https://peps.python.org/pep-0578/) audit event

cpython raises an audit event **before** the thing it audits, on the thread that
asked for it. so a stop at one is a stop with the file not open yet, the child
not started, the connection not made and the module's body not run — and every
test on this page proves that from outside the process rather than taking the
stop's word for it

## setting one

the whole set at once, as breakpoints are. DAP:

```json
{
  "command": "bpd/setCatchpoints",
  "arguments": {
    "catchpoints": [
      {
        "id": 1,
        "event": "open",
        "condition": "str(args[0]).endswith('.json')"
      },
      { "id": 2, "event": "socket.*" },
      { "id": 3, "event": "subprocess.Popen", "suspend": "all" },
      {
        "id": 4,
        "event": "myapp.charged",
        "custom": true,
        "log": "charged {args[0]}"
      }
    ]
  }
}
```

MCP's `set_catchpoints` takes the same list as `catchpoints`. each entry is
exactly a `bpd_core::Catchpoint`, and a field it does not have — `conditon` —
is refused rather than read as absent, because an ignored condition is a
catchpoint that stops on everything it was meant to filter

| field       | what it is                                                                            |
| ----------- | ------------------------------------------------------------------------------------- |
| `id`        | the client's, echoed in every stop and log record. numbered apart from breakpoints    |
| `event`     | an event's whole name, `family.*` for every event whose name begins `family.`, or `*` |
| `custom`    | the program raises this event itself through `sys.audit`                              |
| `condition` | a python expression over `event` and `args` — see below                               |
| `hits`      | which qualifying events to act on, typed as a breakpoint's are                        |
| `log`       | write a log record instead of stopping                                                |
| `suspend`   | `thread`, `all` or `none`, as a breakpoint's                                          |

the answer is one entry per catchpoint, in the order asked:

- **armed**, with `covers` — every event of the running release it reaches, so a
    family's reach is said rather than implied — and the release it was checked
    against
- **unchecked**, for a `custom` one: armed, and saying that nothing could check
    the program raises it
- **refused**, with the reason. DAP gives it a `verified`, a `message` and a
    `reason` of `pending` — there is no program yet, and it is checked when one
    starts — or `failed`

before there is a program DAP answers every one `pending` and holds the set,
and sends it when the program starts — the configuration phase is before there
is an interpreter to check a name against. one the program then refuses is said
on the console, because DAP has no event to correct anything that is not a
source breakpoint

## a name is checked, because nothing else checks it

cpython has no registry of audit events. an event is a string literal at the
call that raises it, so `socket.conect` is a name a hook will be handed for ever
and never see — and a catchpoint set on it is the breakpoint that silently did
not bind. so every name is checked against the events the **running release**
raises, and one it does not raise is refused with the nearest it does:

```text
cpython 3.14 raises no audit event `socket.conect`, so a catchpoint on it would
never stop. the nearest it does raise: socket.connect. an event the program
raises itself through `sys.audit` is set with `custom`
```

the table is `crates/bpd_core/src/catch/events.rs`, and it is **read out of
cpython's own source** rather than typed: `scripts/audit_events.py` reads every
`PySys_Audit`, `PySys_AuditTuple`, `_PySys_Audit` and `sys.audit` call at each
release tag through `git grep`, fails on any call whose event is not a literal,
and fails if an event disappears between releases. read at v3.13.0, v3.13.15,
v3.14.0, v3.14.7 and v3.15.0rc1, it holds 194 events on 3.13, 199 on 3.14 and
201 on 3.15 — 3.14 added `_posixsubprocess.fork_exec`, `cpython.PyConfig_Set`,
`cpython.remote_debugger_script`, `ctypes.memoryview_at` and `sys.remote_exec`,
and 3.15 `os._clearenv` and `winreg.DeleteTree`. no patch release changed the
list. the python half was checked as well against the installed standard
library of 3.13.18, 3.14.10 and 3.15.2, which are newer than any tag the table
was read at: none raises an event the table lacks

so `_posixsubprocess.fork_exec` is armed on 3.14 and refused on 3.13, which does
not raise it — the same release difference
[subprocesses](subprocesses.md) turns on

an event raised on windows only is in the table too. it is an event of the
release, and a catchpoint on one is reachable by a windows run of the program

three more refusals, each a catchpoint that would be reported set and never
fire:

- a release the table was not read from, which is refused for every name not
    `custom`. the nearest release's table would be a guess about this one
- an event raised only while the interpreter starts or finalises —
    `cpython.run_command`, `cpython.run_file`, `cpython.run_module`,
    `cpython.run_startup`, `cpython.run_stdin`, `cpython.run_interactivehook` and
    `cpython._PySys_ClearAuditHooks` — even as `custom`: there is no program to
    stop before the first or after the last. a family covers the rest of itself
- two catchpoints of one set with the same id, because a stop names the
    catchpoints that decided it by id

`every_event_a_program_raises_is_one_the_table_holds_for_its_release` runs a
program that opens, renames, removes, lists, resolves an address, `exec`s,
`compile`s and starts a child under a `*` catchpoint that logs every event, and
fails if the running interpreter raised one the table does not hold. that is
the test that breaks when a release adds one

## where the program is held

**inside the hook**, on the thread that raised the event, with the GIL given
back for the whole of the hold as every stop does. the alternative — the next
line of the frame that raised it — is after the operation, and for `import` it
is after the whole module has run

a hold inside the hook holds exactly what the python frame below it already
holds. measured on 3.13.18, 3.14.10 and 3.14.10t with a thread held in a hook
while others imported, collected, compiled and read every thread's frames:

| held at                                 | importing that module | another import | gc  | `compile` | `sys._current_frames` |
| --------------------------------------- | --------------------- | -------------- | --- | --------- | --------------------- |
| `import pkg.b` inside `pkg/a.py`'s body | **blocked**           | ran            | ran | ran       | ran                   |
| `open` of `pkg/b.py`, in its import     | **blocked**           | ran            | ran | ran       | ran                   |
| `compile`, `exec`                       | ran                   | ran            | ran | ran       | ran                   |

and every blocked one finished once the thread was let go. what blocked is the
module lock of the module being imported, which is what a breakpoint in a
module's body holds too — and the stop says it the same way, as
`Holding::ImportSystem` naming the module. it is general rather than luck:
cpython calls python audit hooks from the same place it calls native ones, and a
python hook can block and release the GIL, so every call that raises an event
already tolerates the GIL being given up across it

**where `import` is raised moved in 3.15.** through 3.14 it is
`import_find_and_load` in `Python/import.c`, before the import system takes the
module's lock: the innermost frame is the importing line and the stop holds
nothing. from 3.15 it is `sys.audit` in `_find_and_load_unlocked`, in
`Lib/importlib/_bootstrap.py`, under the lock: the innermost frame is the import
system's and the stop holds the module.
`a_catch_on_import_says_whether_it_holds_the_module_lock_and_another_thread_imports_meanwhile`
pins both, and fails when either release moves it again

the stop reports the **innermost python frame**: its file and line, through the
source map like every other location, the event, and its arguments read as a
variable is — through each object's storage, running nothing of the program's.
for most events that frame is a library's: `open` from `pathlib`, `socket.connect`
from `http.client`, the open of a module's source from
`<frozen importlib._bootstrap_external>`, `subprocess.Popen` from
`subprocess.py`. the program's own frame is further down the same stack

the hold is made with the thread's tracing count raised, as cpython raises it
around a `sys.monitoring` callback. every other stop is made inside one, so an
evaluation or a property read at the stop delivers no monitoring event; cpython
calls a native audit hook without it, and a hold there would be the one stop
where an evaluation ran into the program's breakpoints

### what a stop there can do

everything a stop can, with one answer that is cpython's. a step lands where
cpython next reports a line —
`a_step_over_from_a_catch_lands_on_the_next_line_of_the_frame` steps from the
`open` and lands on the next line with the file made. a jump is **refused by
cpython**: `f_lineno` is assignable only from a trace event, and an audit hook
is not one, so `set_next_statement` answers the `ValueError` cpython raises and
the frame stays — `a_jump_at_a_catch_is_refused_by_cpython_and_the_frame_stays`

## a condition is about the event, not the frame

a condition sees `event`, the name, and `args`, the tuple cpython raised the
event with, over the builtins of the frame that raised it — and nothing else.
`str(args[0]).endswith('.json')` on `open`, `args[1][0] == 'git'` on
`subprocess.Popen`, `args[0] == 'late'` on `import`

not the frame's locals, which is what a breakpoint's condition sees. the frame
that raises an event is usually a library's, so its locals are not names the
person setting the catchpoint chose, and laying `args` over them would shadow a
local of the same name — a value read from the wrong scope

the rest is a breakpoint's own machinery, the same `Plan`: compiled once when
the set arrives, so one that does not compile is refused then rather than at
the event; the condition first, then the hit count over the events it let
through, then a log message or the stop. a condition that **raises** holds the
program as `catch_failed`, with the exception, because it has not said `false`.
a set compiles every catchpoint afresh, so setting the set again starts every
count again

a log record from a catchpoint names it — DAP prints the message, and MCP gives
`catchpoint` and `caught` where a breakpoint's has `breakpoint`, because the
ids are numbered apart

**`after` is not offered.** a breakpoint's `after` names another breakpoint of
the same set, and the two sets are replaced independently, so a link across
them would dangle with nothing to resolve it again. a breakpoint whose `after`
names a catchpoint's id is answered as naming no breakpoint, which is true

## what is never caught

an event **bpd** raised. bpd reads frames, and reading a frame's `f_code`
raises `object.__getattr__`; it calls `sys._getframe`, compiles expressions and
reads every thread's frames for a census. so an event is not caught on a thread
inside one of bpd's monitoring callbacks, inside a stop — what a client
evaluates there included — inside a condition, inside a fork handler, or on one
of the agent's own threads. `bpd_reading_the_program_at_a_stop_is_not_the_program_raising_events`
sets catchpoints on all five of those events, stops at a breakpoint, reads the
stack, evaluates `sys._getframe()` and takes a census, and runs to the end
without one firing

and three places where there is no program to hold:

- **no python frame** on the thread. measured with a native hook on 3.13.18,
    3.14.10 and 3.15.2: the only frameless events came after the program's body
    had ended, during finalisation
- an innermost frame that is **bpd's bootstrap**, or the launcher running the
    program — that is how the program was started rather than something it did
- a **subinterpreter**. a native audit hook is the runtime's, so another
    interpreter's events reach it, and bpd's monitoring, frames and objects are
    the main interpreter's

and none after the interpreter stops calling itself initialised, when cpython
still raises `cpython._PySys_ClearAuditHooks` and there is no interpreter left
to read anything with

an event inside the program's **own** trace function, another tool's monitoring
callback or a python audit hook of the program's is the program's, and is
caught. a step from there lands where cpython next delivers a line event

## bpd's own use of the hook

the hook is the one [subprocesses](subprocesses.md) installed to report the
children a program starts, and that work runs **first**. so a catchpoint on
`subprocess.Popen` holds a program whose child has already been reported and
does not exist yet, and resuming it lets the program start it exactly as it
would have — `catching_the_start_of_a_child_still_reports_it_and_the_child_runs`
holds one, asserts the child's marker is not there, and lets it go: the child
runs and is reported once. a debugged child that forks inherits the catchpoint
set as it inherits the breakpoints; one that gave its session up is silent, by
the same process comparison

## what it costs

with no catchpoint set, the hook does what it did before: a comparison against
the six names it watches for children, and now one relaxed load. with one set,
each event's name is looked up — a hash for an exact name, a prefix for a
family — and nothing reaches the interpreter until a catchpoint names the event.
**nothing is refused for being frequent**: `object.__getattr__` was raised 352
times a second by one program and 332,113 by another, and refusing the name
would refuse the first with the second. what a catchpoint costs is bounded by
how often the program does the thing it names, as a breakpoint on a hot line is

`crates/bpd_engine/benches/catchpoints.rs` times a loop that raises one
`object.__getattr__` per pass, off the program's own clock, in nanoseconds per
event. 3.14.10 on an arm64 mac shared with three other builds, so the intervals
are wide:

| row                                     | per event           |
| --------------------------------------- | ------------------- |
| bare                                    | 49 ns (41–56)       |
| bpd, none set                           | 86 ns (75–95)       |
| unrelated                               | 115 ns (108–121)    |
| `object.__getattr__`, condition `False` | 1.27 µs (1.12–1.39) |
| `object.*`, condition `False`           | 1.08 µs (1.02–1.16) |

the step from bare to none set is cpython building the argument tuple and
calling a native hook at all, which bpd has paid since it started reporting
children. the agent built at the commit before catchpoints, run in the same
session: 118 ns (85–155) against this one's 86 ns (75–110) — no difference the
machine can resolve. a catchpoint armed on another event adds the lookup; one
on the event itself is a python evaluation per event, which is what was asked
for

```sh
cargo build --release -p bpd_agent
cargo bench -p bpd_engine --bench catchpoints
```

## what is not built

- **saying that a hold keeps the collector busy.** a catch inside a finaliser
    the collector ran holds the collection, and `gc.collect()` on another thread
    collects nothing until it is let go — 0 of 1000 cycles, measured on 3.13.18,
    3.13.18t, 3.14.10, 3.14.10t and 3.15.2. cpython exposes no flag that says a
    collection is running, so the stop cannot say it the way it says a module
    lock, and it is not claimed. a breakpoint in a `__del__` has the same property
- `after`, for the reason above
- a command line surface, as for breakpoints
