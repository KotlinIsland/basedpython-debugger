# data breakpoints

a data breakpoint stops the thread that **writes** a value, wherever the write
is made, rather than a thread that reaches a line. it is built on cpython's dict
watchers — `PyDict_AddWatcher`, `PyDict_Watch` — so what it watches is one `str`
key of one dict, and what it can see is every mutation of that dict and nothing
else

that one sentence decides everything below: what can be watched is what is
stored under a key of a dict, and what is refused is everything that is not

## reaching it

both front ends reach the same two requests of the core, and the parity test
holds them to it

|                               | DAP                                             | MCP                                           |
| ----------------------------- | ----------------------------------------------- | --------------------------------------------- |
| name what to watch            | `dataBreakpointInfo`                            | `data_breakpoint_info`                        |
| set the whole set             | `setDataBreakpoints`                            | `set_data_breakpoints`                        |
| the stop                      | a `stopped` event with reason `data breakpoint` | the answer of the call that ran the program   |
| a place freed                 | a `breakpoint` event, `changed`, unverified     | `rebound_data_breakpoints` on the next answer |
| a write no thread is held for | an `output` event, category `important`         | `unheld_writes` on the next answer            |

a place is named in a frame of a **held** thread, either by an expression — a
name, `value.attribute` or `mapping[key]`, everything before the last step
evaluated as the program's own code — or by a scope, a name and the steps a
variables view was opened down. in DAP the second is a `variablesReference` and
a `name`, which is how an editor asks about a variable it shows; in MCP it is
`scope`, `name` and `path`. a path is walked again on the program as it is now,
and a step that no longer lands is said rather than guessed past

each step of a path names what it reaches the way python does: an attribute by
its name, an item of a list or a tuple by its position, and a dict's value by
its key's text — `{"hop": "value", "at": "timeout"}` in MCP. a dict's position
is not a name python has for anything, and it moves: an entry taken out and put
back goes to the end. measured before this rule, a path that went by position
reached `boxes["second"]` once `boxes["first"]` had been moved, and set the
breakpoint on an object the client never asked about. so a step through a key,
which has nothing but its position to go by, is refused, and so is a DAP path
through the value of an entry whose key is not a `str` shown in full. an
expression names either

the answer is a **place**: an id, `place-N`, the key, and what holds it — the
globals of a module, an instance of a class, a class, a dict. setting a data
breakpoint names that id, and a set that leaves a place out forgets it

in DAP the `dataId` is the place's id, `accessTypes` is `["write"]` and
`canPersist` is `false`, because a place is an object of this process and means
nothing in the next. the answer has `bpdName` too, what was asked about the way
python writes it — `config.timeout`, `boxes["first"].x` — since a client that
asked by `variablesReference` cannot tell the attributes it opened from the
entries. ids of data breakpoints and of source breakpoints are minted
from one counter, because a `breakpoint` event names a breakpoint by its id
alone. a data breakpoint sent again unchanged keeps its id. `asAddress`, `bytes`
and `mode` are refused by name — bpd watches a key, never an address or a range
of bytes, so `supportsDataBreakpointBytes` and `breakpointModes` are not
advertised. `hitCondition` is refused for the reason it is on a line breakpoint

in MCP ids are positions in the set, as they are for `set_breakpoints`, and a
hit condition goes across typed, as `hits`

## what can be watched

| target                                                                     | watched as                                                                                                  |
| -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| a global, a module-level name, a class-body name, an `exec` namespace name | the key in the frame's namespace dict. a name not yet bound is watchable too, and binding it is an addition |
| `o.x`, an ordinary instance                                                | the key `x` of `o.__dict__`                                                                                 |
| `C.x`, a class defined in python                                           | the key `x` of the dict behind the class's mappingproxy                                                     |
| `m.x`, a module                                                            | the key `x` of the module's dict                                                                            |
| `d["k"]`, a dict or a subclass of one that keeps `dict.__setitem__`        | the key `k` of `d`                                                                                          |

and what is refused, each with a reason that names the thing in the way:

