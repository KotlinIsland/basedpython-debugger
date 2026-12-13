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

|                    | DAP                                             | MCP                                           |
| ------------------ | ----------------------------------------------- | --------------------------------------------- |
| name what to watch | `dataBreakpointInfo`                            | `data_breakpoint_info`                        |
| set the whole set  | `setDataBreakpoints`                            | `set_data_breakpoints`                        |
| the stop           | a `stopped` event with reason `data breakpoint` | the answer of the call that ran the program   |
| a place freed      | a `breakpoint` event, `changed`, unverified     | `rebound_data_breakpoints` on the next answer |

a place is named in a frame of a **held** thread, either by an expression — a
name, `value.attribute` or `mapping[key]`, everything before the last step
evaluated as the program's own code — or by a scope, a name and the steps a
variables view was opened down. in DAP the second is a `variablesReference` and
a `name`, which is how an editor asks about a variable it shows; in MCP it is
`scope`, `name` and `path`. a path is walked again on the program as it is now,
and a step that no longer lands is said rather than guessed past

the answer is a **place**: an id, `place-N`, the key, and what holds it — the
globals of a module, an instance of a class, a class, a dict. setting a data
breakpoint names that id, and a set that leaves a place out forgets it

in DAP the `dataId` is the place's id, `accessTypes` is `["write"]` and
`canPersist` is `false`, because a place is an object of this process and means
nothing in the next. ids of data breakpoints and of source breakpoints are minted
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
| a mapping that is not a dict, or a mappingproxy                                                         | only a dict can be watched                                                                                                         |
| an expression whose last step is a call, an operator, anything but a name, an attribute or a subscript  | it names a value rather than somewhere a value is stored                                                                           |
| a step of a path that no longer leads anywhere                                                          | every thread but the held one keeps running, so what was shown may have changed since                                              |

**a read is refused.** `read` and `readWrite` in DAP, `read` and `read_write` in
MCP, are answered with the breakpoint unbound and the reason: a dict watcher is
told about mutations and never about reads. watching a read would need a
`LOAD_*` hook on every code object that might read the name, which is a
different feature with a different cost and is not built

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
held before and holds after, and arms a landing on the thread that wrote: the
next instruction it runs in the frame that made the write. that is where the
thread is held, after the mutation has finished, usually on the same line. a
frame left by an exception before it runs another instruction is held as it is
left, while it is still there to be shown. a frame cannot return without running
one, because the return is an instruction

the stop says, for each write the landing collected: the place, what was done to
it — added, changed, deleted, cleared, or copied in by an update of an empty dict — the value before and the value
after, and the file, line and function of the frame at the write. in DAP that is
the `stopped` event's `description`, one sentence per write and where the thread
is held:

```text
`counter` in the globals of module `__main__` changed by `bump` at app.py:12: 1 before, 2 after — held at app.py:13, after the write
```

and `hitBreakpointIds` names every data breakpoint the landing answers for

the old value is kept alive until the stop is reported, so an object whose last
reference was the key has its `__del__` run after the stop rather than at the
write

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
- a write with no python frame at all, which has nowhere to be held: a native
    thread, or the interpreter tearing modules down as it finalizes. past its
    `atexit` handlers cpython clears and frees every module's dict itself, and
    none of that is the program's

## the program's code never runs inside the mutation

what a key held before a write is read from inside the callback, and it is read
by **walking** the dict's entries and comparing keys natively, not by looking
the key up. cpython's lookup compares the key against a stored key of the
program's own type whose hash collides with it by calling that key's `__eq__`,
which would be the program's code running in a mutation that is half made — code
that can let the interpreter go, or write the very dict. the walk needs no lock
of its own: the mutation holds the GIL, or on a free-threaded build the dict's
critical section, which every path that writes an existing dict takes, and a
clone takes its source's too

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
the frame that wrote, at the landing, so it sees the new value. one that does
not compile leaves the breakpoint unbound, and one that raises **stops**,
carrying the exception, as it does on a line. a hit is a landing the condition
was true at, and `hits` in MCP says which of those stop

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
object or wait for the interpreter is ever done while holding. arming the
landing stops the world on a free-threaded build: measured at 1.4–1.8 ms with
three threads busy, against 12–15 µs with the GIL, and only on a write of a
watched key — never on a mutation of another one. threads writing other keys of
a watched dict are not stopped, and are not left waiting on a thread bpd holds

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

- **watching a read**, which cpython's dict watchers cannot see
- **a function's local**, which since PEP 667 is not in a dict
- **a list element**, a slot, a property and a non-`str` key, for the reasons
    above
- **an address or a range of bytes**, which is not what a python value is
- **a data breakpoint that persists** across sessions, since a place is an object
    of one process
