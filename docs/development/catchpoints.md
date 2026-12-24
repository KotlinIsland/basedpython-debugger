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

### over DAP, in the launch

the `launch` configuration takes the same list as `catchpoints`, armed at the
program's entry before it runs a line. it is there as well as in
`bpd/setCatchpoints` for the reason `exceptionClasses` is: an IDE's DAP layer
owns the configuration sequence and sends `configurationDone` without waiting
for a plugin's own request, so a set sent after the launch can arrive after an
`import` or an `open` in the program's first lines

```json
{
  "command": "launch",
  "arguments": {
    "program": "app.py",
    "catchpoints": [{ "id": 1, "event": "open" }]
  }
}
```

it is the set until a `bpd/setCatchpoints` replaces it, and a launch that names
none leaves a set sent before it alone. there is no answer per catchpoint to a
`launch`, so one the program refuses is said on the console, as one held before
there was a program is. a `bpd/setCatchpoints` of the same set once the program
runs answers each one, and starts each one's count of hits again. a child the
program starts is debugged with the set as it stands when the child arrives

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
list

so `_posixsubprocess.fork_exec` is armed on 3.14 and refused on 3.13, which does
not raise it — the same release difference
[subprocesses](subprocesses.md) turns on

### which platform raises it

each event is listed with where it can be raised: everywhere, only on windows
— 43 of them, `winreg.*`, `msvcrt.*`, `_winapi.*`, `os.startfile` — or only off
it — 13, `fcntl.*`, `syslog.*`, `resource.*`, `pty.spawn`,
`_posixsubprocess.fork_exec`. the script reads it by one rule, written out at
the top of it: a C call is raised on a platform when that platform's build
compiles its file — `Makefile.pre.in` and `Modules/Setup.*.in` for posix, the
`PCbuild` projects for windows — and its preprocessor branch can be taken there,
with the windows macros known on both sides and everything else unknown; a
python call is raised where its module can be imported — `pty` reaches
`termios`, which only posix builds — and where an `if` on `sys.platform` or
`os.name` around it can be true. a run in which an event's platforms differ
between releases fails

a name only another platform raises is refused, naming the platform and what
`custom` is for; a family covers this platform's members and refuses when it
has none. the platform is the agent's own build's — the program cannot rebind it
the way it can `sys.platform`

### which build raises it

a posix build's branches are configure's answers, which the table cannot read:
`os.getxattr` is under `USE_XATTRS`, which `Modules/posixmodule.c` defines only
on linux, and `resource.prlimit` under `HAVE_PRLIMIT`. so for an event no
release raises from python, the agent reads **the build**: an event raised from
C is a string literal at the call, and a build whose binaries hold the literal
nowhere was compiled without the call. the binaries are the image the dynamic
loader says the interpreter was loaded from — the executable, or `libpython` —
and every extension module in the standard library's directories on `sys.path`
— those under `sys.base_exec_prefix` and not `site-packages`, compared once
both are resolved. homebrew's prefix is a link, `opt/python@3.13`, and its
`sys.path` is under the `Cellar` the link points into: compared as written, its
3.13 had no standard library directory, and every event `_socket` raises was
refused as compiled out.
`a_standard_library_reached_through_a_link_to_its_prefix_is_still_its_own`
pins that. a literal is matched with the nul that ends it, because a linker that merges
strings keeps a literal as the tail of a longer one. a name absent from all of
them is refused as compiled out of this build; one present is armed, because a
literal there is a call that may be. windows is not read: its build has no
configure, and the table's windows half is all bpd has there