| target                                                                                                  | why                                                                                                                                |
| ------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| a function's local, cell or free variable                                                               | since PEP 667 a function's locals are slots of its frame rather than keys of a dict, and cpython can watch a dict and nothing else |
| `o.x` where `x` is a property, a `__slots__` member or another data descriptor                          | a write calls the descriptor rather than storing under the name, so the key a watch would be on is never written                   |
| `o.x` where `o` has no instance dict                                                                    | there is no dict for the key to be in                                                                                              |
| `o.x`, `C.x` or `m.x` whose class, metaclass or module class has its own `__setattr__` or `__delattr__` | the store runs the program's code, which puts the value wherever it decides                                                        |
| `d["k"]`, or a name of a class body, where the dict's class has its own `__setitem__` or `__delitem__`  | the same, through `__setitem__`. `STORE_NAME` stores into anything but an exact dict through it                                    |
| an attribute of a builtin type                                                                          | the type is immutable, and nothing is ever stored in its dict                                                                      |
| an element of a list or a tuple                                                                         | cpython has no list watchers                                                                                                       |
| a key that is not a `str`                                                                               | matching a written key against it would run its `__eq__` inside the mutation                                                       |
| a key whose class is a `str` subclass that hashes or compares with code of its own                      | the dict compares it with that code, which bpd cannot run inside the mutation. watch it under a plain `str` key                    |
| a path through a mapping's key, or by a position into a dict                                            | a dict's order moves, so what is at the position now need not be what was shown there                                              |
| anything, on an interpreter whose layout bpd could not measure                                          | the callback reads the running frame and the thread's tracing depth from cpython's own structs, and says which it could not find   |
| a mapping that is not a dict, or a mappingproxy                                                         | only a dict can be watched                                                                                                         |
| an expression whose last step is a call, an operator, anything but a name, an attribute or a subscript  | it names a value rather than somewhere a value is stored                                                                           |
| a step of a path that no longer leads anywhere                                                          | every thread but the held one keeps running, so what was shown may have changed since                                              |

**a read is refused.** `read` and `readWrite` in DAP, `read` and `read_write` in
MCP, are answered with the breakpoint unbound and the reason: a dict watcher is
told about mutations and never about reads. the reads of a class's attribute are
what an [attribute breakpoint](attribute-breakpoints.md) stops on, set on the line
that declares it

**the place is fixed when it is named.** `a.b.c` watches `c` in the dict `a.b`
was at that moment, whatever `a.b` comes to mean later. an expression is
evaluated once, when it is asked about. assigning `o.__dict__ = other` moves an
object's attributes into another dict without cpython reporting anything, and
the watch goes on watching the dict it named

## the stop is made after the write

cpython calls a dict watcher from the **middle** of the mutation it reports: the
dict still holds the old value, and an index into it has been computed for the
store that follows. a stop gives the interpreter back — on a free-threaded build
that suspends the dict's critical section — so a thread held there would let
every other thread change a dict whose own change is half made, and a held
thread answers requests, any of which could write the same dict. measured on
3.13, a watcher that lets the GIL go with three threads writing one dict
segfaults within the first writes

