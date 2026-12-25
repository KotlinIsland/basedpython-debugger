# attaching to a running program

**bpd debugs a python program it did not start, through PEP 768, and gives it
back running.** nothing else gets in: no ptrace, no `gdb`, no signal handler,
and no fallback to any of them. an interpreter that cannot be reached that way
is refused, with what stood in the way

```sh
bpd attach 4242
```

says where every thread of pid 4242 is and lets it go. the same attach is
`attach` with `processId` in DAP and the `attach` tool in MCP, and there it is a
session like a launched one: breakpoints, stops, stacks, values, steps

## what it needs

- **cpython 3.14 or newer in the target.** PEP 768 does not exist before it. a
    3.13 program is refused naming its version and the minimum. an older one has
    no debug offsets for bpd to read a version from, so it is refused as not a
    python process bpd can attach to, saying what was looked in — which is what
    the code says, and was not run against one
- **remote debugging left on in the target.** a program started with
    `PYTHON_DISABLE_REMOTE_DEBUG` set, or with `-X disable-remote-debug`, or an
    interpreter built `--without-remote-debug`, refuses every debugger. the option
    is spelt with hyphens: `-X disable_remote_debug` does nothing, measured, and
    the refusal says so
- **the same user.** the agent bpd loads into the program and the file that
    hands it the session's token are readable by their owner and nobody else, so a
    program of another user is refused naming both uids
- **an agent built for the program's interpreter.** the agent is a cpython
    extension and is not abi3, so one build loads into one release and build
    configuration. a launch hands any build to the interpreter it starts and lets
    the import refuse a mismatch; an attach cannot, because an extension built for
    another abi can crash somebody's running program in its init function before
    any check of its own runs. so every agent is **stamped** with the tag it was
    built for, and bpd loads only one whose stamp is the target's tag. the
    agent's own import check reads its tag out of that stamp, which is what
    keeps the linker from dropping it — `#[used]` alone did not, and the first
    aarch64 linux release build carried none. the release script reads each
    agent's stamp as soon as it is built