only catchpoints need the build read, so only a catchpoint is refused when it
cannot be. as the agent arms it takes what the program could change later —
`sys.path`, `sys.base_exec_prefix` and the extension suffixes, as strings, and
the image if the dynamic loader names it — and nothing it takes can fail the
arming. resolving the prefix, listing the directories and reading the
binaries are done once, the first time a catchpoint is set, and what fails
there refuses every catchpoint not `custom` with `BuildUnread`, naming what
could not be read, rather than arming one it could not check. the check was
first made whole as the agent armed, and an interpreter whose prefix could not
be resolved — one moved after it started, or a relocated or embedded one — was
not debugged at all, over a catchpoint nobody had set.
`a_prefix_that_cannot_be_resolved_refuses_only_a_catchpoint_that_needs_the_build`
runs a program whose prefix is a directory that is not there: it is debugged
to a breakpoint, a catchpoint on `fcntl.flock` is refused naming the prefix,
and a `custom` one is armed

`an_event_this_build_was_compiled_without_is_refused_and_one_it_has_is_armed`
takes the ground truth from the interpreter itself — whether `os.getxattr`
exists, which cpython compiles under the same test as its event

### what was checked against which interpreters

the table was read from the tags above, because the local cpython checkout
reaches no newer one. the interpreters this was tested on are newer — 3.13.18,
3.14.10 and 3.15.2, each also free-threaded — and were checked against it from
both halves, by a script kept outside the tree:

- the python half: every `sys.audit` literal in each one's installed standard
    library, its tests left out as the generator leaves them out. 42 on 3.13 and
    3.14, 43 on 3.15, and every one is in the table for its release
- the C half: every event the table says the release raises from C off windows
    was looked for in that interpreter's binaries, and every one it says only
    windows raises was looked for too. no windows-only name is in any of them.
    the names that are absent are `os.getxattr`, `os.listxattr`,
    `os.removexattr`, `os.setxattr`, `os.spawn` and `resource.prlimit` on all
    three, and `os._clearenv` on 3.15 — each under a configure test macos fails,
    and each refused here by the build check above
- the tests: this page's tests and the breakpoint tests, run against an agent
    built for homebrew's 3.13 and uv's 3.14, 3.14t, 3.15 and 3.15t. 3.13t was
    read by the script and not run, because pyo3 builds no extension for a
    free-threaded interpreter older than 3.14

what this cannot see is an event a newer patch release added in C and the
table lacks: such a name is refused as one cpython does not raise, which is
the direction this fails in. `every_event_a_program_raises_is_one_the_table_holds_for_its_release`
is the test that breaks when a release adds one a program reaches

four more refusals, each a catchpoint that would be reported set and never
fire:

- a release the table was not read from, which is refused for every name not
    `custom`. the nearest release's table would be a guess about this one
- an event raised only while the interpreter starts or finalises —
    `cpython.run_command`, `cpython.run_file`, `cpython.run_module`,
    `cpython.run_startup`, `cpython.run_stdin`, `cpython.run_interactivehook` and
    `cpython._PySys_ClearAuditHooks` — even as `custom`: there is no program to
    stop before the first or after the last. a family covers the rest of itself
- `cpython.PyInterpreterState_New` and `cpython.PyInterpreterState_Clear`,
    even in a family. cpython raises the first with the creating thread's state
    only when it has one, and every way of making an interpreter python reaches
    first drops it — `_PyXI_NewInterpreter` in `Python/crossinterp.c` swaps to
    no thread state, and `sys_audit_tstate` in `Python/sysmodule.c` returns at
    once without one. it raises the second with the cleared interpreter's own
    thread state, so the hook it reaches is that interpreter's.
    `the_interpreter_state_events_never_reach_the_main_interpreters_hook` adds a
    hook in the main interpreter without bpd, makes and destroys one, and fails
    if either ever arrives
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

everything bpd runs inside the hook — reading the frame, the condition, the
log message, reading the arguments, and the hold — runs with the thread's
tracing count raised, as cpython raises it around a `sys.monitoring` callback
and around a python audit hook. a condition is python, and a native hook is
called without it: a condition that called a function of the program's was a
call whose lines a step in from the event's line landed on, inside bpd's own
condition, and a dev build of the agent aborted there.
`a_step_in_over_an_event_lands_where_it_would_without_its_catchpoints_condition`
steps in from a line whose catchpoint's condition and log message both call
the program, and lands on the next line, as it does with no catchpoint.
`a_breakpoint_in_a_function_a_catchpoints_condition_calls_is_hit_only_by_the_program`
pins the breakpoint half, which a condition's suppression already held