so the callback **records** the write, with strong references to what the key
held before and holds after, and the thread that wrote lands at the next
instruction it runs in the frame that made the write. that is where the thread
is held, after the mutation has finished, usually on the same line. a frame
left by an exception before it runs another instruction is held as it is left,
while it is still there to be shown. a frame cannot return without running one,
because the return is an instruction. with the GIL the landing is armed on the
frame's code from the callback; a free-threaded build cannot do that, and has
every instruction armed instead — see [free-threaded builds](#free-threaded-builds)

the stop says, for each write the landing collected: the place, what was done to
it — added, changed, deleted, cleared, or copied in by an update of an empty dict — the value before and the value
after, and the file, line and function of the frame at the write. in DAP that is
the `stopped` event's `description`, one sentence per write and where the thread
is held:

```text
`counter` in the globals of module `__main__` changed by `bump` at app.py:12: 1 before, 2 after — held at app.py:13, after the write
```

and `hitBreakpointIds` names every data breakpoint the landing answers for. the
same writes are on the event as data, in `bpdWrites`, for a client that draws the
old value beside the new or goes to the line of the write, which DAP has no field
for:

```json
{
  "dataId": "place-1",
  "change": "modified",
  "before": { "value": "1", "type": "int" },
  "after": { "value": "2", "type": "int" },
  "source": { "name": "app.py", "path": "/work/app.py" },
  "line": 12,
  "function": "bump"
}
```

`dataId` is the place the write was made to, the one its breakpoints were set
with. `before` is `null` for a key the write added and `after` for one it
removed. `change` is `added`, `modified`, `deleted`, `cleared` or `cloned`, as it
is in MCP, where a stop's reason carries the writes whole

the values a write kept are let go of **after** the thread is let go, never
while the stop is being made: an object whose last reference was the key has its
`__del__` run once the thread goes on, so the stop says what the place held and
nothing changes it while the thread is held. measured before this, the `__del__`
ran in the middle of the stop, the stop's own evaluation read the value the
finaliser wrote rather than the one the write stored, and the finaliser's write
was dropped. a write the finaliser makes is the program's, and it lands in the
frame that was held, which is the next stop. one that runs as a frame is being
left by an exception has no frame going on to land in, and is told as a write
made inside one of bpd's callbacks — which it was

## a write no thread can be held for is told

some writes reach the callback with nowhere a thread could be held. each is told
unprompted, as a write no thread was held for — the place, what was done, the
thread, the data breakpoints on it and why — rather than dropped:

- **a write with no python frame**: a thread started on a builtin, an `atexit`
    handler that is one
- **a write inside a profile or trace hook, or a `sys.monitoring` callback.**
    cpython raises no event on a thread while it is inside one, so the frame that
    wrote is never seen again before the hook returns. measured before this, such
    a write was recorded as a landing that never came, and kept its values and
    the frame alive for the rest of the run
- **a mutation whose key bpd cannot compare with the watched one** without
    running the program's own `__eq__` — see
    [the program's code never runs inside the mutation](#the-programs-code-never-runs-inside-the-mutation)
- **a write whose code cpython would not instrument**, which is the interpreter
    out of memory, on a build with the GIL

## what is not a write

- **storing the object a key already holds.** cpython's dict path does not report
    one and its inline values path does, so bpd applies one rule across both: a
    write is a change of **which object** the key holds. `x = 0` where `x` is
    already the small int `0` writes nothing
- a mutation of another key of the same dict. it reaches the callback and is
    dismissed by a comparison of keys
- a write bpd made for a client: a condition, an evaluation, a `setVariable`,
    anything on a thread bpd holds or on a thread of the agent's own
- a write on a thread whose frames bpd is forcing out for a restart, where no
    breakpoint fires either
- the interpreter tearing modules down as it finalizes. past its `atexit`
    handlers cpython clears and frees every module's dict itself, and none of
    that is the program's
- **the collector clearing a dict nothing reaches.** it clears a dict in a
    cycle and frees it in the same collection, before the frame it ran in goes
    on, and the free is what is said: the place is gone, and every breakpoint on
    it is told unbound. measured before this, the clear was held as a write

## the program's code never runs inside the mutation

what a key held before a write is read from inside the callback, and it is read
by **walking** the dict's entries and comparing keys natively, not by looking
the key up. cpython's lookup compares the key against a stored key of the
program's own type whose hash collides with it by calling that key's `__eq__`,
which would be the program's code running in a mutation that is half made — code
that can let the interpreter go, or write the very dict

a key is judged **the way the dict judges it**, with nothing of the program's
run:

- the same object, an exact `str`, or a `str` subclass that keeps `str`'s own
    hash and comparison is compared by its text. measured before this, every
    `str` subclass was compared by its text, so a write under one that hashes
    differently — a key the dict holds apart from the watched one — was held as
    a write of the watched key, and a key whose `__eq__` claims equality with
    the watched one was passed over while the dict treated it as the same key
- a key whose type compares with code cpython ships — `object`, `int`, `float`,
    `complex`, `bytes`, `tuple`, `set`, `frozenset` — is never equal to a `str`
    and is passed over
- any other key is one bpd cannot judge. if no judged key matched and one of
    these is in the dict, the mutation is told as one bpd could not compare,
    rather than reported as a write or dismissed. a watch **under** such a key —
    a `str` subclass with its own `__hash__` or `__eq__` — is refused when it is
    named

the walk needs no lock of its own: the mutation holds the GIL, or on a
free-threaded build the dict's critical section, which every path that writes an
existing dict takes, and a clone takes its source's too

### nothing in the callback lets the thread go

on a free-threaded build a thread that detaches suspends every critical section
it holds — the mutation's included — and another thread then writes a dict
whose own write is half made. so **nothing the callback does can detach the
thread or stop the world**. measured before this rule, the callback armed the
landing with `set_local_events`, which stops the world, and 3.14t and 3.15t
segfaulted with two threads writing watched keys while three more churned the
same dict. what in cpython can detach, and what the callback does instead:

| cpython call                                                    | why it can detach                                               | what the callback does                                                                       |
| --------------------------------------------------------------- | --------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `sys.monitoring.set_local_events`                               | `_PyEval_StopTheWorld`                                          | nothing is armed from the callback on a free-threaded build                                  |
| attribute lookup                                                | a type cache miss takes `TYPE_LOCK`, and can run python         | looks nothing up by name                                                                     |
| `PyFrame_GetCode`, `PyFrame_GetLasti`                           | the frame's critical section, on 3.15                           | reads `PyUnstable_InterpreterFrame_GetCode` and `_GetLine` off the frame's own data          |
| `PyUnicode_AsUTF8AndSize`                                       | the string's critical section, the first time it is asked       | reads no text out of the program's objects; names are read by the thread that tells them     |
| any python — a key's `__eq__`, a `__del__`, the unraisable hook | any of the above                                                | calls no comparison, gives up no last reference, reports nothing through the unraisable hook |
| pyo3's `Python::attach`                                         | gives up references pyo3 deferred, one of which can be the last | uses `Python::assume_attached`                                                               |

what it does do is compare pointers, type slots and two `str` by their code
points, walk a dict with `PyDict_Next`, read one field of the thread's state,
take bpd's own locks — under which nothing that waits for the interpreter is
ever done — and write to the engine's socket. what it cannot finish there — a
write to be told — is left for the thread that answers requests with nothing
held, and a stop tells what was left before it is made, so the client hears of
writes in the order the program made them

`a_write_is_read_without_running_any_of_the_programs_code` is the test: it
counts a colliding key's `__eq__` calls on a watched dict and on an unwatched
twin written the same way, in one process, because how often cpython itself
compares depends on the randomised hash of the key

## a dict that is freed

a watch holds **no** reference to its dict, so watching does not keep anything
alive. when a watched dict is freed, every place on it is gone, and every data
breakpoint on one is reported unbound — unprompted, as the next thing said about
the program — with the reason that nothing can write it any more. a set that
names a freed place again is refused with the same reason, and a place that was
never named is refused as one this program has no record of

## conditions and hit counts

a condition is the same python expression a line breakpoint takes, evaluated in
the frame that wrote, at the landing, so it sees the new value and the frame's
locals as the write left them — on both kinds of build, because both land on the
next instruction. one that does not compile leaves the breakpoint unbound, and
one that raises **stops**, carrying the exception, as it does on a line. a hit
is a landing the condition was true at, and `hits` in MCP says which of those
stop

## the watcher limit

cpython has eight dict watcher ids and reserves its own from the bottom: 0 and 1
on 3.13 and 3.14, 0 to 2 on 3.15. every extension in the process takes from what
is left. bpd takes **one**, the first time a place is named, and keeps it for the
session; a program that has taken all of them first is told so by name, with
cpython's own `no more dict watcher IDs available`, and nothing can be watched

a program with no data breakpoints takes no id, watches no dict and registers no
callback

## what a watch changes in the program

a watch on an attribute needs the instance's `__dict__` to exist, and on 3.13
and later an ordinary instance keeps its attributes inline until it is asked for
one. asking makes a dict that shares those values: no value the program can read
changes, and `sys.getsizeof` does not move, but `STORE_ATTR` on that one object
stops specialising, because the specialised store guards on there being no
dict. measured, per store:

| build | before  | after   |
| ----- | ------- | ------- |
| 3.13  | 9.5 ns  | 28.4 ns |
| 3.14  | 10.5 ns | 15.9 ns |
| 3.15  | 8.6 ns  | 15.2 ns |
| 3.14t | 10.7 ns | 25.0 ns |
| 3.15t | 15.8 ns | 24.4 ns |

it is inherent rather than a cost bpd chose: a store that never goes through a
dict is one a dict watcher cannot see. a variables view that opens an object
already makes its dict, for the same reason

## forked children

a forked child gives its parent's places up before it runs a line, whether or
not it is being debugged: the places were named by the parent's session, and a
child that is debugged gets a session of its own with no data breakpoints in it.
a write of a key the parent watches, made in the child, stops nothing, and the
parent is still stopped by its own writes, with the values its own memory held

## free-threaded builds

the callback runs on whichever thread mutates the dict, and the table it
consults is taken under a lock that nothing which can run python, free an
object or wait for the interpreter is ever done while holding. threads writing
other keys of a watched dict are not stopped, and are not left waiting on a
thread bpd holds

the landing cannot be armed from the callback there — arming stops the world,
which the callback must not do — and nothing armed after it is in time: a
landing armed by another thread once the callback returned was measured landing
several writes late on 3.14t, or not until the frame returned, with a condition
then answered against locals the frame had moved past and a hit count counting
one hit for many writes. so while a data breakpoint is set, or a landing waits,
a free-threaded build has `INSTRUCTION` armed **for the whole program**, set by
the session where stopping the world is allowed, and a write lands on the next
instruction exactly as it does with the GIL. every test of this page runs
unchanged on 3.14t and 3.15t

that is one native call per instruction on every thread while one is set, which
is what an answer that is true costs there — the same trade gdb makes for a
watchpoint it has no hardware for. it is taken off when the last data
breakpoint is, and `INSTRUCTION` is never answered with `DISABLE`, so no
location a later landing needs is forgotten

## what it costs

measured by the `watch` group of `crates/bpd/benches/overhead.rs`, on the
program's own clock, over a million iterations of a loop that writes one key of
a dict and one key of another dict each time — see [what bpd costs](overhead.md)
for the method and the machine

criterion's estimate of the mean over ten processes, with its 95% interval, in
milliseconds, on cpython 3.14.10 with the release agent, on the M4 Max of that
page and **not** idle — other builds ran throughout, at a load average near 35.
read each row against `held and released` beside it, which is the same session
with nothing watched:

| row                                                                  | ms                  |
| -------------------------------------------------------------------- | ------------------- |
| bare                                                                 | 62.8 (55.5–71.3)    |
| `bpd`, held and released                                             | 66.7 (56.5–83.9)    |
| a data breakpoint on a dict the loop never writes                    | 59.2 (57.4–61.1)    |
| a data breakpoint on a key of the written dict, never written itself | 91.6 (83.5–102.4)   |
| a data breakpoint written fifty times                                | 155.0 (135.7–175.5) |

- **a watch costs a dict nobody writes nothing that can be seen.** the row is
    inside the control's interval, because cpython only calls a watcher for a
    dict whose watcher bit is set
- **a mutation of a watched dict costs about 25 ns.** the loop writes the
    watched dict a million times, and the row is 25 ms over the control: one
    callback, a lock, a lookup by address and a comparison of keys, and no stop
- **a write of the watched key costs about 1.8 ms**, fifty of them 88 ms over
    the callbacks — a landing armed, a stop reported, a `stopped` event sent over
    DAP and a `continue` read back. the stop is what is paid for

## what is not built

- **watching a read**, which cpython's dict watchers cannot see. an
    [attribute breakpoint](attribute-breakpoints.md) does, for an attribute a class
    declares
- **a function's local**, which since PEP 667 is not in a dict
- **a list element**, a slot, a property and a non-`str` key, for the reasons
    above
- **a free-threaded data breakpoint that costs nothing while unwritten**, which
    needs cpython to arm a frame without stopping the world
- **an address or a range of bytes**, which is not what a python value is
- **a data breakpoint that persists** across sessions, since a place is an object
    of one process
