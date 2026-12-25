# child processes

`bpd` debugs one process. a program that starts another one has moved some of
its work somewhere the debugger is not, and until something says so the only
symptom is a breakpoint that never fires

that is what this page is about. `bpd` **notices** a python child and reports
it, and with [`debugChildren`](#a-child-that-is-debugged) asked for it debugs
one — however the child was made

there are two ways a program makes one and they are not variants of each other,
which is why they are two mechanisms rather than one:

- a **fork** copies this process, so the child is born holding the agent, the
    breakpoint table and the control connection's descriptors. something has to
    happen there whether child debugging was asked for or not, because doing
    nothing leaves two processes writing into one socket
- an **`exec`** replaces the program with a fresh interpreter that inherits
    nothing but the environment and the file descriptors. nothing of bpd is in
    it, so with child debugging off there is nothing to undo — and with it on
    the agent has to be *found*

with `debugChildren` **off**, which is the default, both run exactly as they
would have without a debugger. with it on, both open a session of their own and
arrive **held**: a fork at the line that forked, and an `exec`'d child at its
own interpreter startup, before its program has been compiled

## the case this exists for

`django.utils.autoreload.restart_with_reloader` calls `subprocess.run(args)`,
and the parent then does nothing but wait on the exit code — read in django 6.1.
so under the default `runserver`, the **child** serves every request, and
`bpd launch manage.py runserver` has attached its agent to a supervisor that
never imports the template engine

nothing is reported wrongly when that happens. a template breakpoint is reported
**unbound**, which is the truth. but "unbound" reads as "bpd could not find the
line", and the real answer is "the code you are pointing at is running in
another process" — so what was missing was not correctness, it was the reason

the same shape is `multiprocessing`, flask's reloader, gunicorn, and anything
that forks a worker per core

**this is what `debugChildren` is for**, and with it on `runserver` works
without `--noreload`: the reloader's child opens a session of its own and a
breakpoint in a template is bound and hit *there*. see
[django templates](django-templates.md), and
[a child that is debugged](#a-child-that-is-debugged) below

with it off — the default — the report is still what a session gets, and it is
what turns "unbound" into a reason

## how a child is noticed

through an **audit hook**, added with `PySys_AddAuditHook` from inside the
agent. cpython raises an audit event for every way of making a process, and a
hook is the interface it documents for seeing them

it is not `sys.addaudithook`. a hook is called for *every* audit event the
process raises — `open`, `import`, `exec`, `compile`, `marshal.loads` — so a
python callable there would be a python frame per file the program opens.
importing `multiprocessing` alone raises over two hundred of them. the rule that
the agent is native on hot paths applies, and an audit hook is hotter than it
looks

it is also **not** what pydevd does. `_pydev_bundle/pydev_monkey.py`
monkeypatches `os.exec*` and `subprocess` so that debugpy can rewrite the
child's command line on the way past. [python support](python-support.md) rules
monkeypatching the stdlib out, and a hook is the alternative — with the
limitation that comes with it, stated below

## which events, and why they differ by release

measured on 3.13.15, 3.14.7 and 3.15, on posix, by recording every event of
every name that each way of making a child raised:

| what the program does                  | 3.13                                   | 3.14 and 3.15                                    |
| -------------------------------------- | -------------------------------------- | ------------------------------------------------ |
| `subprocess.run([...])`                | `subprocess.Popen`                     | `subprocess.Popen`, `_posixsubprocess.fork_exec` |
| `subprocess.run(..., shell=True)`      | the same, with `/bin/sh -c`            | the same, with `/bin/sh -c`                      |
| `subprocess.run(..., close_fds=False)` | `subprocess.Popen`, `os.posix_spawn`   | `subprocess.Popen`, `os.posix_spawn`             |
| `multiprocessing`, `spawn`             | **nothing at all**                     | `_posixsubprocess.fork_exec`                     |
| `multiprocessing`, `forkserver`        | **nothing at all**                     | `_posixsubprocess.fork_exec`, `os.fork`          |
| `multiprocessing`, `fork`              | `os.fork`                              | `os.fork`                                        |
| `os.fork()`                            | `os.fork`                              | `os.fork`                                        |
| `os.execv(...)`                        | `os.exec`                              | `os.exec`                                        |
| `os.posix_spawn(...)`                  | `os.posix_spawn`                       | `os.posix_spawn`                                 |
| `os.spawnv(...)`                       | `os.fork`, then `os.exec` in the child | the same                                         |

**`_posixsubprocess.fork_exec` only became an audit event in 3.14.** so the
watch list is chosen from the running interpreter's version:

|                | watched                                                              |
| -------------- | -------------------------------------------------------------------- |
| 3.14 and later | `_posixsubprocess.fork_exec`, `os.posix_spawn`, `os.exec`, `os.fork` |
| 3.13           | `subprocess.Popen`, `os.posix_spawn`, `os.exec`, `os.fork`           |
| windows, any   | `_winapi.CreateProcess`, `os.exec`                                   |

the list lives in `bpd_core::spawn::making_a_process`, not in the agent that
installs the hook, because the parity suite needs the same answer — and what the
hook compares against in total is `bpd_core::audit::watched`, which puts the
trace event of [basedpython-ui](basedpython-ui.md) beside these. it used to
be written in both places, and the copy in the test named a single event —
`_posixsubprocess.fork_exec` on 3.14 and later. **which of these an ordinary
`subprocess.run` raises is the interpreter's choice on the day**: cpython
reaches for `posix_spawn` whenever the call allows it, so the same fixture
raises `os.posix_spawn` on one machine and `_posixsubprocess.fork_exec` on the
next. both are watched and either is a child seen, so nothing was ever missed —
but the test's copy of the list was true on a mac and false on a linux runner,
and it failed a run in which nothing was wrong

that is **not** a capability ladder, and this project does not ship one. it is
one capability reached through the name the interpreter raises it under — the
same kind of release-to-release change as 3.14 splitting `BRANCH` into
`BRANCH_LEFT` and `BRANCH_RIGHT`, which [python support](python-support.md)
already names as a thing to check on every release. what `bpd` reports is
identical on both, apart from the one thing 3.13 genuinely cannot say — and
that one thing is said out loud

three of these choices are not obvious, and all three were forced by the
measurement:

- **on 3.14 and later, `subprocess.Popen` is not watched.** it fires for the
    same child as the event underneath it, so watching both reports every
    ordinary subprocess twice
- **on 3.13 it has to be**, because there it is the only event an ordinary
    `subprocess` child raises at all. that reopens the double against
    `os.posix_spawn`, which fires beside it whenever `close_fds=False` lets
    `subprocess` take that path. `subprocess.py` raises its event and then calls
    one of the two, on the same thread, with nothing else watched in between —
    so "the previous watched event on this thread" identifies the pair exactly,
    and that is the whole of the deduplication.
    `a_child_started_the_posix_spawn_way_is_reported_once` runs on every
    interpreter and is what proves it rather than assuming it
- **`_posixsubprocess.fork_exec` cannot be left out on 3.14.**
    `multiprocessing` with the `spawn` start method goes through
    `multiprocessing.util.spawnv_passfds`, which calls it directly — no
    `subprocess.Popen` event, no `os.*` event, nothing. a watch list built from
    the obvious names would miss every `multiprocessing` child on posix

## the blind spot on 3.13, which is stated rather than left silent

on 3.13, a `multiprocessing` child started with the `spawn` or `forkserver`
start method raises **no audit event of any name**. that is not a gap in the
watch list — it was established by recording every event raised while one
starts, and the whole set is `import`, `exec`, `open`, `marshal.loads` and some
sockets. there is nothing to watch

a feature whose normal output is silence cannot afford an unannounced blind
spot: a user who sees no report concludes there was no child, and on 3.13 that
conclusion would be wrong. so `bpd` **says so** — once per program, on the
import of `multiprocessing`, which is the first moment at which such a child
becomes possible:

> this program imported `multiprocessing`, and python 3.13 raises no event at
> all when it starts a child with the `spawn` or `forkserver` start method — so
> bpd cannot see one, and silence here does not mean there was none.
> `_posixsubprocess.fork_exec` became an audit event in 3.14, where this is
> visible. the `fork` start method is visible on every version, and so is
> `subprocess`

it is announced on the import rather than at launch on purpose. a warning on
every 3.13 launch of every program — most of which never start a child — is a
warning everybody learns to skip, and then nobody reads it when it matters

it reaches a client the same three ways a child does, and on DAP it goes on the
**`important`** category rather than `console`: everything else `bpd` says is a
positive claim, and this is the one message about an *absence*, which a
collapsed console must not hide. on MCP it is `spawned.cannot_see`, carrying
`silence_is_not_evidence`, beside the children rather than instead of them

windows has no such blind spot: `multiprocessing`'s spawn method reaches a child
through `_winapi.CreateProcess` there, which has been an audit event since
PEP 578 landed in 3.8

## what a report can and cannot know

everything `bpd` sees is the argument vector the program is about to hand the
operating system. that is enough to recognise the interpreter it is already
running, and it is not enough to know what `/bin/sh -c "…"` will do

so the verdict has three values and one of them is "cannot tell". the rule, in
order:

1. one of the candidate programs **is** the interpreter this process is running,
    compared as a resolved path. this is as certain as an argument vector gets,
    and it is the django case — the reloader starts `sys.executable`
2. a candidate program's **file name** is a python interpreter's name —
    `python`, `python3`, `python3.14`, `python3.14t`, `pythonw`, any of them with
    a windows `.exe`. a name is evidence and not proof, because a file called
    `python` can be a wrapper script, so the report says which name it read
3. an **argument** after the first is a python interpreter's name. this is
    `/usr/bin/env python3 …` and `uv run python …`, where the child's program is
    a launcher and what it will actually run is the launcher's business.
    reported as uncertain, in those words
4. none of those, and **nothing is said at all**

the fourth case is the one that keeps this readable. a build script that shells
out to `git`, `ls` and `sh` fifty times would otherwise bury whatever the
debugger had to say, and a report nobody reads is the same as no report

### what rule three deliberately does not do

it does not look **inside** an argument. `sh -c "python app.py"` is one string,
and splitting it to hunt for a word would report a python child for
`git commit -m "port to python 3"`

so a command handed to a shell is not examined, and a python grandchild reached
that way is missed. that is a stated limit rather than a silence

### what a report claims about a child being debugged

the verdict is one half of what a report says. the other half is whether `bpd` is
going to **take the child up** as a session of its own, and it is carried on the
report as `taking_up` — set by the agent, which is the only thing that knows,
from the same setting the fork handler reads and the environment is written from

**it is a claim about an attempt and never about an outcome.** the report is made
in the *parent*, at the instant of the `fork` or the `exec`, and at that instant
the child has done nothing: a forked one has not reconnected, and an `exec`'d one
is not an interpreter yet. so the sentence says what `bpd` was asked to do and
then names the two things that settle it —

- **the session that joins** is what says a child really arrived. it is a
    separate report, `attached`, made by a different process at a later moment
- a child that **reached the agent and could not be debugged** says so on its
    own stderr and runs as it would have without `bpd`.
    [if it cannot reconnect](#if-it-cannot-reconnect) is that path for a fork,
    and [a child that is `exec`'d](#a-child-that-is-execd) is it for the other

the two tails are not the same sentence, and the difference is a real one. a
forked child cannot fail *silently* — the handler that would say so is inherited
memory — where an `exec`'d one started with `-E`, `-I` or `-S` reads neither
`PYTHONPATH` nor `site`, never reaches the agent, and runs undebugged without a
word. that is the one outcome a person cannot diagnose from the output, so the
`exec` wording names it rather than promising a line that is not always written

stating an outcome here is exactly the bug this replaced. the sentence used to
end `bpd is not debugging it` unconditionally, so a run with `--debug-children`
printed that and then printed a session joining one line later — a debugger
contradicting itself, with nothing a reader could use to decide which half was
true. `what_is_said_when_a_program_forks_agrees_with_the_session_that_joins` in
`crates/bpd/tests/spawns.rs` is what stops it coming back, and it asserts on the
**pair** rather than on either wording

## a fork is a different thing, and is reported as one

`fork` copies the process and keeps **only the calling thread**. what the child
inherits was measured on 3.13, 3.14 and 3.15, on a gil build and a
free-threaded one:

- the `sys.monitoring` tool id, still held and still named `bpd`
- every global and local event, unchanged, with the callbacks still registered
    and still firing
- the breakpoint table, the code registry and the stop registry, because they
    are memory
- **every file descriptor this session opened** — the control connection's, which the
    reader and the writer share, and the two of the socket pair the reader thread is
    woken through. once the trace stream has been watched, its writer's three as well

and what it does not inherit is the thread that reads that connection. so a
forked child would be an armed debuggee that can write to the session socket and
can never be answered:

- `bpd_protocol` frames are length prefixed, and two writers interleaving
    mid-frame desynchronise the stream. the engine turns that into "the peer sent
    a message this build does not understand" — the debugger blaming its own
    protocol for the program having forked
- a child that reached a breakpoint would report a stop and then wait for a
    resume that no process is able to send. its own thread would be held for ever
    inside a callback

so a fork gets its own report, saying that the child was a copy of this process
and what became of the two things it inherited. with `debugChildren` **off** —
the default — that is: it gave the agent's monitoring state and this session's
connection up before it ran a line, and `bpd` is not debugging it as a session of
its own. with it **on** the second half is different, and
[the report carries which](#what-a-report-claims-about-a-child-being-debugged) so
that the sentence and the session that joins cannot contradict each other

### the child stops being a debuggee

this is what a fork does **unless [`debugChildren`](#a-child-that-is-debugged)
was asked for**, and it is the default. that report is only true because of what
the child then does, which is: give the whole session up, before `os.fork()` has
returned to python, and run exactly as it would have if the program had never
been launched under `bpd`

it is arranged with `os.register_at_fork(after_in_child=…)`, registered once from
the agent at attach, in the same call as the `before` and `after_in_parent`
handlers [below](#the-parent-is-not-left-multi-threaded-either) — one
registration, so cpython decides their order relative to each other rather than
anything here. `os` is already imported — the entry point uses it to take `bpd`'s
own variables back out of `os.environ` — so this adds nothing to the debuggee's
`sys.modules`, and there is no python code in any of the three: they are native
functions the interpreter holds references to

**not `pthread_atfork`.** a `pthread_atfork` child handler is called by the C
library from inside `fork()`, before cpython has put its own runtime back
together — the GIL, the import lock and the per-interpreter locks are in whatever
state the fork left them, and every call this handler has to make is a call into
the interpreter. taking the reader thread off is no such call, and
[is done there](#the-window-and-what-arrives-in-it). cpython runs `after_in_child` from `PyOS_AfterFork_Child`,
*after* reinitialising all of that and *before* `os.fork()` returns, which is the
one place where both halves of the job are possible. it also has an order
relative to cpython's own handlers, which `pthread_atfork` does not

what the handler does, in this order:

1. **gives up the session.** from that instruction on nothing in the agent
    writes a frame: the one place a frame is written checks it first
1. **closes the descriptors it inherited** — see below
1. **replaces the cells the session's state lives in**, so that the child can use
    them again without waiting on a lock a thread the fork did not keep was
    holding — see below
1. **takes the tool off the process.** the local events on every code object the
    session armed, then the global events, then the callbacks, then the tool id
    itself. all four, because they are independent: `free_tool_id` explicitly
    does *not* clear events, so an id handed back with local events still set on
    it is an id the next tool to claim it would receive this session's
    breakpoints on

the code objects it clears come from the one place `set_local_events` is called,
so that set is complete by construction rather than by every part of the agent
that arms one remembering to say so. it is not `sys.monitoring.clear_tool_id`,
which does all four in one call and arrived in 3.14: the minimum here is 3.13,
and a second mechanism for the newer release would be two things to keep true
instead of one

a child of a child inherits the handler as well, and it is idempotent — the
second run finds the session already given up and returns

### why the descriptors are closed, and what closing them does to the parent

a socket is closed when the **last** descriptor referring to it is. a fork copies
the descriptor *table*, so parent and child hold separate entries pointing at one
open socket, and a child that kept its copies would hold this session's
connection open for as long as it ran — the engine would go on waiting to read
from a debuggee that had exited, on a connection whose only remaining owner is a
process it is not debugging. every worker pool and every reloader has exactly
that shape, and
`a_child_that_outlives_its_parent_does_not_hold_the_session_open` is what proves
it

closing them in the child does **nothing** to the process it was forked from. the
parent's own entries are untouched, and no FIN is sent while it still holds them
— measured against a real socket, and pinned by
`a_fork_leaves_the_parents_session_exactly_as_it_was`, which has the parent reach
a breakpoint after the fork and read its own tool id back

### what cpython counts, and when

the reader thread is joined on the way into the fork so that it happens on a
single-threaded process. until [python/cpython#137109][counts] cpython counted the
process's threads **after** the `after_in_parent` handlers, so a program that started
its threads again there was warned about threads that were not on the process when it
forked. it is fixed in main and backported to 3.13 and 3.14: measured, 3.13.5 counts late and
3.13.18 and 3.14.10 do not

an interpreter without the fix counts the agent's reader thread, which is back by then,
and the debuggee records a `DeprecationWarning` a bare run does not:

```text
bare       as launched: []
under bpd  as launched: ['DeprecationWarning']
```

there is nothing bpd can do about that from inside the fork: nothing of its own runs
after that count, and a program left without a reader until something did could be
asked nothing meanwhile. `attach::stand_down_for_a_fork` **joins** the thread rather than signalling it and
leaving it, and the join waits for the kernel as well as for `pthread_join` —
[below](#the-parent-is-not-left-multi-threaded-either) — because that is the
only thing that says the operating system thread has gone, which is what
cpython counts

a joined thread of the **program's** own has no such wait, and linux counts one
for a moment after `pthread_join` has returned. that is a second way for the
same fork to be counted differently from run to run, and it is the program's
thread, on both runs, so bpd has nothing to take away

`a_program_that_forks_records_exactly_the_warnings_it_would_have` forks three
times: once as launched, once with a thread of the program's own stopped in a
handler, and once with one it never stops. **the first two are where that race
lives** — their only extra thread is one a before-fork handler joined, so what
they report is when cpython counted, not what bpd did. measured on one ubuntu
job across three runs: bpd warned and the bare run did not, then the reverse,
then neither

so those two lines are compared with the `DeprecationWarning` taken out of both
sides. any *other* warning still fails, the third fork — where the program
really is holding a thread — is compared exactly, and the agent's one extra
thread at every fork is asserted out of `/proc/self/status`. an interpreter with
the cpython fix has no race here at all; one without it cannot be made to answer
the same way twice, and a release does not turn on a coin flip

that test also **asserts the reader thread is there**, out of
`/proc/self/status`: one thread bare, two under bpd. without it a debuggee that
happened to be single-threaded would record the same warnings for a reason that
has nothing to do with the debugger, and the comparison beside it would be a
coincidence rather than a result

the agent has one more thread when a client is watching
[the ui recompose](basedpython-ui.md): the one that writes the trace stream,
which is put on the process by the first watch and never before. it goes the
same way in the same places — `stream::stand_down` joins it after the reader,
inside `fork()`, and `stream::resume_writing` starts it again in `after_in_parent` —
with whatever it had queued still queued for the next writer, so the count
cpython takes is unchanged by a watch. a forked child starts with the watch off
and a queue of its own

[counts]: https://github.com/python/cpython/issues/137109

### the handler takes no lock at all

a fork keeps only the calling thread, so a lock another thread held at the
instant of the fork is one the child's copy would wait on for ever — and unlike
almost everything else in the agent, that is not something the GIL rules out. the
reader thread is still on the process at the copy
[while a thread is held](#the-window-and-what-arrives-in-it), and it takes the stop
registry and the writing end to answer what it reads, and never the GIL. and the
**program's** threads are on it: one inside `send` holds the writing end across a
socket write, and one registering a stop holds the stop registry. on a gil build
`os.fork()` holds the GIL and so do both of those, which keeps them apart. on a
free-threaded build nothing does

measured on 3.14t, and the measurement is the reason this is written down rather
than assumed either way: with the stop registry deliberately held for twenty
milliseconds by a thread registering itself, two hundred forks all **waited**,
and not one child inherited a locked table. so a free-threaded `os.fork()` does
appear to wait for the threads attached to the interpreter, and the hazard is
not reachable through a program thread on 3.14t today

that is an observation about one interpreter, not a guarantee. nothing in the
language reference or in PEP 703 promises it, a release could narrow it, and it
covers only threads the interpreter can see. relying on it would be the agent
being correct because of something it does not control, in the one place a wrong
guess is a debugger that hangs — so the agent does not rely on it, and what
follows is why it does not have to

so nothing the handler does takes one:

- the descriptors are closed **by number**. their owning values are unreachable
    in a forked child anyway — they are behind the locks in question, or on the stack
    of a thread that did not survive
- the code objects to clear come from an **immutable snapshot behind an atomic
    pointer**, republished by the one place `set_local_events` is called whenever
    the set changes. what the child reads is whatever was published at the instant
    of the fork
- the snapshot is deliberately a **superset** of what is armed rather than
    exactly it: a code object joining the set is published before the interpreter
    is told and one leaving it afterwards, so a fork landing between the two finds
    a code object listed that has nothing on it. clearing that one is a no-op,
    where losing one that really was armed would not be
- the writing end, the reader and the stop registry are **replaced rather than
    emptied**, one atomic store each. see below

### the cells a child replaces

the three pieces of state a session keeps are not `static Mutex<T>`. each is a
`ForkCell`: an atomic pointer to a `Mutex<T>` on the heap. giving one up is a
store of null, and the next use makes a fresh one — so a child never takes a lock
to stop using what it inherited

| cell              | what a thread could be holding it for                          | what the child gets          |
| ----------------- | -------------------------------------------------------------- | ---------------------------- |
| the writing end   | a frame being written to the session socket                    | nothing connected            |
| the reader        | a concurrent fork standing the reader thread down              | no reader, and none to start |
| the stop registry | a thread registering itself as held, or the reader finding one | no thread held               |

**the cell that is given up is not freed.** either reason on its own is enough:
its mutex can be locked by a thread the fork did not keep, and destroying a
locked mutex is undefined; and what it holds owns the descriptor *numbers* the
handler has just closed, so dropping it would `close(2)` a number the child has
since recycled — the debugger closing a file the program opened. what leaks is
one box per fork, in a process that was about to allocate anyway

**the stop counter is not one of them.** it lives outside the table it numbers,
in an atomic, and a forked child **keeps** it. that is not a claim that two
processes cannot land on the same number — counting on from the same place, they
can. what inheriting removes is the collision that resetting to one guarantees: a
child starting again at one reissues, immediately, numbers its parent has already
reported. that a number can still name a stop in two sessions is why a stop is
named by the session it arrived on — see
[sessions](sessions.md) — and why a request naming a number that two sessions
hold is refused rather than answered from whichever is nearest

the mechanism is pinned by the `ForkCell` tests in the agent, which abandon a
cell that is **locked** and require the replacement to be a different cell that
locks. what drives it against a real interpreter is
`a_child_forked_while_threads_are_registering_stops_runs_to_the_end`: three
threads go round a breakpoint as fast as the session resumes them while the main
thread forks two hundred times, and every child leaves the loop, runs off the end
of the program and out through the agent's exit path — which reads the stop
registry it inherited. a child that inherited a locked one waits there for ever,
and its parent waits for it in `waitpid`

that test does **not** fail on today's interpreters without the cells, and it is
worth saying why rather than leaving it looking like coverage: the fork waits for the
program's threads, as above, and the reader has the table for a moment a fork seldom
lands in. what it does catch
is the child no longer having a special case — the exit path used to return early
in a forked child precisely because the registry was not safe to read there, and
now it reads it like any other process

### only the process that attached reports

the audit hook is inherited by a forked child too. it compares the pid against
the one recorded at attach and stays silent when they differ, so a child never
writes into the parent's socket. a child that opened a session of **its own**
records itself instead, because its children are then its session's to report

the consequence is stated rather than hidden: an `os.exec` performed **inside** a
forked child is not reported, and the `os.fork` that made it is. `os.spawnv` is
the shape that produces it

### what a forked child can tell

nothing. `a_forked_child_sees_exactly_what_it_would_have_seen_without_the_debugger`
runs one program twice — once bare and once under `bpd`, with a breakpoint armed
on a line the child runs — and requires the two children's records of
`sys.monitoring.get_tool`, `get_events`, `get_local_events`, `sys.argv`,
`sys.path[0]`, `__name__` and `__file__` to be identical

### the parent is not left multi-threaded either

the agent reads the control connection on a thread of its own, and since 3.12
cpython counts the process's **operating system** threads at `os.fork()` and
raises a `DeprecationWarning` when there is more than one. that thread is
registered with nothing, so `threading.active_count()` is `1` and
`threading.enumerate()` is `['MainThread']` under `bpd` exactly as bare — the
count cpython takes is the one place it shows

it is not a matter of output. this program

```py
import os, warnings

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)
print([w.category.__name__ for w in caught])
```

prints `[]` bare. under `bpd` it printed `['DeprecationWarning']` — the program's
own recorded data, differing — and it prints `[]` now. so it is the same class of
thing as every other assertion in `crates/bpd/tests/launch_parity.rs`, and that
is where
`a_program_that_forks_records_exactly_the_warnings_it_would_have` now lives. it
compares what the program recorded, not what reached stderr, and it forks a
second time with a thread the program started itself — which has to warn on both
runs, or the first comparison is being made against an interpreter that stopped
counting

**the warning is taken away by taking the thread away.** the count keys on the
threads alive at the instant of the fork and not on whether the process ever had
one, so a thread that is not running then does not produce it. the reader thread
is stood down inside `fork()` itself, by a `pthread_atfork` handler, and started
again by an `after_in_parent` one beside the `after_in_child` above. a `before`
handler counts the fork, and takes off the thread that answers a running program,
which can need the GIL that only python can give back. where cpython
takes the count, on a release with
[the fix](#what-cpython-counts-and-when), was measured from both sides, on 3.13, 3.14,
3.15 and a free-threaded 3.14 — a thread stopped in a `before` handler is not counted, and
one started in an `after_in_parent` handler is not counted either

the thread is **joined**, not signalled and abandoned, and on linux the join
waits for the kernel too. `pthread_join` returns when the kernel clears the
thread's id at exit, and the kernel takes the thread out of the count cpython
reads from `/proc/self/stat` a little later in the same exit. measured in a
container with two cpus: 53 of 20000 joins were still counted the moment
`pthread_join` returned, and 158 of 20000 with the cpus busy. ci found it as
`a_program_asked_about_while_it_ran_forks_as_it_would_have` failing on a loaded
ubuntu runner, with the thread that answers a running program joined and still
counted. so every thread of the agent's is started and joined through
`own_thread`, whose join then waits for `/proc/self/task/<tid>` to be gone — the
kernel lowers the count before it unhashes the thread, under one lock

this is the mechanism rather than the instance: `os.forkpty()` warns the same way
and runs the same handlers — measured — so it is covered by the same registration
rather than by a second one

#### the window, and what arrives in it

between the reader being stood down and `after_in_parent` nothing is reading the
connection, so nothing that a fork can wait for may be waiting for the reader.
the reader was stood down in the `before` handler once, and two things were:

- cpython takes the import lock **after** the `before` handlers. a thread held
    while it owns that lock, at a breakpoint or by a pause that caught it inside an
    import, was never let go: the resume was not read, the fork never came back, and
    bpd going away was not noticed either
- a program bpd attached to registered its own fork handlers before the agent did,
    so its `before` ones run after the agent's and its `after_in_parent` ones ahead
    of it. a breakpoint in one, or a lock one of them wants that a held thread has,
    ended the same way

so it is stood down at the last moment there is, inside `fork()`, when cpython has
its locks and every `before` handler has returned. and it is on the process
**whenever a thread is held**: a fork leaves it there while another thread is
held, and a thread that is about to be held while a fork has it off puts it back.
the program records what it would have anyway, because a held thread is another
thread of its own, and one held inside its own fork's handlers is held before the
count or after it. `forks::Held` is what keeps that, for the thread that writes the
trace stream too, and the tests are
`a_thread_held_with_the_import_lock_is_still_answered_while_a_fork_waits_for_it`
in `crates/bpd_engine/tests/forks.rs` and the ones on fork handlers in
`given_back.rs`

the thread that answers a running program is not put back for a held thread. it is
taken off in the `before` handler because that can need the GIL, and there would be
no taking it off again at the copy. so what it was still to answer is answered by the
held thread, which matters because an engine waits for one answer before it asks for
anything else, the resume included. with nothing held, a question asked of the
program while a fork waits is answered when the fork is over

a **forked child** has no session from the first instruction it runs, which the same
`pthread_atfork` says for it. the program's own `after_in_child` handlers can run
before the agent's, and one that reached a breakpoint used to report it on the
parent's connection and wait there for a resume that nothing could send it. so a
breakpoint in one of those does not stop, whether children are debugged or not: the
child's own session begins in the agent's handler. nor is the child's world stopped
because its parent's was. the threads that would have let it go are not in it, and a
child forked out of a native call while the world was stopped used to park at its first
line for ever

a copy made by C code that tells python nothing, through `ctypes` or an extension, runs
no handler of python's. it has no session either. when it was made during a session, or
while one was being given back, nothing there can give up what it inherited, so an attach
to it is refused and says so. a copy of a program that had been given back has no session
to give up, and can be attached to

a request that arrives in the window **waits in the kernel's receive buffer** and is read
afterwards. that is true because of where the reader is allowed to stop: it
waits with `poll` on the socket *and* on a wakeup, and standing down wins over a
frame that has begun to arrive — so it only ever stands down **between** frames,
never owning part of one. nothing is dropped, and a length-prefixed stream that
no reader has half-consumed cannot desynchronise

the engine is not asked to know about any of this. it writes when it has
something to say and the bytes wait

#### a stop in flight

a thread held at a breakpoint is held with the GIL released, so a fork on another
thread neither waits for it nor disturbs it, unless the held thread has the import
lock. the resume it is waiting for is read at once, because the reader stays on the
process while a thread is held.
`a_thread_held_at_a_breakpoint_is_still_answered_while_another_thread_forks` is
what says so — it holds a worker on a breakpoint, has the main thread fork over
and over until the test releases it, and walks the stack and evaluates in the
middle of that

the reader is joined on the forking thread **with the GIL held, and it is not
given back**. all it takes is a socket write and a join, and neither they nor
anything the reader does needs the interpreter, which is stopped by then on a
free-threaded build. releasing the GIL would put a wait for it inside `os.fork()`
that a bare run does not have, where a C extension holding it elsewhere could hold
the program's fork up

#### two threads forking at once

a fork counts rather than flags, and the reader goes back on when the **last**
fork in flight is through. so a fork that starts while another is still going
still finds the thread gone, instead of finding it just restarted by the other
one's `after_in_parent`

whether there is a session to stand down for is asked once per fork, in
`before`, and `after_in_parent` does what `before` decided. a program bpd
attached to can be given back between the two, and can be attached to between
them. asking twice left a fork counted that was over, and the next session was
never answered; or put back what had not been taken off, which raised into the
program. both measured on 3.14

the child of such a fork replaces what it inherited whether or not there was a session
left to give up. one that did not was attached to and never answered, because the fork
was still counted in it — measured on 3.14. what its parent's session had set is put back
when a session of the child's own begins, so none of the parent's breakpoints are in it. and
a child forked once its parent has begun to be given back gets no session of its own,
whatever child debugging was set to, and none of the variables that have what it starts look
for one

#### if it cannot be started again

then the session is over — nothing can answer a stop or deliver a resume — and
the program would carry on undebugged. so it does not carry on: the agent writes
the reason to stderr and exits, the same answer this project already gives when
the debugger disappears mid-session. a debuggee running unobserved after the
thing watching it has gone is the outcome that is refused

#### what is left, and is not claimed away

arming a **pause** needs a thread of the agent's own for the length of one
arming, because the reader must not block on the GIL. a fork landing in that
window still finds a second thread and still warns. it is not waited for, and
that is deliberate rather than unfinished: it is a thread that is waiting for the
GIL, so waiting for it inside `os.fork()` would make the program's fork depend on
the GIL becoming free — and a C extension holding the GIL while it waits on the
forking thread would then deadlock. a warning that a debugger's own explicit
interrupt raced with a fork is a smaller thing to be wrong about than a fork that
never returns

## where the report comes out

the same fact, in the three places, from one sentence written once in
`bpd_core::Spawn` — so a person and an agent looking at the same session read
the same words:

- **the CLI** — on stderr, prefixed `bpd:`, as it happens. it is the debugger
    talking and not the program, and a supervisor that starts a child and then
    waits for ever never reaches an end to report at
- **DAP** — an `output` event on the `console` category. `console` and not
    `stdout`, because the program did not write it. it carries no `source` and no
    `line`: the hook sees what the program asked the operating system for, not
    where it was asked, and a location taken from whichever frame happened to be
    running is a location nobody can act on
- **MCP** — a `spawned` key on the answer of the call the program was running
    during. a session that joined is a separate key, `attached`, because it is a
    separate claim: `spawned` says a child exists, and `attached` says one is
    **held** and waiting to be told what to do. this server writes nothing that is not an answer, so there is no
    event to correlate. beside the sentence it carries the event, the executable,
    the arguments, the verdict, `certain`, and `taking_up` — an agent that
    assumed the wrong one of those would either set breakpoints in a child
    nothing will stop, or decline to set them in one that is held waiting for
    them

## what a program can still not tell

the guarantee that a program cannot tell it is being debugged is unchanged, and
it is unchanged **as tested** rather than as claimed:
`a_program_that_watches_its_own_audit_events_sees_exactly_the_ones_it_would_have`
in `crates/bpd/tests/launch_parity.rs` runs a program that installs its own
audit hook, records every event it receives, and starts two children — once
bare and once under `bpd`. the two streams are compared

cpython exposes `sys.addaudithook` and `sys.audit` and **nothing that enumerates
the installed hooks**, so there is nothing to read `bpd`'s out of. the test
asserts that too, so that a future release growing such a call fails here rather
than quietly ending the guarantee

the environment and `sys.path` are untouched by any of this. **noticing** a child
adds no variable, no path entry and no module, and neither does debugging a
forked one. what does is debugging a child that was `exec`'d, which is the one
feature in bpd a program can see and is enumerated in
[what a program can tell](#what-a-program-can-tell-with-child-debugging-on)

the fork handlers are the same shape: cpython exposes `os.register_at_fork` and
**nothing that enumerates what has been registered**, so a program cannot read
`bpd`'s handlers out either. what a program records around its own `os.fork()`
is compared both ways above, and the one case that is still not equal is named
there

what a debuggee does have is **open file descriptors a bare run does not** — the
control connection's two, and the two of the pair the reader thread is woken
through. a program that walks its own `/dev/fd` sees them. that is the session
itself rather than anything on this page, and it is the one fingerprint that
cannot go while the agent is talking to an engine at all

## a child that is debugged

**off by default, and it stays off.** a debugged fork *stops*, and a setting
that produced stopped processes without being asked for would be a debugger that
hangs programs by default. debugpy defaults its equivalent to on and that is the
one thing in its design not to copy

it is `bpd_core::Request::DebugChildren`, reached as the `debugChildren` field
of a DAP launch configuration, as MCP's `debug_children` tool, and as
`bpd launch --debug-children`. what comes back is what the **agent** says is
set, read off the process that will make the child rather than echoed from the
request

### what `bpd launch --debug-children` does with one

it **says where the child is and lets it go**, and then waits for it. that is
the honest answer for a front end with no ui: `bpd launch` sets no breakpoints
and has nothing to hold a program in, so a child left held would be waiting for
a resume nobody in this process can send — which is the hung program DAP refuses
`debugChildren` to avoid when a client cannot take a second session

so every session is driven the same way, in a rotation: resume whatever it is
holding, wait a turn for what it does next, move on. a rotation rather than one
wait, because a supervisor blocked in `waitpid` on a child that is held would
otherwise be waited on for ever while the child waits to be let go — the two
deadlocks meeting in the middle. what a person sees is three lines:

```text
bpd: the program started a python child, running the interpreter this program is running. bpd was asked to debug this program's children, so the child is entered at its own interpreter's startup and held before it runs a line of its program. the session that joins is what says it arrived. a child that reaches the agent and cannot be debugged says so on its own stderr and runs as it would have without bpd, and one started with `-E`, `-I` or `-S` reads neither `PYTHONPATH` nor `site` and so never reaches the agent at all (_posixsubprocess.fork_exec: …)
bpd: session `3f9a0c12-2` joined — a child of this program is being debugged, and is held before it has run anything
bpd: session `3f9a0c12-2` is held — started by pid 2306, at its own interpreter startup — none of its program has been compiled yet, so it has no line and no stack. `bpd launch` has nothing to hold a program in, so it is let go
```

the session is named by its handle, as everywhere a session is shown. `bpd
launch` takes no session as input — there is nothing on the command line to
pass one back to — so here it is only a name, and it is the same name the DAP
adapter's `bpdSession` and the MCP server's `session` take: a person reading
this line and an agent holding the handle mean one session by it

the three agree, and that is the point of the first one carrying `taking_up`
rather than each front end patching the words on the way out. it used to end
`bpd is not debugging it` whatever the setting was, so this same run printed a
denial and then printed the session joining a line later — see
[what a report claims about a child being debugged](#what-a-report-claims-about-a-child-being-debugged)
for what the sentence claims now and what it deliberately does not

**it returns when every session has ended**, not when the launched program has,
and it exits with the launched program's code. leaving earlier would close the
connection to a child that is still running, which the agent reads as the
debugger vanishing and answers by ending the process — the debugger killing a
program it was asked to watch. so a child that outlives its parent keeps
`bpd launch --debug-children` alive with it, which a bare run does not do and is
the one difference this flag makes to when the command returns

the flag goes **before** the program, like `--python`: everything from the first
positional on belongs to the program

#### a child that arrives after the last session has ended

it cannot be one that is left held, and the reason is where a session is
accepted: the engine takes a connection off the listener from **inside a wait**,
and a wait is only ever made on a session that is still open. so a child the
engine has taken is a child in `sessions()`, and the rotation drives every one
of those to its end before this command returns

a child whose connection had not been taken by then is not attached to anything.
it is waiting for a handshake, and when this process exits it gets what any
child that cannot reach the debugger gets: a line on its own stderr naming the
endpoint and the failure, and a run with the tool taken off it —
[if it cannot reconnect](#if-it-cannot-reconnect) is the same path

the shape that produces one is a double fork: a child that forks a grandchild
and exits before the grandchild's connection is taken. what it costs is a
grandchild that runs undebugged and says so, which is a stated limit rather than
a process nobody can resume

**one setting, two mechanisms.** there is one question a user asks and two ways a
child comes into being, so they are set together and never apart — a debuggee
where one was on and the other off would debug half the children a program makes,
and which half would depend on a start method the user did not choose. what
follows is the fork; [a child that is `exec`'d](#a-child-that-is-execd) is the
other half

### a fork needs nothing it was not born with

a fork inherits memory, so the endpoint and the token the child presents are the
ones its parent was given — held in a `OnceLock` since attach. **no environment
variable, no `sitecustomize`, no path entry, and no file.** every assertion in
`crates/bpd/tests/launch_parity.rs` is untouched by this feature, including the
two that compare the whole environment and the whole `sys.path` against a bare
run

the setting reaches the child the same way, and it has to have been set
**before** the fork: `after_in_child` runs inside `os.fork()`, on the only
thread the fork kept, with nobody left to ask. it is an atomic, read without a
lock, for the reason everything else that handler touches is

### what the handler does instead of disarming

the same first two steps — give the inherited session up, close its
descriptors, replace the cells — and then, instead of taking the tool off the
process:

1. **open a connection of its own**, to the endpoint it inherited, presenting
    the token it inherited. that is a new descriptor rather than a second owner
    of its parent's: the inherited ones were closed first, so there is no instant
    at which this process holds a writable handle on a socket it does not own
1. **record itself as the process that reports children**, so that its own
    subprocesses are its session's to report. the audit hook compares the pid
    against the one recorded at attach, which is what kept a detached child off
    its parent's socket
1. **report a stop and hold there.** measured on 3.13, 3.14, 3.15 and a
    free-threaded 3.14: in `after_in_child` the python frame chain of the
    `os.fork()` caller is intact and `sys.monitoring.get_tool` still names this
    tool — so the child has a stack to walk and a breakpoint table it inherited,
    and the line that forked is where it is held. one forked in the middle of
    [a restart](jumps.md#the-other-tools-of-a-program) is held there too, and its stop
    names the function that was being restarted, because until it lands its frames are
    where the restart sent them

the reason is `StopReason::Forked`, carrying the file, the line and the
**parent's pid**. it is the child's `Entry`: nothing of the child has run but
fork handlers registered before the agent's. the
parent's pid is on it because the two sessions are otherwise unrelated numbers,
and a client shown two with nothing between them cannot tell which program made
which

the stop **number** is not 1. the counter lives outside the table it numbers and
is inherited, so a child carries on from where its parent had got to — a child
starting again at one would reissue, immediately, numbers its parent has already
reported

### a fork of a fork

the handler is inherited by every generation, and a child that opened a session
of its own is a debuggee like any other: its own fork is a third session, held
at the line **it** forked on. `debugChildren` reaches it because the atomic is
inherited too, and on DAP because the `startDebugging` configuration is written
out of the parent's — so the child's session carries the same settings, this one
among them

### a child forked from a thread

a fork keeps only the thread that called it. when that is the main thread, the child
ends as any program does: it runs off the end of `main`, and the interpreter is
finalized. when it is another thread there is no `main` under it to return to, and the
child ends **when its last thread does**. measured on 3.13, 3.14, 3.15 and a
free-threaded 3.14: the status is 0 whatever the thread ended in, `sys.exit(3)`
included, no `atexit` function runs, nothing python had buffered is written, and what
C's stdio had buffered is. a thread the child started itself, a daemon one included,
runs to its own end first

the agent's threads are threads of that process too, so with child debugging on they
were the last ones, and the child never ended: its parent waited in `waitpid` for ever.
so the agent leaves. once the thread the session was opened on has ended, the thread
that reads the connection looks every 10ms at how many threads the kernel has on the
process, and when all of them are the agent's it finishes what was queued, says what the
end of a program says, and returns. that is the last thread ending, so the process ends
the way it would have, up to 10ms later, and the session is reported as over like any
other child's. bpd never calls `exit` for it, because that would be a guess at what the
ending does

the kernel is asked because the last thread can be one that never touched python.
nothing is looked at while that thread is alive, so a program that ends by returning
from `main` pays nothing for this

it is a rule about processes rather than about forks: a program `bpd launch` started whose
main thread ends itself with `pthread_exit` goes on until its last thread ends, and on
macos so it does under bpd. **on linux it is not known to**: `pthread_exit` unwinds the
thread's stack there, and a launched program's main thread has the agent's entry point on
its stack, which is rust and is not made to be unwound that way. a program `bpd attach`
arrived in has no frame of the agent's under it. where the threads cannot be counted — a
linux with no `/proc` — the process says so on its own stderr, prefixed `bpd:`, and does
not end by itself

with child debugging off there is nothing to do: a child that was let go of has no
thread of the agent's in it

### a fork that bpd's own evaluation makes

an expression evaluated at a stop can fork, and the child comes back out of it
inside the stop its parent is held at. the stop is the parent's and so is the
question, so **the parent answers and the child does not**. the child leaves the
stop and runs the program on from the held line, debugged or not. measured before
this: a child nothing debugged waited for the rest of its life for a request
nobody could send it, and a debugged one answered its parent's question on a
session where nothing had been asked

the same goes for a fork in the condition of a breakpoint. a child nothing
debugs is not held by it, there being nobody to let it go

### if it cannot reconnect

the child says so on its own stderr, prefixed `bpd:`, naming the endpoint and
the failure, and then does exactly what it does with child debugging off: takes
the tool off the process and runs undebugged. there is no other channel — the
connection it inherited has been closed and the one of its own is what failed —
and it is not silence

it is deliberately not the exit the agent takes when the debugger vanishes
mid-session. that rule is about a session that *existed* and was lost; this
child never had one, and killing a worker because the debugger could not reach
it would be the debugger changing what the program did

### what it costs, and is not claimed away

the child inherits the whole of the session's state, and that includes its
locks. the three the fork handler itself needs — the writing end, the reader,
the stop registry — are `ForkCell`s and are replaced rather than taken, so
reconnecting and stopping need no lock at all. what is **not** replaced is
everything the child goes on to use as a debuggee: the breakpoint table, the
code registry, the armed set. those have to survive the fork with their contents
— they are the point — so they cannot be abandoned

on a gil build `os.fork()` holds the GIL and so does every thread that could be
holding one of them, which keeps them apart. on a free-threaded build nothing
does, beyond the stop-the-world `os.fork()` was measured to perform there — and
that is an observation about one interpreter rather than a guarantee. it is the
same exposure any program has when it forks from a multi-threaded process, which
is why cpython reinitialises its own locks in `PyOS_AfterFork_Child`, and it is
stated here rather than left to be discovered

## a child that is `exec`'d

`subprocess`, `multiprocessing` with the `spawn` or `forkserver` start method,
`os.execv`, `os.posix_spawn` — all of them end in a **fresh interpreter** with
none of this process's memory in it. there is nothing for it to inherit an
endpoint through, so the agent has to be found through the only two things an
`exec` does inherit: the environment, and the file descriptors

### the mechanism, and why there is no second candidate

| option                               | reaches the child | what it costs                                                                                                                                                          |
| ------------------------------------ | ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `PYTHONPATH` + a `sitecustomize`     | yes               | inherited by **every** descendant, and visible                                                                                                                         |
| `PYTHONSTARTUP`                      | no                | interactive sessions only — not `-c`, `-m` or a script                                                                                                                 |
| `PYTHONPATH` + a `.pth` file         | yes               | the same inheritance, and it runs for every venv on the path                                                                                                           |
| an audit hook that rewrites          | not soundly       | it *can* rewrite a child's arguments — measured — but only through where cpython raises the event relative to where it reads the list back, which no document promises |
| monkeypatch `subprocess`             | yes               | what debugpy does, in `_pydev_bundle/pydev_monkey.py`, and ruled out by [python support](python-support.md)                                                            |
| `PYTHONEXECUTABLE` / a launcher shim | yes               | replaces the interpreter the program named, which is a lie about what ran                                                                                              |

so it is **`PYTHONPATH` plus a `sitecustomize`**. [launching](launching.md)
rejected a `sitecustomize` for the *parent* precisely because it is inherited by
every subprocess — and that inherited-ness is the property a child needs. the
rejection stands for the parent and is reversed for children, which is a
different decision about a different process rather than a change of mind

### what the file is, and where it lives

a few dozen lines, in a directory of its own holding nothing else, cached under
`~/.cache/bpd/children/<sha-256 of its bytes>/`. it reads three variables,
imports the agent, calls one function, and then runs the program's own
`sitecustomize` if it has one. every decision it could contain belongs in the
agent, where it is rust and is tested

that is a second staging cache, pruned by nothing, and it is `bpd cache`'s to
report and to clear along with the agents' — see
[the staging caches](caches.md#there-are-two-of-them). the entry does not stay
as it was staged: a child **imports** the hook, so cpython writes the bytecode
of it into a `__pycache__` there, one per interpreter that has run under it.
that is accounted for as part of the entry rather than treated as a surprise,
which is the one thing either cache holds that bpd did not write

it is **not** basedpython under `python/`: the architecture invariant puts a
python layer there when it is more than about a dozen lines, and this is under
that. it is also the one file in the tree that has to be readable by an
interpreter bpd was not built for, because a program can start any python — and
what it prints when the agent will not import into one is the whole of what a
user has to act on

it goes **first** on `PYTHONPATH`, and it steps aside. `site` imports one
`sitecustomize` — the first the path finds — and a program can have one of its
own: on the `PYTHONPATH` it was started with, in its venv's `site-packages`, in
a distribution's stdlib. whichever of the two comes first is the only one that
runs, so bpd's is put where it is certain to run, and then it runs the
program's own itself: it takes its directory off the path for one import and
imports `sitecustomize` again, which reaches exactly what the interpreter would
have reached without bpd, and leaves that module under the name.
`a_child_whose_program_has_its_own_sitecustomize_is_entered_and_runs_it_too`
puts one on the parent's `PYTHONPATH` and requires both to have happened

the directory holds one file, so being first shadows nothing but
`sitecustomize` itself, and that one is run rather than shadowed. the agent's
own staged directory is the other thing prepended at launch, and
`a_program_that_reads_its_own_import_path_finds_no_debugger_on_it` is what keeps
that one out of the program's sight

what this cannot reach is a child whose program **builds** a `PYTHONPATH` of
its own with a `sitecustomize` ahead of bpd's, rather than inheriting the
variable. nothing bpd writes into an environment can come before what the
program writes into it afterwards. such a child runs as it would have, and is
reported and not debugged — the same shape as a child started with `-S`

it is idempotent. the same directory is on the **parent's** `sys.path` too, so a
program that does `import sitecustomize` by hand reaches the child entry point in
a process that already has a session — and it returns, because the first thing it
asks is whether this process has one. a child of a child is a different
interpreter, has no session, and attaches

### the token is not the session's

the session token is taken out of the environment before a line of the program
runs, and it has to stay out: anything that can read a process's environment
could otherwise write frames into the session bpd is already answering. so a
child is given a **different** secret, `BPD_CHILD_TOKEN`, whose whole power is to
*open* a session. the engine's listener accepts either, and what a connection
becomes is the same

it is **not rotated per child**, and that is a limit rather than an omission:
`subprocess` builds the child's environment block before the audit event is
raised, so the only way to give each child its own would be to rewrite that block
from a hook — the undocumented path ruled out above. for as long as child
debugging is on, any local process that can read this debuggee's environment can
open a session on its listener. it cannot reach the session bpd is already
holding

### where the child is held

at its own interpreter startup, from `site`, before `__main__` exists and before
a line of its program has been compiled. that is `StopReason::Started`, carrying
the pid of the process that started it, and it carries **no file and no line** —
the only python running is bpd's own hook, and reporting that as the program's
location would be the debugger pointing at itself. the stack is **empty** for the
same reason, and that is the truth about a process that has not begun its program

so it is the child's entry stop. a breakpoint set there is bound when the child
compiles the file, which the agent announces while the child runs, exactly as it
does in a program that imports a module late

### what the interpreter raises before the program begins

between that stop and the child's program, the interpreter is still starting,
and it raises exceptions it catches itself. `site` goes on to look for a
`sitecustomize` past bpd's and, in most programs, finds none; then the
interpreter asks each path hook for an importer for the script, and `zipimport`
and `FileFinder` refuse a plain file by raising. measured on 3.13, 3.14 and
3.15:

| raised                                                 | out of                                    | caught by             |
| ------------------------------------------------------ | ----------------------------------------- | --------------------- |
| `ModuleNotFoundError: No module named 'sitecustomize'` | `_find_and_load`                          | bpd's `sitecustomize` |
| `ZipImportError: not a Zip file`                       | `zipimporter.__init__`, called from C     | `pymain_get_importer` |
| `ImportError: only directories are supported`          | `path_hook_for_FileFinder`, called from C | `pymain_get_importer` |

each leaves a frame with nothing of the program beneath it, which is the shape of
an exception leaving the program, and a child debugged with the `uncaught` filter
stopped three times on them before its program had run a line. there is no
program yet, so none of them is the program's: cpython says when there is, by
raising `cpython.run_command`, `run_file`, `run_module`, `run_startup` or
`run_stdin` as it starts running it, after all of the above. bpd's audit hook is
on by then, and until it has seen one of those an exception leaving a frame is not
reported as uncaught. every other process has begun its program by the time bpd is
in it. `a_child_stops_only_on_what_its_program_lets_out_and_not_on_what_startup_catches`
is the test, and
`every_event_the_program_begins_with_is_one_cpython_raises_on_every_release`
fails if a release stops raising one

### a child that is not python, and a grandchild that is

a child that is **not** python — the `/bin/sh` behind `shell=True`, `git`, `ls` —
inherits the variables and **ignores** them, because nothing but an interpreter
reads `PYTHONPATH`. that is inert

a **grandchild** that is python inherits them too and attaches. say plainly which
that is: it is **the feature working through a shell**, not a surprise.
`sh -c "python worker.py"` really is a python child of this program, and it is
one the audit hook's report deliberately cannot see — [what rule three
deliberately does not do](#what-rule-three-deliberately-does-not-do) says why.
so a program whose children are debugged will find its python descendants
debugged however deep the shell is, and a program that wanted only its immediate
children debugged has no way to say so

an interpreter started with `-E`, `-I` or `-S` reaches none of it: the first two
ignore `PYTHONPATH`, and the third does not import `site`. a child of one runs
exactly as it would have, and is reported and not debugged

### what a debugged child gains

`bpd_agent` and `sitecustomize`, and nothing else — compared against a child of
the same program run with `debugChildren` off, in
`a_debugged_child_gains_exactly_the_modules_that_are_written_down`. the
**parent's** list did not move: the directory holding `sitecustomize` goes on the
parent's path after `site` has already run, so the parent never imports it

## what a program can tell, with child debugging on

this is the one feature in bpd that a program can notice, and the rule is written
into the tests in both directions rather than into a paragraph:

> a program run under `bpd` cannot tell it is being debugged. a program run under
> `bpd` **with child debugging asked for** can — it has `PYTHONPATH` beginning
> with a directory holding a `sitecustomize`, three `BPD_CHILD_*` names, and
> exactly one extra `sys.path` entry, which is the last one. it can see nothing
> else, and off is the default

- the **off** case is `a_program_that_reads_its_own_environment_finds_no_debugger_in_it`
    and `a_program_that_reads_its_own_import_path_finds_no_debugger_on_it` in
    `crates/bpd/tests/launch_parity.rs`, which compare the whole environment and
    the whole `sys.path` against a bare run. neither moved by a byte when this
    landed
- the **on** case is `a_program_whose_children_are_debugged_can_tell_and_only_that_much`
    beside them, with an enumerated list of four names and a reason each. a fifth
    name fails there

`sys.path` gains the directory as well as `PYTHONPATH`. the two have to agree: a
`PYTHONPATH` naming a directory this interpreter's `sys.path` does not have is a
lie about this process, and programs read it back — several rebuild the variable
out of `sys.path`, which would drop the channel on the way to a child. where it
sits differs, and for a reason each: **first** in the variable, because a
child's `site` imports the first `sitecustomize` it finds and it has to be
bpd's; **last** in this interpreter's own path, whose `site` has already run,
because anywhere else would be a directory searched before something of the
program's own for the rest of the process

turning it **off** puts all of it back, exactly: `PYTHONPATH` as it was, absent
if it was absent, which is not the same as set and empty

## what is not built

**a token per child.** see above: the environment block is fixed before bpd is
told a child is coming, and the only mechanism that could rewrite it is the one
this design rules out

**windows.** the mechanism is portable — `PYTHONPATH` and `sitecustomize` are not
posix, and every child there is `exec`'d because there is no `fork` to make any
other kind — so what is refused is not a thing that cannot work. `crate::children`
is `#[cfg(unix)]` and has never been compiled or run on windows, and a feature
nobody has seen work is one this project does not have

the refusal says exactly that. it used to end "debugging a child that was
**exec'd** is a different mechanism and bpd does not have it", which was true
when it was written and stopped being true when that mechanism was built — a
refusal whose reason is false is worse than one with no reason, so it now says
the mechanism exists, that it is unbuilt here, and that it is refused for want of
evidence rather than because it is impossible

**`multiprocessing` with `spawn` or `forkserver` on 3.13 is still not
*reported*.** that blind spot is about the audit hook and is
[stated above](#the-blind-spot-on-313-which-is-stated-rather-than-left-silent).
such a child is *debugged* on 3.13 exactly as it is on 3.14 — the environment
reaches it either way — it is only the notice that bpd cannot give