nothing that goes wrong there reaches the program either. the audited call goes
ahead as it would have without bpd, and the failure is said to the client — see
below

### a file name utf-8 cannot hold

a `co_filename` is a `str`, and one decoded from a path that is not utf-8 holds
a lone surrogate. bpd writes such a name the way cpython's own traceback writes
it to a stream that cannot hold it, with `backslashreplace`: `caf\udce9.py`.
reading it as utf-8 failed, and the failure was raised into the program —
its `open` failed with `UnicodeEncodeError` under a catchpoint, and its `exec`
under a breakpoint, because bpd reads every code object as it starts.
`a_file_name_utf8_cannot_hold_is_written_as_cpython_writes_it_and_never_fails_the_program`
and `code_whose_file_name_utf8_cannot_hold_runs_under_bpd_as_it_runs_without`
fail without it

### what a stop there can do

everything a stop can, with one answer that is cpython's and one that is the
thread's. a step lands where
cpython next reports a line —
`a_step_over_from_a_catch_lands_on_the_next_line_of_the_frame` steps from the
`open` and lands on the next line with the file made. a jump is **refused by
cpython**: `f_lineno` is assignable only from a trace event, and an audit hook
is not one, so `set_next_statement` answers the `ValueError` cpython raises and
the frame stays — `a_jump_at_a_catch_is_refused_by_cpython_and_the_frame_stays`

a catch on a thread with **no python frame** — see below — has an empty stack,
and a step from it is refused while the thread stays held: there is no line for
one to start from

### the modules bpd reads a stop through

`dis`, `gc`, `types` and `weakref` are imported the first time a stop needs
one, not before — every module a debuggee has that a bare run does not is a
program that can tell it is debugged — and a stop can be part way through the
program's own import of one. an import made there is the program's: of a
module whose body is running, cpython hands back the module as far as the body
has got, and of one the thread is held at the `import` event of, bpd would run
the body itself and the program's import would be a lookup that runs nothing.
`step_in_targets` at a catch part way through the program's import of `dis`
was refused with `dis`'s own half-run `AttributeError`, which named nothing
true about why

so a module bpd already took is used again whatever the program does to
`sys.modules`; one in `sys.modules` is taken once `importlib` has cleared
`__spec__._initializing`, which it sets for exactly as long as the body runs;
one part way through is refused, saying so; and one not imported at all is
imported as bpd's own, unless the thread is held at the `import` event of it,
which is refused, saying so.
`step_in_targets_never_read_the_programs_half_run_dis_and_say_why_they_cannot`
holds the program part way through its import of `dis` with and without bpd
having taken it first, and
`step_in_targets_at_the_programs_import_of_dis_never_import_it_for_the_program`
holds it at the `import` event on 3.13 and 3.14, where the importing line is
innermost. the one module bpd reads and never imports is `asyncio`, read out of
`sys.modules` once the program has finished importing it — a program without
it has no task to read

## a condition is about the event, not the frame

a condition sees `event`, the name, and `args`, the tuple cpython raised the
event with, over the builtins of the frame that raised it — the interpreter's
on a thread with no frame — and nothing else, in a namespace of its own: one
catchpoint's walrus is not the next one's `args`, which
`each_catchpoints_condition_has_a_namespace_of_its_own` binds and reads.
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

a stop names the catchpoints that made it, for the same reason: MCP's stop has
`catchpoints` in its reason, or `catchpoint` for one whose expression raised, and
DAP's `stopped` event has `bpdCatchpoints` rather than `hitBreakpointIds`

**`after` is not offered.** a breakpoint's `after` names another breakpoint of
the same set, and the two sets are replaced independently, so a link across
them would dangle with nothing to resolve it again. a breakpoint whose `after`
names a catchpoint's id is answered as naming no breakpoint, which is true