- **on macos, a bpd signed with `com.apple.security.cs.debugger`.** see
    [below](#macos)
- **on linux, permission to read and write the program's memory.** see
    [below](#linux)

`bpd doctor <python>` says whether an interpreter has the api and whether this
bpd can attach here at all, and says "attaching to an already running process is
available" only when both are true

## how it gets in

PEP 768 is a protocol between two processes, and bpd speaks it in rust rather
than calling `sys.remote_exec`. the python api needs the **calling** interpreter
to match the target's minor version, which would mean finding a matching python
to start a debug session with; the protocol has no such requirement, so bpd
needs no python of its own

1. the target's `PyRuntime` section is found in its memory, in **every image it
    maps**, whatever the image is called — on linux the ELF section
    `.PyRuntime`, on macos `__DATA,PyRuntime`. an interpreter is named by
    whoever built or embedded it: a static build renamed `myserver` keeps its
    runtime in an executable no name filter would look in, and was refused as
    not python before this was measured. only an image's headers are read, so
    a program mapping a gigabyte of libraries costs a few kilobytes of each
2. the table cpython writes at the start of it, `_Py_DebugOffsets`, is read: its
    cookie, the version and whether the build is free-threaded, and where the
    fields bpd writes are. those fields move between minor versions — 3.15
    inserted fields that put them elsewhere — so bpd carries the layout of each
    final release it knows, 3.14 and 3.15, refuses a minor it does not know and a
    pre-release, and checks every offset it reads against the size of the
    structure it is an offset into before writing anything. a table that fails
    that is a bug in bpd, said as one, with nothing written
3. the **main interpreter** is found, and its main thread's state, and remote
    debugging is checked to be on in its config. the runtime's list of
    interpreters starts with the newest, so a program that made a
    subinterpreter has that one at its head — and `sys.remote_exec` writes into
    the head, measured: with one idle it reports no main thread, and with one
    running its script runs inside the subinterpreter, where the agent refuses
    to load. bpd walks the list to the interpreter whose id is 0
4. the agent is staged, a listener is bound, and two files are written, `0600`
    in a `0700` directory of the user's cache: the **handoff**, naming the
    endpoint and the token, and the **script**. neither is on a command line or in
    an environment
5. the script's path goes into the main thread's state, the pending flag after
    it, and the bit in its eval breaker that makes the interpreter look — the same
    three writes `sys.remote_exec` makes, in the same order, and nothing else.
    a request already pending is another debugger's, and bpd refuses rather than
    write over it: two bpds at once overwrote each other's path, and the one
    whose script never ran said after 30 s that its script had gone quiet. a
    check and a write are two operations, so once the request is taken the path
    in the buffer is read back, and one that is not bpd's is said to have been
    written over

the interpreter runs the script on the **main thread**, at the next point it
checks its eval breaker, and only there. a main thread inside a long C call
reaches that point when the call returns: measured, 5.5 s behind a
`time.sleep(6)` and 0.14 s for a busy loop. bpd waits 30 s and then takes the
request back and says the main thread did not run python, rather than leaving a
request that would fire whenever it next does

taking it back is two operations on another process's memory — read the flag,
write 0 — and neither platform has a compare-and-swap across processes. the
interpreter clears the flag and then opens the script, so a request taken
between the two is one whose script runs after bpd has said it took the request
back. so the **handoff is deleted first**, and the script does nothing without
one: what a script that ran in that window does is nothing. the one thing left
is the interpreter's own few instructions between clearing the flag and opening
the file — a script bpd has deleted by then is reported by cpython on the
program's stderr as one it could not open

a `bpd attach` ended by a signal while its request waits — ctrl-c, `SIGTERM`,
`SIGHUP` — takes the request back the same way before it goes, and deletes its
files. measured, before it did: the handoff stayed on disk, the program's main
thread woke into the script with nobody listening, the agent panicked on the
program's stderr giving back callbacks it never registered, `sys.monitoring`'s
tool id stayed held by `bpd`, and the next attach was refused as already being
debugged. it clears the pending flag only while the path in the buffer is still
bpd's, so a later request of another debugger's is left alone. a bpd killed
with `SIGKILL` runs nothing, and its request is the one this cannot take back:
the script it leaves finds no listener and is refused in the program

the script is a few lines, generated like the `-c` bootstrap a launch enters
through. it returns at once if the handoff is gone, marks that it started, loads
the staged agent by its path, checks that a `bpd_agent` the program already
holds is that same file, and calls it with the handoff's path. the mark is how
bpd tells a script that ran and went quiet from one the interpreter never ran:
a program can forbid debuggers with an audit hook that refuses
`cpython.remote_debugger_script`, as PEP 768 says it may, and then the request
is taken and nothing runs. that is refused for what it is within 5 s, naming
the audit event, rather than after 30 s as a script gone quiet

an exception is written to a third file bpd reads, and nothing leaves the
script: cpython reports an exception escaping a debugger's script as an
unraisable error on the program's stderr and drops it, measured. that includes
what a signal handler of the program's raises while the script runs — a
`KeyboardInterrupt` — and the program does not get it back. it cannot be handed
back: a signal raised again from inside the script is handled inside it too,
measured with `_thread.interrupt_main()` and `signal.raise_signal(SIGINT)` in a
script `sys.remote_exec` ran. so the refusal names it

the agent reads and deletes the handoff before anything else, claims
`sys.monitoring`'s debugger tool id, connects, arms, takes the census below,
and says it has arrived. bpd deletes what is left once it has. a failure after
it connected is answered the same way — the agent gives the program back, hangs
up, and the script writes why — and an agent that connected and then said
nothing for 30 s is refused as that, with bpd hanging up so the agent gives the
program back. measured, before: a failure after the connection hung `bpd attach`
and the MCP `attach` for good

### the eval breaker

the breaker bit is set the way `_PyRemoteDebug_SendExec` sets it: the word is
read, or-ed with `_PY_EVAL_PLEASE_STOP_BIT` and written back, with the program
running. making that one operation would take a compare-and-swap into another
process, which neither platform has, or stopping the program, which takes a
ptrace stop or a `SIGSTOP` it can see. so a bit the interpreter sets on the main
thread in the window between the two calls is lost, and the one bpd sets is
not. cpython's own debugger has the same window, and says nothing about it

what each lost bit costs, from the 3.14 source rather than measured — the
window is two system calls long, and none of these was caught in it:

- a request for the GIL: re-made by the waiting thread at its next interval
- a signal: the python handler runs at the next `PyErr_CheckSignals` — any
    sleep, read or wait — or the next signal, since the signal's own flag is set
    either way
- a pending call, an asynchronous exception, a free-threaded build's refcount
    merge: delayed until the next one is asked for
- a collection: asked for again by the next allocation over the threshold
- an instrumentation version, in the bits above the eight event bits: the main
    thread keeps the old one until the next change, and the agent makes one
    itself as it arms, moments later, on that thread

## it arrives running

the program is **not stopped**. it was running before bpd arrived and goes on
running: a session begins with nothing held, and a stop is a breakpoint, an
exception breakpoint or a pause, exactly as in a launched program that is
running. holding it on arrival would stop a program somebody is using at a
place nobody chose — wherever the main thread happened to check its eval
breaker, which is not a place a person can read anything from. a DAP `attach`
with `stopOnEntry` is refused for that reason

running while it is configured means a breakpoint can be hit **before** the
client has said it is done configuring — the program calls the function the
moment the breakpoint is on it, and the stop can arrive on the way to the answer
that set it. a DAP session announces it when the client sends
`configurationDone`, and an MCP answer lists it under `held`. measured: before
the DAP adapter did that, the real attach test failed about one run in seven,
the breakpoint verified and the thread held at it and the editor never told.
`crates/bpd_dap/tests/attached.rs` makes that interleaving the only one

## breakpoints in code that loaded before bpd

a launched program is watched from its first statement, so every code object it
ever runs is seen as it starts, and binding a breakpoint walks the file's code
from its module downwards. a program bpd attached to ran its imports before bpd
was there: the modules' code objects are gone, and what is left of each file is
the functions, classes and frames the program still holds

so at arrival the agent takes a **census** of the code the program holds: every
function, generator, coroutine and async generator the collector tracks, and
every frame of every thread. not code objects themselves, because a gil build's
collector tracks none of them and a free-threaded one tracks many — measured, 0
of 6163 objects against 773 of 6725 — and the two builds must not answer
differently. it took under a millisecond for 724 code objects

**the census runs none of the program's code.** an object's type is read off
the object, never through `isinstance`, which asks the object for its
`__class__` — measured, django's `LazyObject` answers that by evaluating what it
wraps, twelve times in one attach. a module's `__file__` is read from its
`__dict__`, because a module `importlib.util.LazyLoader` made runs its whole
body on the first attribute read through it — measured, the census ran one.
the four kinds it looks for cannot be subclassed, so an exact type is every
instance of them

**and it finds what the program froze.** `gc.freeze()` moves everything into a
generation `gc.get_objects()` does not list, which is what a pre-forking server
does before it forks. so when anything is frozen the census also walks
everything reachable from what is listed, from `sys.modules` and from every
frame, through `gc.get_referents` — each type's own traversal, which runs
nothing the program defined. a frozen function reachable from none of those is
held by nothing python can name. measured, before: a frozen function's
breakpoint was refused as code that ran before bpd attached, and a module
reloaded after the attach killed the program with a `PanicException` out of
bpd's own bookkeeping

**and every template django holds a parse of.** a django template is not code:
bpd sees one when `Template.__init__` returns, and a warm server parsed its
templates once and renders them from its cached loader, which never parses them
again. so the census finds every live `Template` — by a walk of its type's mro,
which asks the object nothing, since `Template` can be subclassed — and walks
each as that hook would have. measured, before: a breakpoint in a template the
program was rendering was refused as one django held no parse of

for a file the census found, a breakpoint is bound against the file **compiled
the way the import system compiles it** — the bytes on disk,
`compile(source, filename, "exec", dont_inherit=True, optimize=-1)` — and that
structure is believed only where it **is** the program's: every live code object
of the file has to equal one the compile produced. measured, on 3.14, 3.14t and
3.15, a function that had been imported, called and instrumented equals its
freshly compiled twin. then

- a line in a function the program holds binds, and fires — including a function
    a thread is **already inside** and will never call again, because PEP 669's
    local events take effect in frames already executing, measured on both builds
- a line held only by code that ran before bpd attached — a module body, a class
    body — is refused as `RanBeforeAttach`: nothing holds that code, and no thread
    will run the line unless the module is imported again. the breakpoint stays,
    and binds if it is. a module body a thread is still running, the main script's
    loop, is held by its frame and binds
- a file whose live code is not what it compiles to now — edited since the
    program loaded it — is refused as `ChangedSinceLoaded`, naming the function
    that disagrees. which code a line of it is in cannot be known, and a
    breakpoint bound by guesswork is the one thing bpd does not ship
- **except for the columns, where the program has none.** cpython keeps no
    columns in a code object made under `-X no_debug_ranges` — a `.pyc`'s
    included, by `remove_column_info` in `Objects/codeobject.c` — so a module
    loaded from a `.pyc` written that way has none even in a program running
    with them, while the file compiled again there has them. measured, it was
    refused as changed when it had not been. a live code object with no columns
    anywhere is held against the compile with the columns taken off the way
    cpython takes them off: every instruction on the same line, the same
    bytecode, constants and names. one that has columns is held against them
    too. a file edited since is still changed
- a file that cannot be read or compiled is refused as `NotReadable`, with why

a file the census did not find is one the program had not imported, and is
treated as in a launch: the breakpoint waits, and binds when it is

## a basedpython program

a launch finds the build's source map in the directory the program runs out
of, because bpd is the one starting it. a program bpd attached to was started by
somebody else, so the map bpd reads is **the one the program runs with**: both
of `by`'s runners, the staged one and the one that runs a program in place,
import `_by_sourcemap` before the program's first line and keep it in
`sys.modules`. the agent reports where that module was imported from, read off
its `__dict__` as the census reads a module's file, and nothing more. the
engine decides the rest, as it does for a launch

- no `_by_sourcemap` module: the program is not a basedpython build, and a `.by`
    breakpoint is refused as it is in a launched program that has no map
- a `_by_sourcemap.py` with an absolute path: the map is loaded from its
    directory and checked as a launch's is — every pair's digests against the
    files on disk — and a `.by` breakpoint binds where the runner compiled the
    module as its `.by`
- a map that does not check out, a module with no `__file__` or one that is not
    a `str`, a file that is not `_by_sourcemap.py`, or a relative path — whose
    directory depends on where the program was when it imported it — refuses the
    attach, naming what is wrong, and the program is given back as it was. bpd
    does not debug a basedpython program without its map, because every `.by`
    location would then be refused or wrong and nothing would say why

measured, before: an attached `by run` program had every `.by` breakpoint
refused as a program with no map

## threads, and free-threaded builds

every thread the program has is a thread of the session from the start: the
census reads every thread's frames, the thread list is the program's, and a
breakpoint fires on whichever thread reaches it. the engine and the agent are
the same as a launch's, so a free-threaded program is attached to the way a gil
one is — the layout is the same table, read the same way, and the CI matrix
runs every test here on 3.14t and 3.15t

## giving it back

`bpd attach` gives the program back once it has said where its threads are. a
DAP `disconnect` of a session that began with `attach` gives it back unless it
says `terminateDebuggee: true`, which is answered with why bpd did not end it —
it did not start the program and is not its parent — and the program is given
back all the same. the MCP `detach` tool does it by name, and `terminate` is
refused for the same reason. a
program bpd attached to whose bpd goes away — killed, or a client that hung up —
is given back too: it was not bpd's to end, and the agent will not end it
because bpd went away

giving back, in this order:

1. every setting is put back to a fresh session's: no breakpoint, no exception
    breakpoint, no catchpoint, no data breakpoint, no recording, no watch, no
    pause, no child debugging. nothing new can stop, and a thread on its way into
    a stop goes on as though nothing had stopped it. a catchpoint left armed was
    measured killing the program it was given back with: the next `open` raised
    `ValueError: tool 0 is not in use` out of the audit hook
2. every held thread is let go
3. bpd waits for every thread that is inside one of its callbacks to leave it.
    a thread let go from a stop puts the instrumentation back on its way out, and
    one that did that after the tool id was freed would have cpython raise
    `ValueError: tool 0 is not in use` **into the program**, at the line it was
    on — measured, the first time an editor disconnected with a thread held.
    the audit hook's catches and the dict watcher are counted as callbacks too,
    since a catch is a stop and a write arms its landing through
    `sys.monitoring`. a callback that begins once the give back has is told so
    on entry and returns at once. a thread still inside one after 10 s is said, and the tool id is
    left held rather than freed under it. an expression being evaluated at a stop
    is such a callback, whichever front end asked, and nothing can end it from
    outside: measured, a `disconnect` with 4 s of one left was answered in 4 s,
    and with 29 s left in 12 s, saying the tool id is still held.
    a pause that is still being armed is waited for with them: it is armed on a thread
    of the agent's own, and one that got the GIL after the tool id was freed ended the
    program for it — measured on 3.14.
    the interpreter can run the script of the next attach in the middle of one of them.
    that attach is refused rather than kept waiting there, because the callback cannot
    finish until it returns: measured on 3.14, waiting there ran the 10 s out, and
    nothing could attach to the program again
4. the settings are put back **once more**. what bpd was already answering is finished
    during the wait, and it can have been a breakpoint being set: a held thread
    answers what it was asked before it reads that it was let go. measured on 3.14, a
    breakpoint set that way stopped the program in the next session, which had set none
5. every code object's events come off, the callbacks are unregistered, and the
    tool id is freed
6. what the session itself opened goes, and only then is the give back over: the
    thread that answers a running program, the one that writes the trace stream, the
    connection and the thread that reads it. left behind, either of the first two was
    counted by the program's next `os.fork()`, which recorded a `DeprecationWarning`
    it had not recorded before bpd arrived — measured on 3.14

what stays is what cpython cannot take back: `bpd_agent` in `sys.modules`,
because an extension cannot be unloaded, and the audit hook and fork handlers
that watch for children, which return at once with no session. a second attach
reuses all three, and works: the tests attach to one program twice, and once
more after a client hung up

a give back runs on a thread of the agent's, and an attach that arrives
while one is under way waits for it, for as long as the give back itself waits
for a callback and 5 s more, rather than being refused as a program still being
debugged. the session is over at that point and has not yet let go: a detach
has answered, or a client has hung up, and the tool id is not free. measured on
3.14t and 3.15t on linux in CI, where an attach right after an MCP client hung
up was refused as a second debugger
what an attach waits for is the whole of the give back, down to the last of
those, rather than the session having ended. the two are microseconds apart and
the difference is a hang: an attach let in between them had its own connection
taken down by the end of the last one's, and waited for ever for its first
answer. measured on 3.14, in one run of 82 attaches that each arrived during a
detach: one hung. an engine that is still there and not reading holds the give back up,
because a frame half written cannot be abandoned, and an attach that has waited
15 s for one is refused saying so

one bpd at a time. an attach to a program a bpd session already holds is
refused by the agent, as is one to a program whose tool id something else holds,
naming it. a tool id held by bpd with no session behind it — a give back that
could not free it, which its detach said — is refused as that: nothing can free
it, and the program cannot be attached to again until it is restarted

the audit hook that watches for children is checked to be installed rather than
assumed. `PySys_AddAuditHook` returns success and adds nothing when an audit hook
of the program's raises `RuntimeError` on `sys.addaudithook` — cpython clears
the exception and says nothing — so the agent raises an audit event of its own
and refuses, naming the program's hook, if its hook did not see it

## macos

macos gives a task port for another process — which reading and writing its
memory needs — only to a caller entitled to one. `sys.remote_exec` on 3.14 says
it needs root or `com.apple.system-task-ports`; it does not. measured on macos
26.5.2 with SIP on and developer mode off, as a normal user: a caller ad-hoc
signed with `com.apple.security.cs.debugger` gets the port of a process that is
not its child, with no prompt, on 3.14, 3.14t and 3.15, and one without it gets
`KERN_FAILURE`

so the `bpd` that attaches carries that entitlement, from
`crates/bpd/debugger.entitlements`.
the release signs the binary with it before the wheel is assembled, and then
attaches to a program through the installed wheel — `scripts/build_release.sh`
— so a release whose binary lost it does not ship. the test suite signs a copy
of the binary cargo built beside it, `bpd-entitled`, and attaches with that —
`bpd_test::attach` — so nothing depends on somebody running `codesign` by hand.
a bpd built from source and not signed is refused, naming the entitlement and
the command that signs it:

```text
codesign --force --sign - --entitlements crates/bpd/debugger.entitlements target/debug/bpd
```

**a program signed with the hardened runtime and without
`com.apple.security.get-task-allow` refuses every debugger, entitled or not.**
measured on a copy of uv's 3.14 re-signed that way: refused, and the same copy
re-signed with `get-task-allow` as well was attached to. bpd reads the target's
code signing flags and says which it is, pointing at an interpreter that is not
hardened or at launching the program under bpd. the python.org installer's
interpreter is signed that way; it was not installed here, so it is the
synthetic copy that was measured, not python.org's own

**a user outside the `_developer` group waits for a password.** the
entitlement is what the kernel checks, and `taskgated` then asks for the
authorization right `system.privilege.taskport`, which
`security authorizationdb read system.privilege.taskport` shows is a
`_developer` user's (`class user`, `group _developer`). a user in the group —
the default for the first account on a mac — is given it with no prompt. any
other is asked for a `_developer` user's password. measured on github's macos
runners, whose user is not in the group: every attach that reached a live
process waited until the job was cancelled at 30 minutes, with no output. that
a prompt with no screen to show it on is what it waited for is inferred from
the rule rather than seen. putting the runner's user in the group, with
`sudo dseditgroup -o edit -a "$USER" -t user _developer`, did **not** end the
wait there, and developer mode was already on, so what in the rule made it wait
is not known. opening the right outright
(`sudo security authorizationdb write system.privilege.taskport allow`) does
end it, and that is what CI and the release do. it also lets in a bpd with no
entitlement and a hardened interpreter, so the two tests of those refusals are
skipped on the runners and pass on a mac whose right is macos's own, and the
release reads the entitlement off the installed binary rather than taking a
successful attach as proof of it. **bpd does not yet say any of this itself**:
an attach that macos does not answer waits, rather than refusing

## linux

reading and writing another process's memory is allowed when bpd could ptrace
it: the same user, a target that has not made itself non-dumpable — or
`CAP_SYS_PTRACE` — and whatever yama allows. measured in docker on linux 7.0,
with the `python:3.14` image and `sys.remote_exec`, which makes the calls bpd
makes: same uid and a dumpable target attached with no capability; another uid, or `prctl(PR_SET_DUMPABLE, 0)`, needed
`CAP_SYS_PTRACE`; docker's default seccomp profile changed nothing. that image
keeps `PyRuntime` in `libpython3.14.so.1.0` rather than the executable, so the
search goes on past an executable with no such section

yama was not in that kernel, and is on the CI runners, with `ptrace_scope` 1:
only a descendant of bpd, or a program that has named bpd — or anyone — with
`prctl(PR_SET_PTRACER, …)`, unless bpd has `CAP_SYS_PTRACE`. bpd is never the
ancestor of a program it attaches to, so on such a machine a program meant to
be attached to opts in, or bpd runs with the capability. the refusal names the
scope, both remedies and the capability; scope 2 needs the capability, and
scope 3 allows nobody until a reboot, which `bpd doctor` says before any
process is named. yama narrows only ptrace's attach mode, and reading
`/proc/<pid>/maps` needs only the read mode, so a program yama keeps bpd out of
opens and is refused at the first read of its memory, with `EPERM`. that read
is said as the refusal: until it was, a refused read was taken for an image
whose `PyRuntime` section held no debug offsets, and CI's first run of the
test below said "not a python process" of a 3.14 program. the tests opt their
targets in, and one does not, so the refusal is what CI exercises. bpd's own linux half has run in CI and not on
the machine it was written on, which had no linux toolchain

an image is read from its file, through `/proc/<pid>/root` so that it is the
target's file in a container, and the file is checked to be the inode that is
mapped. a file deleted since the program mapped it is named with `(deleted)`,
and what is at the path now is not what is mapped. the executable opens
through `/proc/<pid>/exe` whatever became of its path. any other opens only
through `/proc/<pid>/map_files`, which linux allows with `CAP_SYS_ADMIN` or
`CAP_CHECKPOINT_RESTORE` and nothing less — measured in the `python:3.14` image,
`EPERM` for the same user with no capability, and refused to root under
docker's default capabilities too, while `/proc/<pid>/exe` opened for both. so a
deleted `libpython` — a program left running across an upgrade — is named in the
refusal as unreadable, with why, rather than looked past. the ELF parse is
tested on every platform against an image the test lays out, and was checked
by hand against the `python:3.14` image's `libpython3.14.so.1.0`

## windows

not built. `bpd attach` on windows is refused naming the platforms it is built
for, and `bpd doctor` says so. nothing about PEP 768 is different there, but
nothing of it has been measured, and a debugger does not ship what it has not
measured

## every refusal

each is decided before the first write, or — for the ones after it — the
request is taken back where it can be and said where it cannot

| refused because                                 | it says                                                                                          |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| the platform is not linux or macos              | attaching is built and verified on linux and macos only, and this is …                           |
| there is no such process                        | there is no process with pid …                                                                   |
| macos, this bpd lacks the entitlement           | macos refused bpd a task port … is not signed with `com.apple.security.cs.debugger` … `codesign` |
| macos, the target is hardened                   | … signed with the hardened runtime and without `com.apple.security.get-task-allow` …             |
| macos, any other task port refusal              | macos refused bpd a task port for pid …: `task_for_pid` returned …                               |
| linux, no permission                            | linux refused bpd access to pid …, naming the call, the error, yama's scope and the remedy       |
| another user's program                          | pid … runs as uid … and bpd as uid …                                                             |
| nothing in it is python                         | pid … is not a python process: bpd looked in every image it maps — … — and none holds …          |
| linux, a deleted image could not be read        | … and `…` (opening it failed with …) could not be read. if python is among those …               |
| older than 3.14                                 | pid … runs python 3.13.…, and attaching to a running process needs 3.14 or newer                 |
| a pre-release                                   | … a pre-release … bpd knows the final layouts only                                               |
| a minor bpd has no layout for                   | … knows where PEP 768's fields are for python 3.14 and 3.15 only                                 |
| the layout bpd has is wrong for it              | … `_Py_DebugOffsets.…` reads …, which cannot be right … this is a bug in bpd                     |
| remote debugging is off                         | pid … has remote debugging switched off … both switches, and the hyphen                          |
| it is starting or ending                        | pid … has no main thread state                                                                   |
| another debugger's request is waiting           | a request to run a debugger's script is already waiting in pid … bpd will not write over it      |
| no agent stamped for its tag                    | bpd carries no agent for python …, which needs the build tagged `…` … `cargo build -p bpd_agent` |
| the cache path is too long for cpython's buffer | the attach script would be `…`, which is … bytes … set `XDG_CACHE_HOME` to a shorter directory   |
| a write or a read failed                        | bpd could not write the … into pid …: …                                                          |
| the main thread ran no python for 30 s          | the main thread of pid … did not run python for 30s … the request was taken back                 |
| the request could not be taken back             | … bpd could not take its request back: deleting the handoff failed with …                        |
| another debugger wrote over bpd's request       | pid … took a request to run another debugger's script, not bpd's …                               |
| the program forbids debugger scripts            | pid …'s interpreter took bpd's request and did not run bpd's script within 5s … audit hook …     |
| the agent refused, in the program               | bpd's agent could not start in pid …: … — a tool id held, a session open, an audit hook refused  |
| a basedpython build whose map cannot be used    | pid … runs a basedpython build, and bpd cannot use its source map: … the program was given back  |
| the agent connected and said nothing            | pid …'s agent connected to bpd and said neither that it was attached nor why not within 30s      |
| the script started and said nothing             | pid … started bpd's attach script and neither connected nor said why within 30s                  |
| it ended while bpd was attaching                | pid … ended while bpd was attaching to it                                                        |

## the tests

`crates/bpd/tests/attach.rs` drives `bpd attach` against programs the test
started: where every thread is and a give back, twice; every interpreter older
than 3.14; both switches that turn remote debugging off, and the spelling that
does not; a process that is not python; a pid with no process; a tool id
something else holds; an interpreter bpd carries no agent for; on macos the
unsigned bpd and the hardened interpreter; on linux the program that did not opt
in; a refusal after the agent connected, which leaves nothing in the program;
an attach ended by ctrl-c while its request waits, which takes it back; a
second attach while one waits; a program whose audit hook forbids debugger
scripts; a `KeyboardInterrupt` raised in the script; a program with
subinterpreters made after its main one; an interpreter under a name that is
not python's; on linux an interpreter whose executable was deleted; a basedpython program
whose map no longer matches its files, which is refused and given back and then
attaches once it matches again.
`crates/bpd/tests/mcp.rs` attaches over MCP: a breakpoint in a function
imported before bpd arrived binds and fires, a module body's line is refused, a
value is read and evaluated, the program runs on, is detached and attached to
again; a catchpoint and a data breakpoint left set by one session, which the
program survives being given back with and the next session is not held by;
and a function a thread is already inside, the main script's running
loop, an edited file, a second attach while one holds it, a `terminate` refused
and a client that hangs up; a function the program froze and a module reloaded
after the attach; a program whose lazy objects and lazy modules the census must
not evaluate; a module loaded from a `.pyc` written without columns, and the
same with the file edited since; a django template parsed before the attach. `crates/bpd/tests/dap.rs` attaches with
`processId`, stops, reads a stack with no frame of bpd's in it, and disconnects
with the thread held — the test that found the tool id freed under a callback —
and attaches to a `by run` program, where a `.by` breakpoint binds and stops on
its line in the `.by`.
on a run whose agent is for 3.13 each of them proves the refusal instead

`crates/bpd_engine/tests/given_back.rs` speaks the protocol to the agent itself,
for the orders bpd's own engine never makes: an attach that arrives while the
last session's connection is still being taken down, a session that ends inside
an `os.fork()` and one that opens inside one, a program that forks after it was
given back, a breakpoint a held thread was still to set when it was, a pause asked for
as it was, an attach that arrives in a condition the give back is waiting for, the child
of a fork the session ended inside, children forked while a thread was held and once the
give back had begun, and a child of a program with breakpoints set

## what is not built

- **holding the program on arrival**, above
- **attaching to a program whose interpreter bpd carries no agent for**. there
    is no way to load an extension built for another abi without risking the
    program, so this is refused rather than tried
- **the program's output.** it goes where it went before bpd arrived: bpd is
    not its parent and holds none of its streams. DAP sends no `output` events for
    it and the MCP answers carry none
- **an attach configuration in the vscode and intellij plugins.** both speak to
    `bpd dap`, which takes `processId`; neither offers a picker for one yet