## what is caught, and what is not

an event **bpd** raised. bpd reads frames, and reading a frame's `f_code`
raises `object.__getattr__`; it calls `sys._getframe`, compiles expressions and
reads every thread's frames for a census. so an event is not caught on a thread
inside one of bpd's monitoring callbacks, inside a stop — what a client
evaluates there included — inside a condition, inside a fork handler, or on one
of the agent's own threads. `bpd_reading_the_program_at_a_stop_is_not_the_program_raising_events`
sets catchpoints on all five of those events, stops at a breakpoint, reads the
stack, evaluates `sys._getframe()` and takes a census, and runs to the end
without one firing

and one where the program did not raise it: an innermost frame that is **bpd's
bootstrap**, or the launcher running the program, which is how the program was
started. the one exception is the print of an exception the program did not
catch, which the bootstrap makes on the program's behalf and cpython makes for
a program it runs itself: `sys.excepthook`, and whatever else the print raises
with only the bootstrap under it, are the program's, at no line —
`the_print_of_an_uncaught_exception_is_caught_at_sys_excepthook`

### on a thread with no python frame

held like any other, at no line: the stop has no file and no line, its stack is
empty, a condition sees the interpreter's builtins, a log record names no place,
and a step is refused. a thread started on a builtin is one —
`_thread.start_new_thread(os.remove, ...)` — and so is an `atexit` callback
that is one, which runs after the program's body has ended.
`an_event_on_a_thread_with_no_python_frame_is_held_at_no_line` holds both with
the file still there, and lets them remove it. they were not caught before,
which this page put down to frameless events coming only during finalisation:
a measurement that had no such program in it

### in a subinterpreter

not held, and **said**. a native audit hook is the runtime's, so another
interpreter's events reach it, and the thread is that interpreter's: bpd's
monitoring, frames, conditions and objects are the main interpreter's. so an
event a catchpoint names, raised in a subinterpreter, is said to the client —
which catchpoints, which event and which interpreter — once per interpreter and
event until the set is set again, because an interpreter in a loop raises its
events as often as the main one does. the hook touches no python object to say
it. DAP says it on `important`, MCP under `missed`.
`an_event_a_subinterpreter_raises_is_said_once_rather_than_skipped` opens a
file three times from one and is told once

### while a frame is being restarted

not held, and said. [restarting a frame](jumps.md#resetting-a-frame-that-is-not-the-one-executing)
lets go of what the frames held, which runs the program's finalisers, and a frame
under others is reached by returning from those, which other `sys.monitoring` tools
are told of. an event raised by a tool is raised with the frames half way to where
they were sent, so there is no program to look at. one raised by a finaliser comes
after every frame has been moved, while bpd is still inside the restart and before the
thread can be held. the miss says which of the two it was.
`a_catchpoint_reached_while_a_frame_is_being_restarted_is_said_to_have_been_missed`
raises one from each

### when bpd fails deciding

said the same way, as a miss: the catchpoints, the event, the thread and the
error, and whether it went wrong deciding or holding the thread. nothing bpd's
hook does raises into the program's operation, which goes ahead as it would
have without bpd

### after the interpreter stops calling itself initialised

none: cpython still raises `cpython._PySys_ClearAuditHooks` then, and there is
no interpreter left to read anything with

### the program's own hooks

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

- **the build check on windows**, which has no configure to compile a call out
    of and is not read — see above

- **saying that a hold keeps the collector busy.** a catch inside a finaliser
    the collector ran holds the collection, and `gc.collect()` on another thread
    collects nothing until it is let go — 0 of 1000 cycles, measured on 3.13.18,
    3.13.18t, 3.14.10, 3.14.10t and 3.15.2. cpython exposes no flag that says a
    collection is running, so the stop cannot say it the way it says a module
    lock, and it is not claimed. a breakpoint in a `__del__` has the same property
- `after`, for the reason above
- a command line surface, as for breakpoints
